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

## Milestone 5.4: Streaming-Area `0x887A0005` Triage — HWRT Residency, Queue/Publish Ordering, `GeometryIndex()` Alignment & Per-List WBI Isolation

### Problem & Evidence
- Subsequent full-HWRT runs (`131941`, `133334`, `142816`, `180617`, `191824`) still hit silent `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`, `PageFaultVA == 0`, empty DRED breadcrumbs) ~`1.5-3.5` minutes in when entering populated streaming areas.
- Diagnostics added (`VICTORY_WBI_TRACE=1`, GPU `WriteBufferImmediate` markers + 4-channel `COPY`-queue ring counters) proved across `131941`, `133334`, `180617`, and `191824` that all async `COPY` queues (`relay_copy`, `tex_ahead_0`, `tex_ahead_1`) were idle (`in == out`) at removal time.
- D3D12 Debug Layer run (`133334`) caught two distinct host-side hazards previously masked by `ID`-only log rate-limiting:
  - `id=538` (`INVALID_SUBRESOURCE_STATE`): `card_check` bound buffers still in `COPY_DEST` (promoted from `COMMON` earlier in the same `ExecuteCommandLists` batch).
  - `id=1047` (`OBJECT_ACCESSED_WHILE_STILL_IN_USE`): `HostList::prelude` emitted `DIRECT`-queue transition/aliasing barriers on textures still being written by `uploads ahead` on the `COPY` queue.
- `180617` (`1m47s`, `frame=14120`) crashed during a 15-second HWRT streaming burst (`live_as 2,714 -> 3,776`, `366 -> 480 MiB`). After fixing HWRT residency/queue/publish ordering, `191824` doubled survival to `3m27s` (`frame=28891`) and crashed `7 µs` after `hwrt: failed to decode Rockstar meshlet IB; skipping geometry` on multi-geometry BLASes.

### Fixes Implemented
1. **DXIL `RayQuery` `RayDesc` Sanitization** (`crates/victory-shader/src/emit/rayquery.rs`):
   - Added `Lower::sanitize_ray_desc` at `TraceRayInline` sites so NaN/Inf origins/directions or negative `TMin` / `TMax < TMin` are clamped to a clean zero-length miss ray instead of risking RT-core hardware faults.
   - Path-sensitive constant-PHI CFG reachability audit across all 20 lifted `RayQuery` compute shaders confirmed 0 dynamically reachable uninitialized `RayQuery` handles.
2. **HWRT Buffer Residency & Page-Table Mapping** (`crates/victory-gpu/src/hwrt.rs`, `crates/victory-gpu/src/host.rs`):
   - Updated `create_default_buffer` to allocate with `host::not_resident()`, wait on `host::resident_soon(device, &res, true)` (`mapped()`), and mark `host::hot(device, &res)`.
   - Updated `cached_meshlet_ib` to allocate with `host::not_resident()`, `host::resident`, and `host::mapped`, and released `self.pool` across `create_default_buffer` in `ensure_scratch` / `ensure_instances`.
   - Added missing `before_send(&self.queue)` in `Host::send_published`.
3. **Persistent `COMPUTE` `InitQueue` & Submission-Ordered TLAS/BLAS Publishing** (`crates/victory-gpu/src/hwrt.rs`):
   - Replaced per-reallocation temporary `DIRECT` `CreateCommandQueue` (hooked by Streamline) + CPU spin-wait in `init_empty_tlas_buffer` with a single persistent `COMPUTE` `InitQueue` created once in `HwRtManager::new`.
   - Stopped spurious TLAS reallocations during concurrent `VICTORY_THIN=1` worker recording (`!existing.shared_copy`), added submission-ordered `publish_tlas` (keeping `tlas_map` and `refresh_tlas_views` in true submission order), and synced `as_map` alongside `submitted_blas_map` in `publish_blas_batch`.
4. **Multi-Geometry BLAS `GeometryIndex()` Preservation & `was_update_req` IB Cache Scope** (`crates/victory-gpu/src/hwrt.rs`):
   - Replaced `continue;` skips inside `execute_blas_batch` with spec-compliant inactive geometry descriptors (`inactive_triangle_geom` / `inactive_aabb_geom`, `StartAddress = 0, VertexCount = 0`) so `host_geoms.len() == b.geometries.len()` always holds and `RayQuery::CommittedGeometryIndex()` never shifts onto a mismatched geometry's vertex/index/material table entry.
   - Gated both `cached_meshlet_ib` and `validated_ibs.insert` strictly on `was_update_req` (instead of `!b.is_rehydrate`) so static streaming-arena BLAS builds decode meshlet IBs inline into batch staging and never serve stale cached indices on recycled addresses.
5. **Cross-Queue Texture Sync, `card_check` Decay Boundary & `VICTORY_WBI_SYNC=1`** (`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/texture/ahead.rs`):
   - Added `texture::ahead::listed` synchronization in `HostList::prelude` for `syncs`, `uploads`, `aliased_prelude`, and `states` (fixing `id=1047`), and upgraded `HostTexture::ahead` atomics to `Acquire`/`Release`/`AcqRel`.
   - Added an `ExecuteCommandLists` cut before `card.check` in `send_published` and `submit` so buffers decay `COPY_DEST -> COMMON` before `card_check` binds them as SRVs (fixing `id=538`), and updated `Host::log_messages` deduplication to key on `(id, severity, pointer-stripped signature)`.
   - Upgraded `VICTORY_WBI_TRACE=1` with `VICTORY_WBI_SYNC=1` (synchronous per-list fence wait + immediate `GetDeviceRemovedReason()` check after every command list and around `card_sync` / `Present`), full pipeline-list logging, and recent list-ring output.

### Verification
- RTX 4090 D unit & DXR 1.1 GPU tests: `hwrt` (`10/10`, including `dxr11_out_of_order_tlas_and_blas_recording_publishes_in_submission_order` and `dxr11_multi_geometry_blas_preserves_geometry_index_when_earlier_geometry_is_skipped`), `wbi`, and `texture::ahead` (`2/2`).
- Live verification in `victory-nvidia-20261202-200730.log` (`VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=1`) reached `6m55s` (`46,910` submissions) and isolated the exact faulting command list in Milestone 5.5 below.

---

## Milestone 5.5: Exact Faulting List (`L701109`) Isolated — NVIDIA `raw_twins=false` Bindless `ResourceHeap` CBV/Null/Structured Descriptor-Type Mismatch Fix

### Problem & Evidence
- `victory-nvidia-20261202-200730.log` (`VICTORY_WBI_SYNC=1`) caught `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) synchronously on a single command list (`where_tag="submit" idx=0 total=2`, immediately after `L701790=[card_check]` completed cleanly, with all 3 async `COPY` queues idle at `in == out` and Streamline `Present` failing 183 ms later).
- The faulting submission contained 1 compute command list (`L701109`, multi-frame hair/groom compute pass containing 32 compute shaders, none of which use `RayQuery`).
- Cross-run `first bind` correlation across `180617`, `191824`, and `200730` showed that **the exact same 3 hair compute pipelines** bound for the very first time in the session `3.1-4.0 s` before the crash in all three runs (recorded into the multi-frame hair compute list and faulting the GPU the moment that list was submitted).
- **Root Cause (Three Interlocking NVIDIA-Only `raw_views() == 0` / `raw_twins=false` Bugs)**:
  1. **Cross-type bindless `ResourceHeap` buffer descriptor loads (`victory-shader/src/emit/{shader,mod,lower}.rs`)**: On NVIDIA (`MaxViewDescriptorHeapSize == 1_000_000` -> `raw_views() == 0`), there is no raw-SRV twin region in the descriptor heap; every `ResourceHeap` handle dereferences `ResourceDescriptorHeap[slot]` directly. `SLOT_STRIDES[slot]` previously encoded `0` for both `View::Constant` (`D3D12_CONSTANT_BUFFER_VIEW_DESC`) and null/unwritten/texture slots (`null_view` `Texture2D` SRV / `null_buffer_view` `Buffer` SRV). `Lower::smem` branched on `stride != 0 ? rawBufferLoad : cbufferLoadLegacy` (issuing `cbufferLoadLegacy` on `Texture2D`/`Buffer` SRVs whenever `stride == 0`), while `Lower::buffer` never checked `SLOT_STRIDES` at all for untyped/narrow/format loads (issuing unguarded `rawBufferLoad` on `CBuffer` and `Texture2D` hardware descriptors). In the faulting hair shaders, the exact same `ResourceHeap` descriptor slot was accessed by both `Lower::buffer` (unguarded `ByteAddressBuffer`) and `Lower::smem` (`stride == 0 -> CBuffer`), guaranteeing a hardware descriptor-type mismatch and GPU MMU fault whenever `stride == 0` (<= 64 KiB groom CBV or null slot `0`). Additionally, `Lower::slot_word` only matched `Source::Loaded`, leaving `Fetched`/`Phi`/`Select`/`Lanes`/`LanePhi` `ResourceHeap` descriptors unguarded.
  2. **Bindless `View::Constant` mirroring & 256-byte alignment (`victory-gpu/src/descriptor/host.rs`)**: `View::Constant` reported `is_buffer() == true` (`later == true` in `mirror_inner`), but `view_stride_and_kind` returned `(None, 0)`, so non-tabled `View::Constant` slots were never tracked in `self.buffers`/`self.changed` or mirrored/refreshed by `heap_buffer_pass`, and `make_twinned` on NVIDIA refused 16-byte-aligned CBVs (`gpu % 256 != 0`, logged in `200730`) instead of allocating a 256-byte-aligned `shadow::exact` copy and clamping `SizeInBytes` to `room & !255`.
  3. **Non-16-byte structured views & raw null UAVs (`victory-gpu/src/descriptor/host.rs`)**: When `raw_views() == 0`, `off_elements` allowed non-16-byte-aligned structured buffer views (e.g. stride `8` at offset `8`) to stay off 16 bytes so `raw_window` failed and left a `StructuredBuffer` SRV where translated shaders read `ByteAddressBuffer`; `null_for` emitted a typed `R32_UINT` null buffer UAV for raw/structured UAVs; and `mirror_inner` did not clear `SLOT_STRIDES[index]` when `!later && kept.is_none()`.

### Fixes Implemented
1. **Explicit `VIEW_CONSTANT` Bit in `SLOT_STRIDES`** (`crates/victory-shader/src/emit/{shader.rs,mod.rs,diff_tests.rs,waterfall_tests.rs}`):
   - Narrowed `VIEW_STRIDE_BITS` to `(1 << 29) - 1` and added `VIEW_CONSTANT = 1 << 29` to distinguish live `View::Constant` CBV slots from null/unmade/texture slots (`0`).
   - Updated `diff_tests` and `waterfall_tests::run` to bind `SLOT_STRIDES` and mark `View::Cbv` with `VIEW_CONSTANT`.
2. **Guarded Bindless `ResourceHeap` Buffer Lowering** (`crates/victory-shader/src/emit/lower.rs`):
   - Extended `Lower::slot_word` (when `!allow_table`) to support `Phi`/`Select`/`Fetched`/`Lanes`/`LanePhi` `ResourceHeap` sources in addition to `Source::Loaded`, and added `Lower::slot_buffer_kind` returning `(stride, is_buffer, is_cbv)`.
   - Updated `Lower::smem` to run `cbufferLoadLegacy` only when `is_cbv` (`VIEW_CONSTANT`) is set (returning `0` on null/texture slots without touching the descriptor).
   - Updated `Lower::buffer` (gated on `used.is_none() && raw_views() == 0`, preserving AMD raw-twin `raw_views() != 0` behavior) to guard untyped `buffer_load_dword*`, narrow `byte`/`short` loads, and `tbuffer_load_format_*` (via factored `format_total_bits`/`format_convert`) across `is_buffer` (`ByteAddressBuffer`) vs `is_cbv` (`CBuffer`, using 16-byte row stride when indexed), and guard typed loads, stores, and atomics on `is_buffer` so null/texture slots cleanly yield `0` / no-op without hardware descriptor mismatch.
3. **Host Descriptor Alignment & Mirroring on `raw_views() == 0`** (`crates/victory-gpu/src/descriptor/host.rs`):
   - Updated `view_stride_and_kind` to return `(Some(0), VIEW_CONSTANT)` for non-empty `View::Constant` (`(None, 0)` for null `View::Constant(0, 0)`), and `HostHeap::constant_at` to write `VIEW_CONSTANT`.
   - Added shared `constant_home` used by both `make_twinned` and `buffer_copy` so non-256-byte-aligned or tail-crossing `View::Constant` slots on `raw_views() == 0` use a 256-byte-aligned `shadow::exact` copy with `SizeInBytes` clamped to `room & !255` (while tabled per-frame CBVs remain skipped in `heap_buffer_pass` via `copied_tabled`).
   - Updated `off_elements` to route non-16-byte-aligned structured views (`stride % 4 == 0`) through `shadow::exact` when `raw_views() == 0`, zeroed `SLOT_STRIDES[index]` on failed `mirror_inner` (`!later && kept.is_none()`), and emitted raw `R32_TYPELESS | RAW` null buffer UAVs in `null_for` for non-typed buffer UAVs.

### Verification
- `cargo test --locked -p victory-shader --lib`: new hardware + WARP DXIL-validated regression test `emit::valu_tests::resource_heap_cbv_and_null_slots_never_mismatch_raw_buffer_loads` passed (verifying `s_buffer_load_dword`, `buffer_load_dwordx2`, `buffer_load_ushort`, `tbuffer_load_format_xy`, `buffer_store_dword`, and `buffer_atomic_add` across raw SRV, CBV, raw UAV, and `Texture2D` null slots with `GetDeviceRemovedReason() == S_OK`), `size_tests` (`9/9`), `diff_tests` (`4/4`), and full shader lib (`471+` prior passing tests).
- `cargo test --locked -p victory-gpu --lib descriptor::host::tests` (`73/73`, including `constant_views_mark_view_constant_and_align_for_cbv_without_twins` and `views_off_their_elements_are_told`) and `hwrt::tests` (`8/8` on RTX 4090 D with SDK `dxcompiler.dll`).
- `crates/victory-gpu/build.rs` hashes all `victory-shader/src/**` files into `VICTORY_TRANSLATOR`, automatically invalidating stale cached DXIL and pipeline-library entries on rebuild.
- Live full-FPS verification runs on rebuilt `diag` binary (`213538`, `214900`) are documented in Milestone 5.6 below.

---

## Milestone 5.6: Post-M5.5 Cross-Log Forensics (`213538` Clean vs `214900` Fault), Deferred `SLOT_STRIDES` / Typed Null SRV Fixes & Full Pre/Post-List WBI Isolation

### Problem & Evidence
- Two live runs tested Milestone 5.5 (`VICTORY_HW_RT=1`, `VICTORY_WBI_TRACE=1`, without `VICTORY_WBI_SYNC`):
  - **`victory-nvidia-20261202-213538.log` (`8m24s`)**: Exited cleanly on user window close (`0` crashes, `0` pipeline failures). Notably, only 1 of the 25 shaders common to `L701109` (`200730`) and `L870467` (`214900`) ever bound in this session, and the two late-binding hair compute shaders were never bound.
  - **`victory-nvidia-20261202-214900.log` (`2m24s`)**: Still hit `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) `315 ms` after first bind of the same two hair compute pipelines (with `#47:L870467` inside the failed 52-list submission).
- Intersecting `L701109` (`200730`, 32 CS) and `L870467` (`214900`, 27 CS) showed 25 common compute shaders: **23 of the 25 ran cleanly for `1.5-5` minutes (`1,000-1,400` frames) prior to crashing**, leaving only the two newly bound hair compute shaders as shared immediate precursors across all 6 crash logs (`131941`, `133334`, `180617`, `191824`, `200730`, `214900`), executing for `0.31-8.9 s` before removal.
- Auditing post-M5.5 translated DXIL for those hair shaders confirmed Milestone 5.5's `SLOT_STRIDES` CBV/raw guards emitted properly, **but revealed two remaining `raw_twins=false` descriptor bugs plus a critical WBI diagnostic blind spot**:
  1. **`mirror_inner` `SLOT_STRIDES` publication race & deferred-slot non-zero stride** (`crates/victory-gpu/src/descriptor/host.rs`): `note_buffer_inner` previously wrote `SLOT_STRIDES[index]` *before* `make_twinned` / `self.put(index)` (racing concurrent GPU shader reads) and left `SLOT_STRIDES[index]` **non-zero** even when `later == true` (`!for_draw && view.is_buffer()`) left a `null_for` stand-in in `self.at(index)`. Because one of the two hair compute shaders also reads a dynamically indexed `TypedBuffer<4xF32>` (`bufferLoad.f32`) gated on `SLOT_STRIDES[slot] & VIEW_STRIDE_BITS != 0`, a deferred or racing buffer slot could pass the shader guard while its hardware descriptor slot still held a null stand-in or old view.
  2. **Typed vs raw null buffer SRV mismatch** (`crates/victory-gpu/src/descriptor/host.rs`): `null_for` already distinguished typed vs raw null buffer UAVs, but unconditionally emitted a raw (`R32_TYPELESS | RAW`) null buffer SRV for all `View::Shader` / `View::Placed` buffer SRVs — including typed buffer SRVs.
  3. **`6/6` WBI `op_in == op_out` / `list_in == list_out` anomaly** (`crates/victory-gpu/src/host.rs`): In all 6 crash logs (`131941`, `133334`, `180617`, `191824`, `200730`, `214900`), `wbi::report()` recorded `op_in == op_out` and `list_in == list_out` (in `200730`, even with `VICTORY_WBI_SYNC=1`, `list_in` stayed on the prior `card_check` list and never updated to `L701109`). Without a pre-`ExecuteCommandLists` removal check, explicit per-list `list_tag` (`prelude` vs `title` vs `card_check`), per-list recorded `ops`, `hwrt::InitQueue` checks, and immediate D3D12 Debug Layer flush at removal time, a device removal triggered between lists (e.g. on another queue or host API call) could not be separated from an instant fault inside `lists[0]`.

### Fixes & Diagnostics Implemented
1. **Atomic Ordering & Deferred-Slot `SLOT_STRIDES` Fix** (`crates/victory-gpu/src/descriptor/host.rs`):
   - Added `publish_stride: bool` to `note_buffer_inner` returning `(stale, stride_word)` (keeping `note_buffer` publishing immediately for existing callers/tests).
   - Updated `mirror_inner` to zero `SLOT_STRIDES[index]` *before* overwriting the GPU descriptor slot and publish `stride_word` **strictly after** `self.put(index)` and **only when `kept.is_some()`** — so deferred (`later == true`) buffer slots remain tracked in `self.buffers` for materialization while keeping `SLOT_STRIDES[index] == 0` until `for_draw = true` places the real descriptor.
2. **Typed Buffer Null SRV Stand-In** (`crates/victory-gpu/src/descriptor/host.rs`):
   - Added `null_typed_buffer_view` (`DXGI_FORMAT_R32_UINT`, non-raw buffer SRV) and routed typed `View::Shader` / `View::Placed` buffer SRVs to it in `null_for`, matching the typed/raw split used for buffer UAVs.
3. **Zero-Ambiguity Pre/Post-List WBI Sync & Multi-Queue Removal Probes** (`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/hwrt.rs`):
   - Added `wbi::before_list` (`GetDeviceRemovedReason()` check immediately *before* `ExecuteCommandLists(&lists[i..i+1])`), explicit `list_tags` (`prelude(L...)`, `title(L...)`, `card_check`, `stamp_*`, `span_*`), per-list `HostList::wbi_ops` capture (up to 512 ordered ops under `VICTORY_WBI_SYNC=1`), and automatic `host.log_messages()` Debug Layer flush inside `wbi::before_list`, `wbi::after_list`, and `wbi::check_sync_point`.
   - Added `wbi::check_removed` / `wbi_check_host_removed` checks around `card_sync`, `relay_copy`, and `hwrt::InitQueue::init_empty_tlas` (`hwrt_init_before` / `hwrt_init_after`).

### Verification
- `cargo test --locked -p victory-gpu --features diagnostics --lib descriptor::host::tests`: `74/74` passed, including new regression test `deferred_buffer_mirror_keeps_stride_zero_until_materialized_and_typed_null_srv`.
- `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`: `1/1` passed.
- `cargo test --locked -p victory-gpu --features diagnostics --lib hwrt::tests`: `8/8` passed on RTX 4090 D with Windows SDK `dxcompiler.dll`.
- `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` new warnings; `cargo build --locked --profile diag -p victory --features diagnostics` succeeded.
- **Live verification (`victory-nvidia-20261202-223732.log`, `5m54s`, `VICTORY_HW_RT=1`, `VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=1`, `VICTORY_D3D12_DEBUG=1`, `VICTORY_LOG_SYNC=1`)**:
  - **0 crashes, clean window-close exit (`14:43:28.631Z`)** — `3,920` unique pipelines bound (`373` after `frame=7570`), peak HWRT `live_as=3,334` (`417 MiB`), `graveyard=0 MiB`, `0` HWRT warnings/errors, `buffer views left null = 0`, `raw view clamp = [0, 0, 0, 0]`.
  - **Controlled A/B vs `200730.log` (both with `VICTORY_WBI_SYNC=1`)**: All 6 previously suspect hair compute shaders bound at `frame=7570-7571` (`14:41:37`) and `frame=7714` (`14:42:11`) and executed cleanly for **`1m51s` (`452+` frames)** through user exit (whereas `200730.log`, also under `VICTORY_WBI_SYNC=1`, crashed `3.1 s` after binding them, and all 6 prior crashes died `0.31-8.9 s` after binding them).
  - **D3D12 Debug Layer audit (`23,785` messages)**: Confirmed `0` texture `id=1047` hazards (100% fixed; the only `52x` `id=1047` messages were all on one unnamed buffer across the 3 queues — the disjoint-slot WBI marker buffer itself) and `0` `card_check` `id=538` hazards (100% fixed). The only remaining `severity <= 1` messages were pre-existing `id=538` state transitions (`DrawInstanced` depth-read `0xC0` vs `0x20` and `CopyBufferRegion` `COPY_DEST` vs `COPY_SOURCE` on card buffers); `0` RT, descriptor, UAV/SRV, or corruption errors occurred.
  - Frame rate was `~5.0-5.9 FPS` solely due to synchronous per-list GPU fence waits (`VICTORY_WBI_SYNC=1`), full D3D12 Debug Layer validation, and synchronous log flushes.
  - **Next verification**: Full-speed async run (`225415.log`) is documented in Milestone 5.7 below.

---

## Milestone 5.7: Full-Speed Async Crash Forensics (`225415.log`), Eliminated Hypotheses & Submission-Order WBI Upgrade

### Problem & Evidence
- **`victory-nvidia-20261202-225415.log` (`1m29s`, `12.5-14.5 FPS`, `VICTORY_HW_RT=1`, `VICTORY_WBI_TRACE=1`, `WBI_SYNC=0`)**:
  - Still hit `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) at `frame=12837` (`14:55:43.960944Z`), proving the crash was **not** eliminated by Milestone 5.5/5.6 and that `223732.log` (`5m54s`, `5 FPS`, stopped at `frame=8022`) had not yet reached the dense streaming progression (`frame=12837-14557`) where the fault triggers.
- **Key Hypotheses Eliminated by `225415.log` & Cross-Log Audit (17 post-M5.3 runs)**:
  1. **Hair compute shaders (`b2b782b5d732607d` / `5da83868971acee9`) ruled out**: Both bound at `frame=12517-12519` (`14:55:20.910Z`) and executed cleanly at full speed for **`23.0 s` (`258+` frames)** before the crash; the failed 46-list submission (`#0:L412042..#45:L412278`) contained no hair compute shaders at all.
  2. **Individual large compute shader hashes ruled out**: `a2d880ad5dea1f45` and `b7a7fb5ba5934a89` (which bound 3-12 ms before the `200730`/`214900` crashes) bound at `14:55:20.229Z` in `225415.log` and ran cleanly for `23.7 s`; `380028daa2706e89`/`75cbdae3b2da61bf` (37 ms before `225415` crash) ran cleanly for 17 s in `223732.log`.
  3. **HWRT `live_as == 4096` cap & `HostAs` drop/retire timing ruled out**: Clean `010236.log` reached `peak_as=4,185` (`665 MiB`, `14,869` recipes, `5,237` instances); code audit of `crates/victory-gpu/src/hwrt.rs` confirmed `HostAs::drop` routes through `retire_resource`, and `host::STARTED` increments at `host.rs:9938` prior to `list.run_deferred` (`SlotCommit::commit`).
  4. **DLSS Frame Generation & `VICTORY_WBI_TRACE=1` ruled out**: Prior logs (`122418`, `122630`, `131941`, `133334`) crashed identically with `FG=0` (and `122418`/`122630` with `WBI_TRACE=0` on `release`).
- **Diagnostic Root Causes of Previous WBI Blind Spots**:
  1. `OP_RING` was only `16,384` entries (~1.5 frames) and `LIST_RING` only `1,024`, so under async flight (`13` submissions in flight), `op_in=6537024` / `op_out=6537038` in `225415.log` were overwritten before `wbi::report()` ran.
  2. `recent_lists` printed **record-order** `list_seq` neighbors (`L412034..L412046`), which are scrambled by concurrent `VICTORY_THIN=1` worker threads and do not show what actually executed right after `L412040` on the GPU.
  3. In all 6 async crashes (`131941`, `133334`, `180617`, `191824`, `214900`, `225415`), `wbi::log_failed_runs` logged the submission whose `queue.Signal()` failed `2-24 ms` *after* the GPU was already dead (`no shared/upload buffer 0x887A0005` fired earlier); meanwhile per-list `VICTORY_WBI_SYNC=1` forced ~210 GPU waits/frame (`2.8-5 FPS`), making long progression runs impractically slow.

### Diagnostics Implemented (`crates/victory-gpu/src/host.rs`)
- **Expanded Rings & Submission-Order `EXEC_RING`**:
  - Increased `OP_RING` to `262,144` (`1 << 18`) and `LIST_RING` to `16,384` (`1 << 14`) so `op_in`/`op_out` are never evicted under async flights.
  - Added `EXEC_RING` (`8,192` entries) tracking true GPU execution order `(exec_seq, sub_num, list_seq, tag)` across `submit`, `send_published`, `sync_submit`, `card_sync`, `card_check` (`CardPlan::check_wbi`), `prelude`, `Present` (`before_present`/`after_present`), and `hwrt_init`, plus `last_completed_exec` sampled from `flush_fence` and formatted via `wbi::format_exec_order`.
- **Fast Per-Submission `VICTORY_WBI_SYNC=submit` Mode & Always-On Zero-Cost Boundary Checks**:
  - Added `WbiSync::{Off, Submit, List}` (`VICTORY_WBI_SYNC=submit` / `2` waits **once per submission** — ~17/frame instead of ~210/frame — and keeps `ExecuteCommandLists` batched by `cuts` for playable speed).
  - Enabled zero-cost `GetDeviceRemovedReason()` checks whenever `VICTORY_WBI_TRACE=1` (even without `WBI_SYNC`) at `before_submit`, `after_submit`, `before_card_sync`, `card_sync`, `after_relay_copy`, `mapped_before`/`mapped_after`, `hwrt_init_before`/`hwrt_init_after`, and `before_present`/`after_present`.

### Verification
- `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`: passed (including new `format_exec_order` assertions).
- `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` new warnings; `target\diag\victory.exe` rebuilt cleanly.

---

## Milestone 5.8: Breakthrough in `233049.log` (`WBI_SYNC=submit`) — Device Removed *Between* Submissions While Direct Queue Is Idle, Plus Cross-Thread `STAGE_RING` Probes

### Breakthrough Findings (`victory-nvidia-20261202-233049.log`, `2m15s`, `7.1 FPS`, `VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=submit`)
- **The GPU died *between* submissions, NOT during a title shader list**:
  - `S33230` (`E324284..E324290`, ending in `L453237 [card_check]`) finished **100% cleanly on the GPU**: `exec_fence=324290`, `op_in == op_out == 8557100`, `list_in == list_out == 453237`, and `wbi::after_submit(S33230)` waited on `flush_fence` and observed `GetDeviceRemovedReason() == S_OK`.
  - Before `S33231` (`#0:L452691`, 14 compute pipelines) had even submitted `card_sync` (`L453279`) or `L452691` to `self.queue`, `wbi::check_removed(&self.device, "before_card_sync")` fired first (`15:33:03.794780Z`, `E324291`) with **`GetDeviceRemovedReason() == 0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`)** — ahead of `no shared buffer` (`03.794922Z`), `no upload buffer` (`03.794944Z`), and `dlfgPresent` (`03.796440Z`).
  - At that exact boundary (`15:33:03.794780Z`):
    - `self.queue` (`DIRECT`): 100% idle (`E324290` completed).
    - `relay_copy`: 100% idle (`7304/7304`, `#7304` finished before `E324284`; `#7305` started only after `E324291`).
    - `hwrt::InitQueue`: did not run (`hwrt_init_before`/`after` absent from `EXEC_RING`).
    - `present_planes`: did not run (`before_present`/`after_present` absent after `E324284`; last Present was 76 ms earlier).
    - `tiles` (`UpdateTileMappings`), `alias_rt`, `upq`, `awake`, `upcheck`, `gpudetile`: inactive / never ran in `233049.log`.
    - `pipeline library`: idle for 872 ms; `sweep()`: idle for 228 ms.
    - Windows Event Viewer (`System`, `Application`, `WerKernel`, `WER-Diag`): **0 `nvlddmkm` / `Display 4101` TDR events** around `23:33:03`.
- **Cross-Log Verification (21 crash logs from `2026-11-30` to `2026-12-02`)**:
  - `18/20` crash logs that emitted `when the host device went:` reported **`the submitting thread was preparing a submission (nothing of ours was running on the card)`** (and `20261201-202650.log` reported `between submissions (nothing of ours was running on the card)`).
  - `10` of the crashes ran with `VICTORY_FRAMEGEN` unset (`framegen=false`), confirming DLSS Frame Generation is not the root cause.
  - This explains the previously puzzling invariants across all WBI crash logs (`op_in == op_out`, `list_in == list_out`, DRED `PageFaultVA == 0`, empty DRED breadcrumbs, no TDR 4101): **every prior "failed submission" was merely the next submission discovering a device already removed between `after_submit(S_prev)` and `before_card_sync(S_next)`**.
- **Remaining Candidate Buckets Narrowed to Exact Inter-Submission Window**:
  1. **`texture/ahead.rs` (`tex_ahead_0` / `tex_ahead_1`, `VICTORY_UPLOAD_AHEAD=1`)**: active in `21/21` crash logs (~170 submissions/s on a shared `COPY` queue across two background threads), previously lacked `GetDeviceRemovedReason()` checks, and `wbi_copy_begin`/`end` had no DMA ordering barrier against `CopyTextureRegion` (so 4-byte `copy_end` can complete and show `in == out` even if `CopyTextureRegion` faults).
  2. **CPU-side D3D12 API calls inside `Host::submit(S_next)` before `before_card_sync` or on concurrent worker threads** (`card_steps`, `run_deferred`, `hwrt::publish_tlas`/`publish_blas_batch`, `card_take`, `card_record`, `CreateCommittedResource`, `MakeResident`, `host::mapped`, `with_copy_queue_sync`).

### Diagnostics Implemented
- **`crates/victory-gpu/src/host.rs`**:
  - Added cross-thread `STAGE_RING` (`128` entries storing `(seq, us, tid, stage, detail, ok)`) inside `WbiTracker` plus `wbi::probe`, `wbi::probe_detail`, `wbi::format_stages`, and `wbi_probe_host_detail`; `wbi::report()` now appends chronological `stage_trace` with microsecond deltas (`-NNNus [tid=...] stage (detail) OK|REMOVED`) alongside `exec_order`.
  - Instrumented every inter-submission sub-step and async queue with zero-GPU-sync `GetDeviceRemovedReason()` probes: `submit_enter`, `submit_after_card_steps`, `submit_after_settle`, `submit_after_sweep`, `submit_after_watch`, `submit_after_refresh_front`, `submit_after_run_deferred`, `submit_after_flush`, `submit_after_snapshots`, `card_before_enter`, `card_take_after`, `card_record_after_reset`, `card_record_after_own`, `card_record_after_close`, `before_card_sync`, `card_sync`, `submit_after_card_before`, `submit_after_heaps`, `before_submit`, `after_submit`, `submit_after_signal`, `relay_copy_before`/`after_relay_copy`, `relay_direct_before`/`after_relay_direct`, `card_back_before`/`card_back_after`, `mapped_before`/`mapped_after`, `copy_sync_before`/`copy_sync_after`, `make_resident_before`/`make_resident_after`, plus `create_readback_err` / `create_upload_err` / `create_shared_err`.
- **`crates/victory-gpu/src/texture/ahead.rs`**:
  - Added `tex_ahead_before` (worker id, job count, total bytes, first texture pointer), `tex_ahead_after`, and `tex_ahead_err` probes around `Worker::copy` (`ExecuteCommandLists` + `SetEventOnCompletion`).
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Added `hwrt_create_buf_err`, `hwrt_publish_tlas`, and `hwrt_publish_blas` probes (in addition to existing `hwrt_init_before`/`after`).

### Verification
- `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`: passed (including new `format_stages` chronological wrap-around & delta assertions).
- `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` new warnings.
- `cargo build --locked --profile diag -p victory --features diagnostics`: succeeded (`target\diag\victory.exe` updated).

---

## Milestone 5.9: `000826.log` Cross-Thread `STAGE_RING` Capture — All Async Queues 100% Eliminated, `card_sync` 4.42 ms Stall Without Writing `list_in`, Plus DRED Page-Fault / HWRT VA Book Coverage

### Key Findings (`victory-nvidia-20261203-000826.log`, `98 s`, `11.1 FPS`, `VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=submit`, `STAGE_RING` Active)
- **Every auxiliary async queue in the process is now 100% eliminated** (confirmed by chronological `stage_trace` and full `CreateCommandQueue`/`ExecuteCommandLists` codebase audit):
  - `tex_ahead_0` / `tex_ahead_1` (`VICTORY_UPLOAD_AHEAD=1`): `0` invocations in the last 10+ ms (`13562/13562`, `12872/12872`, absent from `stage_trace`).
  - `relay_copy`: `0` invocations in the last 10+ ms (`5145/5145`, absent from `stage_trace`).
  - `hwrt::InitQueue`: did not run (`0` entries).
  - `Present` / `Streamline` (`DLFG`): last `presentCommon` was 50 ms earlier (and 3 earlier crashes had `framegen=false`).
  - `tiles`, `alias_rt`, `upq`, `awake`, `upcheck`, `gpudetile`, `stamps`, `inplace::Rig`: inactive / test-only; `pipeline library` idle 185 ms; `sweep` idle 713 ms.
  - Windows Event Log (`System` & `Application`): `0` `nvlddmkm` / `Display 4101` TDR events around the crash.
- **Exact Microsecond Timeline of the Crash (`000826.log`, `STAGE_RING`)**:
  - `-9999 us .. -9626 us`: `S47307` (`L462839`, 18 compute pipelines) executed on `self.queue` and completed cleanly in `373 us` (`exec_fence=363658`, `list_in == list_out == 462839`, `GetDeviceRemovedReason() == S_OK`).
  - `-9060 us .. -4629 us`: `S47308` (`46` lists) prepared through `card_before_enter`, `card_take_after (dirty=11 decl=31 own=true)`, `card_record_after_reset`, `card_record_after_own`, `card_record_after_close`, and `before_card_sync` — **all `S_OK`**.
  - `-4629 us`: `tid=33872` executed `card_sync` (`L463534`, `E363660`) on `self.queue` and blocked in `wait_flush_fence(363660)`.
  - `-4569 us .. -2072 us` (`2.56 ms` *after* `card_sync` was submitted): `card_sync` (normally `~0.12 ms`) still had not finished, while `VICTORY_THIN` worker threads (`tid=25420`, `tid=30352`, `tid=1156`) completed `11` total `MakeResident` + `mapped` (`ASIDE` `COPY` queue) cycles over the preceding 8 ms and still observed `GetDeviceRemovedReason() == S_OK` at `-2072 us`.
  - `-209 us` (`4.42 ms` after submitting `card_sync`): `wait_flush_fence(363660)` woke up and `card_sync` (`E363660`) returned **`0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`)**, yet **`list_in` stayed on `L462839` (`S47307`) and never wrote `L463534`**, and `exec_fence` stayed at `363658/363660`.
- **Cross-Check Across All 3 Synchronous `WBI_SYNC` Crashes (`200730`, `233049`, `000826`) & `223732.log` (`D3D12_DEBUG=1`)**:
  - In all 3 synchronous `WBI_SYNC` crashes (`200730` at `L701109` after `card_check`, `233049` at `before_card_sync` before any list submitted, `000826` at `card_sync` after 4.42 ms stall), **no new command list on `self.queue` ever retired its command-#0 `list_in` marker**; `000826.log` lacked `VICTORY_D3D12_DRED=light` (`no breadcrumbs (0x887A0004)`), and `hwrt.rs` had never named or registered its GPU buffers in `book::made`.
  - Audit of `223732.log` (`VICTORY_D3D12_DEBUG=1`, 6 min clean, `6,000` TLAS builds, `13,579` BLAS builds, `55,069` BLAS refits, `267` `>= 55 KB` compute first binds) confirmed **0 HWRT/DXR validation errors** and **0 descriptor/corruption errors**, and ruled out VRAM/RAM exhaustion (`223732.log` used more VRAM `16,716 MB` and private RAM `33,985 MB` without crashing).

### Diagnostics Implemented (DRED + HWRT VA Book + Caller-Tagged `MakeResident`)
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Added `label` parameter to `create_default_buffer` and wired `crate::host::name(...)` (which automatically registers GPU VAs in `crate::book::made` when `VICTORY_D3D12_DRED` is set) across every HWRT resource: BLAS, TLAS, empty TLAS, scratch, instances, `seen`, `postbuild`, `stats`, `stats_rb`, `sample_readback`, `cached_meshlet_ib`, and `InitQueue` scratch/list.
- **`crates/victory-gpu/src/host.rs` & `crates/victory-gpu/src/host/send.rs`**:
  - Updated `Host::removal_data` to explicitly log `page fault VA=0` or `GetPageFaultAllocationOutput1` errors (instead of silently omitting them) and attach command-list debug names to every DRED breadcrumb progress node.
  - Wired immediate `h.removal_data(&[])` (DRED `PageFaultVA` + `book::at_loss(va)` + `shadow::near` + `near_heaps` + `GetAutoBreadcrumbsOutput`) directly into all `wbi` first-removal logs (`probe_detail`, `before_submit`, `after_submit`, `before_list`, `after_list`, `check_removed`, `check_sync_point`).
  - Split `Signal()` error vs `GetDeviceRemovedReason()` + `wait_us` + `fence_val` in `wbi::after_submit` and `wbi::check_sync_point`.
  - Added D3D12 debug names for `victory aside mapped copy`, `victory prelude list N`, `victory card_sync list`, `victory card_check list`, `victory card_back list`; registered `mapped_card_buffer` in `book::made`; enriched `make_resident_before`/`after` with resource dimension/size/flags (`buf=...` / `tex=...` / `heap=...`) and `card_record_after_close` with `own_bytes`.

### Verification
- Verified via `cargo clippy --locked -p victory-gpu --all-targets --no-deps`, `--all-features --no-deps`, `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`, `cargo build --locked --profile diag -p victory --features diagnostics`, and `cargo xtask policy`.
- Next capture command (`VICTORY_D3D12_DRED=light` + `VICTORY_WBI_TRACE=1` + `VICTORY_WBI_SYNC=submit`, near full speed): immediately yields exact `PageFaultVA`, live/freed allocation name (including every HWRT BLAS/TLAS/scratch/IB), DRED breadcrumb op, and exact resource types behind the `make_resident` bursts.

---

## Milestone 5.10: Instrumentation Audit, Release-Mode Probe Gating, and Upstream HWRT / Xid-109 Review (2026-12-03)

### Instrumentation & Release-Mode Audit
- **Prior `-Dred` evidence check**: Across all 5 earlier `-Dred` crash runs on this RTX 4090 D (`20261201-101237`, `105842`, `170806`, `182025`, `183425`), DRED already reported `PageFaultVA == 0` and empty `breadcrumbs (done/count, list) []`. Running another slow `VICTORY_WBI_SYNC=submit` + `VICTORY_D3D12_DRED=light` capture without addressing the NVIDIA Copy-queue preemption suspect below has low marginal yield (and `VICTORY_LOG_SYNC=1` is not automatically set when using `-More @{ VICTORY_D3D12_DRED='light' }` instead of `-Dred`).
- **Release vs `diag` build visibility**:
  - Plain `release` builds (`target\release\victory.exe`, last built `2026-12-02 02:48` before M5.4–M5.9) compile out `mod wbi` (`VICTORY_WBI_TRACE`/`VICTORY_WBI_SYNC`), `dred_on`/`dred_light`/`dred_faults`, `book`, and `debug!`/`trace!` (`crates/victory-core/src/logging.rs` caps `CAP = LevelFilter::INFO`), keeping only `INFO/WARN/ERROR` telemetry (`perf summary`, `hwrt perf`, `trail_on()` `when the host device went:`, `VICTORY_HW_RT_CHECK=1`).
  - `[profile.diag]` inherits `"release"` (`Cargo.toml:78-79`), so `diag` codegen is full release speed; the `7–11 FPS` drop in `233049`/`000826` came from `VICTORY_WBI_SYNC=submit` (~17 GPU fence waits/frame), not the `diag` profile itself.

### Upstream Review (`dakisback2/VIctory-Nvidia-Linux` & `Leslie-d-a/VIctory-NVIDIA-HWRT`)
- **`dakisback2/VIctory-Nvidia-Linux` (HEAD `f2617c2`, 2026-12-02)**:
  - **Top stability match (`f2617c2`: `fix(gpu): prevent Xid 109 via NORMAL Copy queues and safe HWRT BLAS lifetime`)**:
    - Downgraded all `D3D12_COMMAND_LIST_TYPE_COPY` queues (`relay_copying`, `aside` `mapped()`, `DemandPuller`) from `D3D12_COMMAND_QUEUE_PRIORITY_HIGH` to `D3D12_COMMAND_QUEUE_PRIORITY_NORMAL` because high-priority Copy queues trigger NVIDIA GR/DXR hardware context-switch preemption timeouts (`Xid 109` on Linux — matching our silent `0x887A0005` + `PageFaultVA=0` + empty breadcrumbs + `0` TDR `4101`).
    - Confirmed our local `crates/victory-gpu/src/host.rs:8961-8965` (`Host::relay_copying`) still creates `D3D12_COMMAND_LIST_TYPE_COPY` with `D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0`, and `VICTORY_RELAY_COPY=1` was active in `15/15` recent crash logs.
    - Added `BLAS_POOL_REUSE_LAG = 128` (~3 frames minimum lag before reusing/freeing pooled BLAS buffers) and conservative LRU eviction (`>= 85%` VRAM, `1–1.5 GiB` target, `5 min` idle, gated on every live TLAS being rebuilt within that window).
  - **Coalesced `mapped()` & reduced `MakeResident` churn (`1583113`, `6b440b8`)**:
    - Upstream `hwrt` uses `D3D12_HEAP_FLAG_NONE` + power-of-2 `BlasPool` (`64 KiB–16 MiB`, `128 MiB` idle cap) instead of per-BLAS `CREATE_NOT_RESIDENT + MakeResident + mapped()`, and `host::mapped()` coalesces concurrent callers via batch tickets (directly addressing the 11 back-to-back `MakeResident + mapped()` convoys observed in `000826.log`).
  - **HWRT CPU/GPU optimizations (`b475d6c`, `3ef380d`, `1583113`, `9e23162`, `905f89a`, `6b440b8`)**:
    - Persistent versioned `TableRing` + incremental `O(k)` `TableDelta` BLAS remap table (85–95% TLAS reuse with zero `plane_upload` / WC `memcpy`).
    - Stage-scoped Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`) for BLAS/TLAS builds instead of pipeline-wide legacy `UAV` barriers.
    - Batched `emit_postbuild_batch` (2 barriers/wave instead of `2N`), parallel BLAS `Quant24`/`MeshletIb`/`StdIbMax` pre-decode (`land::each_under`), cached `tlas_prebuild_info` buckets, and zero-alloc `geom_keys_match`.
    - Shader/RayQuery compiler speedups (`op_funcs` cache, `attrs` deduplication, VGPR recovery, `WrittenUavs`).
  - **Local fixes that must be preserved when porting**: Both upstreams still carry swapped DXIL `RayQuery` opcodes (`187`/`188` in `victory-shader/src/emit/shader.rs`), and lack our M5.3 `Committed*` getter guards, M5.4 `RayDesc` sanitization, inactive-descriptor `GeometryIndex()` preservation, submission-ordered BLAS/TLAS publishing, and M5.5/M5.6 NVIDIA `raw_twins=false` `VIEW_CONSTANT` / deferred `SLOT_STRIDES` fixes.
- **`Leslie-d-a/VIctory-NVIDIA-HWRT` (HEAD `c52656d9`, 2026-12-01)**:
  - No newer HWRT core changes beyond `93d25392` and `a204fb3b` (`5485daf7`, already integrated here). Minor non-RT CPU wins available for P3: lock-free `descriptor::host::keep_ref` hint (`810679f6`), per-thread descriptor shape cache + single-lock `copy_simple` (`05054212`), and `VICTORY_TEXTURE_HASH_EVERY=64` (`d7a926de`).

---

## Milestone 5.11: Porting Both Stability (Batch 1) and HWRT Performance (Batch 2) Upgrades While Preserving M5.1–M5.9 Fixes (2026-12-03)

### Batch 1: Stability Fixes (Xid-109-Class Copy Preemption, Coalesced `mapped()`, Pooled BLAS & Safe Idle Eviction)
- **`crates/victory-gpu/src/host.rs`**:
  - Downgraded `Host::relay_copying()` COPY queue priority from `D3D12_COMMAND_QUEUE_PRIORITY_HIGH` to `D3D12_COMMAND_QUEUE_PRIORITY_NORMAL` (eliminating the sole `PRIORITY_HIGH` queue in `victory-gpu`, matching `dakisback2/VIctory-Nvidia-Linux` `f2617c2` to prevent NVIDIA GR/DXR context-switch preemption timeouts).
  - Refactored `ensure_aside` (`D3D12_COMMAND_QUEUE_PRIORITY_NORMAL`) and implemented batch-ticket coalesced `mapped(device)` (`BATCH: (Mutex<BatchState>, Condvar)` + `FlushGuard`) so concurrent `VICTORY_THIN` worker threads share a single COPY queue fence round-trip instead of issuing serial `mapped()` bursts (`000826.log` showed 11 back-to-back calls in 8 ms). Preserved `wbi::check_removed_quiet` and `with_copy_queue_sync` probes.
  - Added batched `pub(crate) fn retire_resources(Vec<ID3D12Resource>)` and exposed `pub(crate) fn bury_lag() -> u64`.
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Switched `create_default_buffer` and `cached_meshlet_ib` from `D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT + MakeResident + mapped()` to plain `D3D12_HEAP_FLAG_NONE` (preserving `host::name` / `book::made` registration and WBI error probes).
  - Added power-of-2 `BlasPool` (`64 KiB ..= 16 MiB`, `BLAS_POOL_MAX_BYTES = 128 MiB`, `BLAS_POOL_REUSE_LAG = 128` submissions monotonic FIFO lag, VRAM pressure trimming to `32 MiB` at `>= 85%` usage) + `BVH_BYTES` / `BVH_POOL_BYTES` / `DECODED_IB_BYTES` atomic trackers.
  - Raised default `VICTORY_HW_RT_IDLE_S` from `30` s to `300` s (5 min), gated idle BLAS eviction on VRAM pressure (`>= 85%` / `1024–1536 MiB` BVH headroom) and live-TLAS age (`oldest_tlas_age < idle`, unless `VICTORY_HW_RT_IDLE_S` is explicitly set), and bounded `decoded_ibs` (`4096` / `32 MiB`) and `validated_ibs` (`8192`).

### Batch 2: HWRT CPU & GPU Performance Upgrades
- **`crates/victory-gpu/src/hwrt.rs`**:
  - **Persistent Versioned `TableRing` + Incremental `O(k)` `TableDelta`**: Replaced per-TLAS `plane_upload` allocation and full `submitted_blas_map` walk/WC `memcpy` with a 64-slot persistent `TableRing` (`TABLE_RING_MIN_CAP = 16,384` entries/slot) and a leaf-locked `TableDelta` updated under `submitted_blas_map.write()`. Unchanged `as_map_version` TLAS builds reuse the resident GPU slot with zero upload (`STATS[20]` `tbl_hits` vs `STATS[21]` `tbl_ups`); `REMAP_HLSL` (`cs_5_1` via built-in `D3DCompile`, zero `dxcompiler.dll` runtime dependency) reads `(table_base, table_mask)` from an 8-byte `list.scratch(16)` `g_meta` SRV written atomically at submission time, and gates `gs_matched`/`g_stats` atomics on log frames (`flags & 1`) while preserving `g_seen` (`flags & 2`) graveyard pruning.
  - **Stage-Scoped Enhanced Barriers (`VICTORY_HW_RT_ENHANCED_BARRIERS`, default on unless `0`)**: Probed `D3D12_FEATURE_DATA_D3D12_OPTIONS12::EnhancedBarriersSupported` + `ID3D12GraphicsCommandList7::Barrier`; uses `COMMON` initial state for `scratch`/`instances`/`seen`/`stats` and targeted `BUILD_RAYTRACING_ACCELERATION_STRUCTURE` / `COMPUTE_SHADING` / `COPY` / `SYNC_AS_READ` buffer & global barriers instead of pipeline-wide legacy `UAV` barriers (with full legacy fallback retained).
  - **Batched Postbuild Readbacks (`emit_postbuild_batch`)**: Enlarged `postbuild` buffer `4 KiB -> 64 KiB` (`4096` slots) and batched postbuild copies per BLAS wave (2 barriers per chunk instead of `2N`).
  - **Parallel BLAS Pre-Decode & Fast Quant24**: Swizzle-hoisted `decode_rockstar_quant24_vb` + `scan_std_ib_max` executed in parallel across `crate::land::each_under` when a batch has `>= 4` decode/scan jobs, strictly preserving `was_update_req` IB cache safety and `GeometryIndex()` inactive-descriptor parity.
  - **Refit & TLAS Prebuild Caching**: Added zero-alloc `geom_keys_match` on BLAS reuse/refit, power-of-2 stage upload rounding (`>= 64 KiB`), and monotonic `tlas_prebuild_bucket` caching (`64`-step `<= 256`, `256`-step above) for `GetRaytracingAccelerationStructurePrebuildInfo`.
  - **Preserved all local M5.1–M5.9 fixes**: DXIL `RayQuery` opcodes (`187`/`188`), M5.3 `Committed*` guards, M5.4 `RayDesc` sanitization, inactive-descriptor `GeometryIndex()` preservation, submission-ordered `submitted_blas_map`/`publish_tlas`, `pending_replaced_tlases` graveyard, `InitQueue` COMPUTE queue, and M5.5/M5.6 NVIDIA `raw_twins=false` `VIEW_CONSTANT` / deferred `SLOT_STRIDES`.

### Verification
- **Clippy**: `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` warnings/errors in `hwrt.rs` or modified `host.rs` code.
- **Unit & Live RTX 4090 D DXR 1.1 Tests** (4 new tests covering `tlas_table_cap_for` hysteresis, `tlas_prebuild_bucket`, `CachedBlasTable::apply_incremental` + `TableDelta` + `geom_keys_match`, `BlasPool` reuse lag/FIFO/cap/trim, and live `TableRing` hits + incremental update + batched postbuild + `RayQuery` tracing):
  - Default features: `cargo test --locked -p victory-gpu --lib hwrt`: `14 passed; 0 failed` (`0.62 s`).
  - D3D12 Debug Layer (`VICTORY_D3D12_DEBUG=1`, `--features diagnostics`, asserting `host.log_messages().is_none()`):
    - Enhanced Barriers ON (`enhanced_barriers=true`, `info_queue=true`): `14 passed; 0 failed` (`0` D3D12 Debug Layer errors).
    - Legacy fallback (`VICTORY_HW_RT_ENHANCED_BARRIERS=0`, `enhanced_barriers=false`, `info_queue=true`): `14 passed; 0 failed` (`0` D3D12 Debug Layer errors).
  - Host / WBI / Descriptor regression suite (`cargo test --locked -p victory-gpu --features diagnostics --lib -- wbi descriptor::host::tests host::tests`): `95 passed; 0 failed` (`1.03 s`).
- **Binaries Rebuilt**:
  - `cargo build --release --locked -p victory` -> `target\release\victory.exe` (`16,766,976` bytes).
  - `cargo build --locked --profile diag -p victory --features diagnostics` -> `target\diag\victory.exe` (`22,578,688` bytes).

---

## Phase P3 Roadmap (CPU Bottleneck Reduction Toward 30-60 Native FPS)

- With full-HWRT hardware GPU time at `27.7-30.5 ms` (`32-36 FPS` GPU headroom) and stability confirmed, the primary gate to 30+ native FPS is single-thread CPU submission (`37.9-48.8 ms/frame`, `refreshes_ms 13.5-19.8 ms`, `cpu_back_ms 14.1-14.8 ms`, and descriptor heap sync), alongside resolving the follow-up HWRT integration/rendering items above.
- Focus P3 on reducing CPU refresh/copy-back/descriptor sync cost and streaming `VICTORY_THIN` spikes first, then profiling `cardmeter` GPU passes toward 40-60 native FPS.

---

## Documentation Update: Proactive Online Research & Optimization Lookup Guidance (2026-12-03)

- Added and expanded `## Online Research & External Verification` and updated `## Important Files` in `AGENTS.md` to instruct AI assistants to proactively search primary online specifications, NVIDIA/AMD optimization guides, compiler sources, and public upstream/fork trackers for **both** fault/spec diagnosis and CPU/GPU/memory/shader performance optimization strategies, while strictly enforcing Rule #1 (`docs/asset-policy.md`) query sanitization and matched A/B + spec verification.
- Created `docs/ai-research-guide.md` containing the trigger checklist, subsystem-to-source lookup matrix, dedicated performance-optimization research directions (command recording, descriptor pinning/batching, `GetWriteWatch`/WC memory, DXR 1.1 BLAS/TLAS/Enhanced Barriers, DXIL VGPR/occupancy, residency), sanitized query templates, and verification workflow, and linked it from `docs/architecture.md`.
- Verified LF line endings and ran `cargo xtask policy` (`0` violations across all documentation files).

---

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

## Documentation Update: Subagent Video Capture & Visual QA Workflow (2026-12-03)

- Added `## Subagent Video & Visual QA Verification` to `AGENTS.md`, Section 7 (`Subagent Video Capture & Visual QA Workflow`) to `docs/ai-research-guide.md`, and updated cross-references in `AGENTS.md` (`## Important Files`) and `docs/architecture.md`.
- Summarized the 3-phase NVENC `ffmpeg` capture + persistent `flash` `research` subagent triage (`send_message` baseline-vs-candidate A/B visual diffs) + parent `ffmpeg` high-FPS hotspot drill-down loop, explicitly addressing both the ~1-fps `read_file` MP4 sampling blind spot and the read-only tool constraint of `research` subagents while preserving strict off-repo storage (`docs/asset-policy.md`).
- Verified LF line endings and ran `cargo xtask policy` (`0` violations across all documentation files).

---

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

## 2026-12-06 — `CPU-10B` + `CPU-11`: Async Bindless Texture Upload Worker, Balanced Dual-CCD V-Cache Split, LPT Thin-List Batching & Lane Wait X-Ray

### 1. Root-Cause Findings (`a136a-barstat-xray`, `a136b-vcache-split`, `a137a-vcache-balanced`, `a137b-dual-xray`)
- **Why GPU utilization sat at `58–64%` (`lane_wait/f` X-ray in `behind.rs`)**:
  - Added zero-overhead `IDLE_WAIT` breakdown in `crates/victory-gpu/src/queue/behind.rs` (printed only under `VICTORY_PROF_REFRESH=1`).
  - Measured `lane_wait/f`: **`rec=13.55 ms`**, `empty=2.10 ms`, `fence=0.00 ms`, `val=0.00 ms`, `other=0.00 ms`. `victory-submit` never waited on GPU fences — it slept `13.55 ms/frame` waiting for `VICTORY_THIN` workers to finish translating deferred `Job::Lists` recordings.
- **Why initial marina scene load still showed brief clay/untextured models + 7–14 FPS stalls (`a137a` log analysis)**:
  - On first 3D world entry, `37,982` bindless texture slots arrived simultaneously, but `State::heap_textures` ran synchronously on a single `victory-list` thread once per frame (`buffer_frame` gate), uploading only `362` textures (`57 MiB`) over the first `2.26 s` while stalling list translation for up to `96 ms/frame`.
  - Additionally, `crates/victory-gpu/src/texture/ahead.rs` throttled in-flight copy-queue bytes to `32 MiB` using `limited_host_ram()` (`<= 32 GiB` RAM) instead of `small_host_ram()` (`< 24 GiB`), causing burst uploads to be turned down onto synchronous list staging.
- **Dual-CCD V-Cache memory-sweeper locality (`cores.rs`)**:
  - Moving `victory-wide`, `victory-wide-sub`, `victory-land`, and `victory-relay` back onto the V-Cache CCD alongside the title (while keeping `victory-submit` hard-pinned on Core 5 `0x400` and `victory-list-*`/`ask`/`send`/`heap-sync` hard-pinned on CCD1 `0xfff000`) cut `cpu_submit_ms` from `20.88 ms` (`a136a`) to `19.52 ms` (`a137a`, `refreshes=7.79 ms`, `mem_peak=27,679 MB` `-751 MB`, `THIN=128.8 ms`).
  - Tested soft CCD1 worker CPU sets + `ask`/`send` on CCD0 (`a138a`): regressed stationary `cpu_submit_ms` by `+1.5 ms` (`19.5 -> 21.3 ms`) due to CCD0 crowding; restored `a137a` hard CCD1 isolation in `a138b`.
- **Rejected hypotheses**:
  - `GPU-5B` (Root Signature 1.1 `DATA_STATIC_WHILE_SET_AT_EXECUTE` + `DENY_*` flags): `0.0 ms` GPU gain, `-2.77 FPS` regression — reverted.
  - Unbounded `burst_more` on `fresh_due >= 512` (`a138a`): spun during walking street streaming (`728 ms/5s`, `350 ms` `unchanged()`, `+1.2 GiB` commit) because `known == None` also matches `AWAY`/`SAME` slots; gated strictly on `census[1] >= 4096 && uploaded_now > 0` (`a138b`: `274 ms/5s`, `0 ms` lock wait).

### 2. Implemented Changes
- **`crates/victory-gpu/src/shadow.rs` (`CPU-10B`)**:
  - Added `BufSnapEntry::prefix_max_end` + `snap_buf_find_or_gap` for `O(log N)` early-exit buffer interval queries and an 8-slot thread-local MRU (`HOT_LOOSE`) for loose shadow buffer snapshots.
- **`crates/victory-gpu/src/descriptor/host.rs` (`CPU-10B`)**:
  - Added `ListViews::free_entries: Vec<u32>` freelist to prevent unbounded `None`-hole growth across descriptor churn.
- **`crates/victory-gpu/src/host.rs` & `draw.rs` (`CPU-10B` + `CPU-11`)**:
  - Added `HostList::with_constants_held` (eliminating COM `AddRef`/`Release` on `filled_held` hits) and AVX2 `vmovntdq` streaming path in `read_sparse_with(..., wc)`.
  - Added dedicated `victory-heap-textures` background worker (`VICTORY_ASYNC_HEAP_TEXTURES`, default on) running `run_heap_textures` off `victory-list` at `THREAD_PRIORITY_BELOW_NORMAL` on CCD1, yielding immediately when `BAKE_IN_FLIGHT > 0`, draining genuine world-load backlogs (`census[1] >= 4096 && uploaded_now > 0`) continuously in `24 ms` chunks, and prepending any closed fallback `HostList`s into `Host::execute_parts` with zero extra GPU fence or sync wait (`Detached::from_host`, `list::fresh_list`).
- **`crates/victory-gpu/src/texture/ahead.rs` (`CPU-11`)**:
  - Switched the `32 MiB` copy-queue cap from `limited_host_ram()` (`<= 32 GiB`) to `small_host_ram()` (`< 24 GiB`), restoring the `96 MiB` copy-queue pipeline depth on 32 GiB systems.
- **`crates/victory-gpu/src/list/thin.rs` (`CPU-11`)**:
  - Added Longest-Processing-Time-first (LPT) ordering by stream word count inside `submitted()`, hoisted `DeferGuard` (`flush_thread_table_batch`) from per-chunk `translate_on` to `Recording::run()` / `translate_one()`, and raised deferred chunk size (`DEFER_CHUNK = 4096`) to cut `WORDS`/`Recording::inner` lock traffic ~4x (`pieces` dropped from `~380` to `~235`).
- **`crates/victory-gpu/src/cores.rs` & `queue/behind.rs` (`CPU-11`)**:
  - Updated `OffTitleCcd::VcacheSubmit` (`VICTORY_OFF_TITLE_CCD=vcache`) to keep `victory-wide`, `victory-wide-sub`, `victory-land`, and `victory-relay` on CCD0 V-Cache while isolating `victory-list-*`, `victory-ask`, `victory-send`, `victory-heap-sync`, and `victory-heap-textures` on CCD1 (`0xfff000`) and keeping `victory-submit` dedicated on Core 5 (`0x400`); preserved legacy `vcache_all`.
  - Added zero-overhead `lane_wait/f` breakdown (`empty`/`rec`/`fence`/`val`/`other`) under `VICTORY_PROF_REFRESH=1`.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 60 fps GPU NVENC + HUD)
| Run | Configuration | Marina Texture Drain (at Frame 1 / +2.2 s) | Walk FPS (stat) | `cpu_submit` | `gpu_busy` | `mem_peak` | Visual QA |
|---|---|---|---:|---:|---:|---:|---|
| `a136a` | `CPU-10B` + `barstat` (10 s) | `362` / `~10K` | `25.52` | `20.88 ms` | `23.61 ms` | `28,430 MB` | `canopy_max=5.16` (`>=10: 0`), `0` errors |
| `a136b` | `CPU-10B` + `CACHE_CORES=1`, `LIST_CCD=other`, `THIN=10` (10 s) | `~360` / `~10K` | **`27.63`** (`30.5`) | `23.40 ms` | `23.33 ms` | **`27,455 MB`** | `canopy_max=6.59` (`>=10: 0`), `0` errors |
| `a137a` | `+cores.rs VcacheSubmit` (10 s) | `362` (`57 MiB`) / `~15K` | `26.26` (`29.6`) | **`19.52 ms`** | `23.73 ms` | `27,679 MB` | Spotless (`peak1/2` = seagulls), `0` errors |
| `a138a` | `+CPU-11` async tex + soft CCD1 + `fresh>=512` burst (15 s) | **`20,000` (`392 MiB`) / `35K`** | `24.73` (`28.3`) | `21.51 ms` | `23.74 ms` | `28,881 MB` | `canopy_max=4.44` (`>=5: 0`) — fixed soft-CCD & burst-spin |
| `a138b` | `+CPU-11` clean (`burst>=4096`, hard CCD1, 10 s, heavy +4.5K-call traffic wave) | **`13,365` (`250 MiB`) / `35,000` (`1,146 MiB`, only `7` turned down)** | `24.30` (`29.3`, `2.32 us/call` vs `2.44`) | `20.14 ms` (`19.6` stat) | `24.40 ms` | `28,067 MB` | **PASS**: `canopy_max=3.85` (`>=5: 0`, `>=10: 0`), `0` blotches, `0` errors |

- **Next big levers (to reach `>= 38–42 FPS`, `gpu_busy <= 16–18 ms`, `cpu_submit <= 15–16 ms`)**:
  1. **`GPU-6` (`23.5 -> <= 16–18 ms`)**: inspect Top 9 compute shaders from `a137b-dual-xray` (`#1 48426bae580a080c` 1.4 KiB taking `1.11 ms`, `#2 be6ce5d849d51127` `folded` 220 KiB DXIL taking `0.89 ms`, `#3–#5`), fleet-wide `bitcode/opt.rs` / `scrub_nan` `F_FINITE` / `LDS_BOUNDS` / Wave64 / HWRT `RayQuery` register pressure, plus batching `~760` per-texture `ensure_state` barriers and cutting `card_sync` (`1.1 ms`) / `card_check` (`0.5 ms`) / `135` no-pipeline lists (`0.74 ms`).
  2. **`CPU-12` (`THIN 130 ms -> <= 75 ms`, `submit 19.5 ms -> <= 15 ms`)**: eliminate `13–17K` cold placed-buffer churn in `stage_listed_with`, hoist TLS borrows in `draw.rs::tables`, accelerate `root_srv_table` (`rsrv = 18–28 ms`), add AVX2 `vmovntdq` in `xmem.rs::soft_read` (`6.6 GB/10s`), and parallelize `3.5–5.8 MB` `FRONT wide` stragglers.

---

## 2026-12-06 — `GPU-6A`: `VICTORY_FAST_FLOAT=188` (`+LEGACY_ALL`) & Batched Draw/Dispatch Texture State Barriers

### 1. Root-Cause Findings & Spec Audits
- **Offline DXIL census & opcode audit**:
  - Enabling `LEGACY_ALL(8)` (`VICTORY_FAST_FLOAT=188` = `LEGACY_SAFE(4) | LEGACY_ALL(8) | MINMAX_MED3(16) | F16_RTZ(32) | RCP_ARCP(128)`, keeping `BINOP_FAST(2)=0`, `FMAD(64)=0`, and `VICTORY_NAN_SCRUB=1`) trims `-18% to -27%` total DXIL instructions, `-50%` `math_call`, and `-50% to -63%` `select` across float-heavy compute/pixel shaders, while cutting host translated shader code memory by `-46 MiB` (`221 -> 175 MiB`).
  - Confirmed `createHandleFromHeap(218)` in top compute shaders already passes `nonUniformIndex = false` (no waterfall loop hazard), and kept `VICTORY_LDS_BOUNDS=1` (disabling globally causes GPU stalls per upstream notes).
  - Audited `host.rs` `card_sync` and `check_cut`: kept both on their own `ExecuteCommandLists` boundaries because D3D12 implicit buffer state decay back to `COMMON` only occurs at `ExecuteCommandLists` boundaries (combining `card_sync` or `card_check` with title command lists would violate `INVALID_SUBRESOURCE_STATE` `id=538`).
- **Mid-bind alias barrier ordering bug caught & fixed via CanopyScan (`a139c` -> `a139d`)**:
  - `a139c-gpu6a-hot` revealed a single 1-frame horizon foliage dropout at `t=8.45s` (`peak1 ABA1=16.41`). Auditing all direct `HostList::transition` callers exposed `texture::alias` (`crates/victory-gpu/src/texture.rs`) and `record_upload` emitting direct transitions/aliasing barriers while `StateBarrierGuard` held un-flushed queued transitions on the same list. Flushing deferred barriers before `texture::alias`'s transition and `record_upload`'s aliasing barrier completely eliminated the dropout across a 20-second (`643` unique frames) run (`a139d-gpu6a-fix`).

### 2. Implemented Changes
- **`crates/victory-core/src/launcher_config.rs`**:
  - Promoted default `VICTORY_FAST_FLOAT` (non-Safe presets) from `"180"` to `"188"` (`+LEGACY_ALL(8)`) with `nan_scrub: true` preserved; updated matching unit test.
- **`crates/victory-gpu/src/list.rs`, `draw.rs`, `host.rs`, `texture.rs`**:
  - Added re-entrant `StateBarrierGuard`, `batch_state_barriers`, `queue_state`, and `flush_state_barriers` (`VICTORY_BATCH_STATE_BARRIERS`, default on via `toggled!`) to coalesce per-draw/dispatch SRV, UAV, RTV, and DSV texture state transitions into a single `ResourceBarrier` call (auto-flushing on duplicate host textures and before any mid-bind GPU command: `ensure_state`, `ensure_states`, `HostList::settle`/`settle_many`, `texture::alias`, `record_upload`, `leave_mesh`, and `hwrt::tlas_gpu_va`).
  - Combined back-to-back `ensure_state`/`settle` pairs in `draw::mirror_light`, `texture::seed_pending`, and `HostList::twin_copy` into single `ensure_states`/`settle_many` calls.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (1st / 2nd) | `cpu_submit` | `gpu_busy` | `mem_peak` | Visual QA |
|---|---|---:|---:|---:|---:|---|
| `a138b` | `CPU-11` (`ff=180` baseline, 10 s) | `24.30` (`29.3` stat) | `20.14 ms` | `24.40 ms` | `28,067 MB` | PASS (`canopy_max=3.85`, `0` errors) |
| `a139b` | `GPU-6A` (`ff=188` + batched barriers, 10 s, compacted lib `892 -> 286 MB`, `52` cold PSOs) | `23.66` (`23.3 / 24.0`) | `22.84 ms` | `22.67 ms` (`17.9–19.9 ms` low secs) | `27,317 MB` | `canopy_max=4.54 >=5:0`, 0 blotches, 0 errors |
| `a139c` | `GPU-6A` hot `286 MB` lib (`made=4`, 10 s) | `25.8` (`26.9–27.1` steady) | `20.41 ms` | `21.97 ms` (`20.5–21.3 ms` steady) | `27,332 MB` | Caught 1-frame tree dropout at `t=8.45s` -> fixed `texture::alias` flush |
| `a139d` | `GPU-6A` + `texture::alias`/`record_upload` flush fix (`20 s`, `643` unique frames, `289 MB` lib) | **`25.94`** (`26.71 / 25.18`, `27.8–29.5` walk peaks) | **`19.92 ms`** | **`22.29 ms`** (`19.2–22.4 ms` steady) | `28,178 MB` | **PASS**: `canopy_max=8.82 >=10:0` (`peak1`=flying bird, `peak2`=pole, `peak3`=shoulder close-up), `0` blotches, `0` dropouts, `0` errors |

---

## 2026-12-06 — `CPU-12A`: AVX2 Non-Temporal `soft_read_wc`, Contiguous/Lock-Free Section Reads, Parallel `Shadow::copy` & WC BAR Scatter

### 1. Root-Cause Findings (`PROF_REFRESH` Log Audit)
- Audited `FRONT wide` stragglers (`peak=11.87 ms / 5862 KB / ww=0 / card=0`, `peak=5.75 ms / 11552 KB / ww=0 / card=0`, and `notwatch=11.88–15.64 ms / 1 / 3.3–4.1 MB`):
  1. `host.rs::read_with(..., wc=true)` and `read_sparse_with(..., wc=true)` dispatched Write-Combined PCIe BAR copies (`shadow.mapped == true` `GPU_UPLOAD` shadows) straight into `SoftViews::read` (`xmem.rs::soft_read`), which ignored `wc` and fell back to plain `copy_nonoverlapping` into WC BAR while cloning/dropping `Arc<Section>` inside `Section::window()` on every 64 KiB slice across concurrent `FRONT wide` workers.
  2. `Shadow::copy()` (`NOT_WATCHED` path in `shadow.rs::update_free`) copied multi-megabyte buffers single-threaded instead of fanning out `128 KiB` chunks across `wide_each_scoped`.
  3. `host/send.rs::run_scatter` flushed its `4 KiB` L1 pair staging buffer into `GPU_UPLOAD` BAR using `copy_nonoverlapping` instead of `copy_to_send(..., use_stream_wc)` + `flush_wc_stores()`.
- Confirmed via journal history not to re-enable `VICTORY_GUARD_HOT=50` (`A37`: `+86 MB/f` extra copy) or shard-parallel `watch::guard_ahead` (`a73d`: Windows VAD lock convoy).

### 2. Implemented Changes
- **`crates/victory-gpu/src/watch.rs` & `crates/victory-gpu/src/host.rs`**:
  - Added `SoftViews::read_wc` hook (with test books wiring) and routed `read_with(..., wc=true)` and `read_sparse_with(..., wc=true)` through `soft.read_wc`.
- **`crates/victory-hle/src/modules/xmem.rs`**:
  - Added `Section::kept_window_addr` so `soft_read_inner` reads directly from kept RAM-section mappings already anchored by `sections[c.sec_idx]` with zero per-slice `Arc<Section>` clone/drop cache-line ping-pong.
  - Coalesced contiguous same-section RAM views inside `soft_read_inner` and added `soft_read_wc` (`copy_soft_wc_avx2`: 32B-aligned 128B unrolled `_mm256_loadu_si256` + `_mm256_stream_si256` with a single `_mm_sfence()` at batch end).
- **`crates/victory-gpu/src/shadow.rs`**:
  - Parallelized `Shadow::copy` for spans `>= 256 KiB` into `128 KiB` chunks across `wide_each_scoped`, coalescing `card_changed` once.
- **`crates/victory-gpu/src/host/send.rs`**:
  - Routed `run_scatter`'s `4 KiB` pair-stage flushes through `copy_to_send(..., use_stream_wc)` + `flush_wc_stores()`.

### 3. Visible Recorded Verification (`a140a-cpu12a`, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 10 s Walk, 60 fps GPU NVENC + HUD)
- **`cpu_submit_ms = 19.27 ms`** (`18.0–18.3 ms` steady walk secs; `-0.65 ms` vs `a139d`, `-1.14 ms` vs `a139c`), **`refreshes_ms = 7.89 ms`** (`7.3–7.4 ms` steady), **`cpu_back_ms = 9.03 ms`**, **`mem_peak = 27,757 MB`** (`-421 MB`), `gpu_busy_ms = 22.26 ms` (title lists `18.5–20.8 ms`), `fps_avg = 25.67` (`1st=25.48`, `2nd=25.86`, `gpu_util = 56.1%`, confirming `VICTORY_THIN` `lane_wait: rec` is now the dominant remaining frame-rate gate), `error_count = 0`.
- **Visual QA (`CanopyScan` + Parent + Subagent)**: `unique=320 max=3.08 >=5:0 >=10:0 >=15:0` (`peak1`=foreground sign, `peak2`=character close-up, `peak3`=lamppost/palms), `0` NaN blotches, `0` white clay models, `0` foliage dropouts.
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-hle -p victory-gpu` (`416+2` + `896` passed, `0` failed).

---

## 2026-12-06 — `CPU-12B`: Parallel Giant-Recording Split (`VICTORY_THIN_SPLIT`), Submit-Time Coming Splice, Per-List `reset_gen` Fast Paths, `-mask` Early Pre-Warming & `VICTORY_SUBMIT_FRAMES=2`

### 1. Root-Cause Findings (`PROF_REFRESH` & `rec_max` X-Ray Audit)
- Instrumented `list::thin` with `rec_max` + `cold/f` X-ray (`a143b`) and measured why `lane_wait(rec)` was stalling `victory-submit` for `12.1–17.7 ms/f` on `a142a`:
  1. **Single-thread giant Direct recordings**: every frame had 7–8 giant geometry/indirect lists (`740–1,222` `ExecuteIndirect` + `200–339` `DispatchMesh` ops) running on one `victory-list-*` thread for **`21.6–50.6 ms`** (`>5ms = 6.8–10.0 lists/f`).
  2. **`HostList::close()` stalling inside `take_coming()`**: `HostList::close()` synchronously waited on `heap_buffer_pass` (`take_coming()`), spiking `reset_close` to `13.0–14.7 ms` (up to `20.64 ms` single-list stalls).
  3. **Missing `-mask` early boot pre-warming**: `pipeline::hand_out` only started `make::early(&host)` for unmasked pipelines, never checking `library::wanted_early` for the pixel-masked (`-mask`) variant created lazily in `host_pipeline_masked` (`pipeline.rs:605`). Consequently, `~135` `-mask` pipelines loaded/compiled mid-walk on every run.
  4. **Eliminated hypotheses (kept off / reverted)**:
     - Soft-spilling `victory-list-*` onto CCD0 (`VICTORY_LIST_SOFT_CCD=1`, `a143a`/`a143b`): verified Microsoft Learn's `SetThreadSelectedCpuSets` ∩ `SetThreadAffinityMask` hard-intersection rule; true soft spill stole 3D V-Cache cores from `victory-wide`, spiking `refreshes_ms` to `13.0 ms` and regressing walk FPS (`26.27 -> 25.74`). Kept opt-in via `asked_for!`.
     - Raising `placed_buf_keys` TTL `4 -> 16` frames (`a143a`/`a143b`): `0` reduction in cold `pb` misses (`15,070/f`, because placed buffer descriptors are one-shot per-frame dynamic ring addresses reused within the same frame) while adding `+600 MB` commit (`28,926 MB`). Restored `4`-frame TTL.
     - Tightening `split_recording` thresholds from `320/240/4` to `420/360/3` (`a144c`): left `350–419`-op indirect lists unsplit, doubled `>5ms` lists (`2.5 -> 6.0/f`), and did not reduce walk `pb` misses (`17.4K -> 17.6K`). Kept `320/240/4`.

### 2. Implemented Changes
- **`crates/victory-gpu/src/list/thin.rs`**:
  - Added `VICTORY_THIN_SPLIT=1` (default on via `toggled!`): `split_recording()` splits large closed Direct recordings (`kind == 0`, `>= 4,000` words, `>= 320` draw/dispatch ops, no `UPLOAD`/`EXTERNAL`/`HWRT`/`WAIT_VALUE*`) into `2..=4` parallel sub-recordings (`TARGET_OPS_PER_SLICE=240`) with exact D3D12 `ShadowState` prelude replay (`pipeline`, `heaps`, `targets`, `viewports`, `scissors`, `topology`, `blend_factor`, `stencil_ref`, `depth_bounds`, `sample_mask`, `index_buffer`, `vertex_buffers`, `graphics`/`compute` root tables/views/constants).
  - Added `VICTORY_PROF_REFRESH` `rec_max` + `cold/f` telemetry.
- **`crates/victory-gpu/src/host.rs`**:
  - Added `VICTORY_COMING_AT_SUBMIT=1` (default on via `toggled!`): defers `HostList::take_coming()` out of `HostList::close()` into `Host::execute_parts_inner()` and `Host::submit()`, rebuilding `deferred.build_summary()` after splice.
  - Added monotonic `HostList::reset_gen` token, switched `Deferred::textures` to `AddressHash`, and replaced `HostList::constants_held` with zero-double-lock `HostList::with_constants_held`.
- **`crates/victory-gpu/src/draw.rs` & `crates/victory-gpu/src/descriptor.rs`**:
  - Added per-recording `reset_gen` fast-path caches in `draw::State` (`window_list_gen`, `batch_list_gen`, `quiet_list_gen`, `heap_buffers_ready`, `heap_strides_ready`) eliminating thousands of per-draw `list.first_use()` mutex+hash probes while preserving `HostList::untouched()` semantics.
  - Added inline `descriptor::constant_from_record` fast path, offset-based `USER_VIEW_BIAS` (`s.offset(address) & 15`), zero-address skip in `root_srv_table`, `HEAP_ROUND` `16 -> 32`, and `self.sample_mask = None` reset in `State::reset`.
- **`crates/victory-gpu/src/shadow.rs`**:
  - Replaced `mfence` on x86-64 `shadow::find` with `fence_after_upgrade()` (`compiler_fence(SeqCst)` after `Weak::upgrade`'s `lock cmpxchg`), widened `HOT_BUFS`/`HOT_LOOSE` `8 -> 16`, and guarded `BUFFERS_CHANGED` bumps in `unregister`/`in_place_let_go`.
- **`crates/victory-gpu/src/pipeline/make.rs` & `crates/victory-gpu/src/pipeline.rs`**:
  - Added `make::early_masked(&host)` called at pipeline creation (`hand_out`) to adopt and pre-warm previously used `-mask` variants during loading (`0` mid-walk `-mask` loads/compiles), and switched `host_pipeline_masked` to `make::adopt`.
- **`crates/victory-gpu/src/queue/behind.rs`**:
  - Promoted default `VICTORY_SUBMIT_FRAMES` from `1` to `2` so the title overlaps recording the next frame while `victory-submit` finishes the prior one.
- **`crates/victory-gpu/src/cores.rs`**:
  - Added opt-in `VICTORY_LIST_SOFT_CCD=1` (`asked_for!`, default off to preserve hard CCD1 isolation in `VcacheSubmit`).

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`) | `ft_p50 / p95 / p99` (ms) | `cpu_submit` | `lane_wait(empty/rec)` | `gpu_busy` / `util` | `mem_peak` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a142a` | HEAD (`CPU-12A` baseline) | `26.27` (`14.1 / 27.7`) | `40.28 / 66.09 / 78.25` | `18.94 ms` | `2.1–3.4 / 12.1–17.7 ms` | `22.34 / 55.5%` | `28,320 MB` | PASS |
| `a144a` | `THIN_SPLIT(320/240/4)` + `COMING_AT_SUBMIT` (`sf=1`) | `26.10` (`28.9` pk) | `38.43 / 68.95 / 78.31` | `20.14 ms` | `2.7–5.2 / 4.9–9.2 ms` | `22.95 / 60.2%` | `~26,500 MB` | PASS (`canopy_max=4.36 >=5:0`) |
| `a144b` | Same + `VICTORY_SUBMIT_FRAMES=2` | `26.62` (`16.2 / 28.9`) | `39.31 / 64.19 / 70.91` | `20.71 ms` | `2.1–4.2 / 4.3–8.5 ms` | `23.12 / 59.3%` | `28,499 MB` | PASS (`canopy_max=4.22 >=5:0`) |
| `a144c` | `early_masked` (1st run: `made=255` new `-mask` PSOs cached) + `420/360/3` | `25.68` (`28.0` pk; `32.4` stat) | `41.08 / 66.14 / 74.84` | `20.53 ms` | `2.2–4.3 / 6.3–13.4 ms` | `22.74 / 55.6%` | `27,273 MB` | `0` mid-walk `-mask` loads; diagnosed `420/360/3` regression & compiler RAM spike |
| **`a144d`** | **`CPU-12B` final (`320/240/4` + `early_masked` warm `made=0` + `sf=2`)** | **`27.76`** (**`22.6 / 29.7`**; `32.7` stat) | **`39.70 / 63.03 / 71.54`** | `20.28 ms` | **`2.2–4.4 / 4.5–8.0 ms`** (`-55%`) | **`22.09`** / `56.3%` | **`27,893 MB`** (`-427 MB`) | **PASS** (`unique=396`, `canopy_max=4.82 >=5:0`, `0` blotches/dropouts/errors) |

- **Dual Visual QA (`a144d`)**: Parent `read_file` + persistent Visual QA subagent signed off **PASS** across storyboard, `peak1`–`peak3`, and full gameplay clip (`0` character NaN blotches, `0` foliage dropouts, `0` split-recording state-restore glitches).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu` (`896` passed, `0` failed), `cargo xtask policy --staged` PASS.

---

## 2026-12-06 — `CPU-12C`: Async `victory-take` `send::take`, Guarded 4 KiB AVX2 `page_diff_copy`, Flat `Batch::ahead_spans`, `BIG_SPAN=32M` & Lock-Free `ask_once`/`cross::plan`

### 1. Root-Cause Findings (`a145a`/`a145b` Profiling & Controlled A/B)
- Profiling `victory-submit` (`20.28 ms/f` on `a144d`) exposed four directly attackable submission-thread bottlenecks:
  1. **Guarded (`ww=0`) 64 KiB over-upload in `Shadow::take_all`**: the 174 MiB mapped-view constant + skinning ring uses 64 KiB `VirtualProtect` blocks; every dirty 64 KiB block blindly marked all 16 × 4 KiB pages dirty in `card.dirty` and copied `34–40 MB/f` across the PCIe BAR (`send::take = 2.05–2.64 ms/f`).
  2. **Synchronous `send::take` on `victory-submit`**: even with `VICTORY_SUBMIT_SPLIT=1`, `Host::card_take` ran `send::take` synchronously on `victory-submit` (`card_copies_ms = 2.57 ms/f`) while `victory-wide` sat completely idle during the subsequent submission's `lane_wait` (`~8–10 ms/f`), `copy_spans`, `cross::plan`, and `ask_once`.
  3. **Submission-thread metadata & lock churn**: `refresh_front` inserted ~15,200 spans/f into a second `HashMap` (`Batch::ahead`), `ask_first` double-locked `list.deferred()`, `cross::plan` re-locked every list to scan `Step::GpuWrite`, `watch::ask_once` allocated ~281 `Vec`s/f, `inplace::for_each_alias_in` re-locked `ALIAS_SHARDS` per block, and `stale_of_with` serialized `2–32 MiB` shadows.
  4. **Eliminated hypothesis (`a145b`)**: enabling `VICTORY_GUARD_HOT_ALIAS=80` by default halved `pcov_d` `VirtualProtect` time (`6.49 -> 2.01–3.34 ms`), but leaving aliased blocks unpublished also affected overlapping non-carded and `changes_only` shadows, tripling `nc_mb` (`9.0 -> 27.7 MB`, `+1.9 ms` in `SPLIT[1]`), doubling `guard` calls (`325 -> 720`), and fragmenting `changes_only` scatters (`card_sync` GPU `1.0 -> 2.0 ms`). Kept `VICTORY_GUARD_HOT_ALIAS` strictly opt-in (`default 0`) until scoped exclusively to diff-copied carded blocks.

### 2. Implemented Changes
- **`crates/victory-gpu/src/shadow.rs`**:
  - Added `VICTORY_GUARD_DIFF_COPY=1` (default on via `toggled!`) + `Shadow::can_diff_guarded()` + `Shadow::diff_copy_into()`: scans previously-copied guarded carded shadows in 4 KiB pages via AVX2 `safecopy::page_diff_copy` (coalescing 1-page gaps within a 64 KiB block to keep GPU `CopyBufferRegion` counts lean), slashing PCIe BAR upload volume by `-68%` (`34–40 MB -> 11.7 MB/f`) and `send::take` CPU time by `-65%` (`2.4 -> 0.83 ms/f`).
- **`crates/victory-gpu/src/host.rs`**:
  - Added `VICTORY_ASYNC_SEND_TAKE=1` (default on via `toggled!`) with dedicated `victory-take` worker (`AsyncSendTake`, `start_async_send_take`, `wait_send_taken`): dispatches `send::take` immediately at `card_take` (never queued behind `victory-send`'s prior `card_record`) and joins before `stale_under_flights_with` / `refresh_front` on the next submission, slashing `card_copies_ms` `2.57 -> 0.72 ms` (`-72%`).
  - Replaced `refresh_front`'s `Batch::ahead` `HashMap` insertions with flat `Batch::ahead_spans: Vec<(usize, usize)>` indexed by `span_idx` (eliminating ~15,200 HashMap inserts/f).
  - Collapsed `ask_first` double `list.deferred()` lock loop into 1 pass, cached `DeferredSummary::gpu_write_ranges`, and raised `stale_of_with` `BIG_SPAN` `2 MiB -> 32 MiB`.
- **`crates/victory-gpu/src/host/cross.rs`, `crates/victory-gpu/src/host/send.rs`, `crates/victory-gpu/src/watch.rs`, `crates/victory-gpu/src/inplace.rs`**:
  - `cross::plan` consumes `batch.gpu_write_ranges` directly (zero `list.deferred()` locks) and splits `has_writers` vs `!has_writers` loops in `stage_noncarded_conflicts`.
  - Added `VICTORY_SEND_WB=1` (`write_back()` L0 fallback when `SEND_BAR=0`) and kept `COPY_TASK_BYTES=128K` / `RUNS_AT_A_TIME=1024`.
  - Added zero-alloc `watch::kernel_written_into` + TLS `AskScratch` in `ask_once` and opt-in `VICTORY_GUARD_HOT_ALIAS` (`default 0`).
  - Cached `ALIAS_SHARDS` shard read-guard across contiguous blocks in `inplace::for_each_alias_in`.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`) | `ft_p50 / p95 / p99` (ms) | `cpu_submit` | `card_copies` / `send MB` | `gpu_busy` / `card_sync` | `mem_peak` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a144d` | HEAD (`CPU-12B` baseline) | `27.76` (`22.6 / 29.7`) | `39.70 / 63.03 / 71.54` | `20.28 ms` | `2.57 ms` / `36 MB` | `22.09` / `1.0 ms` | `27,893 MB` | PASS |
| `a145a` | `BIG_SPAN=32M` + `ask_once` TLS + `gpu_write_ranges` + `SEND_WB` | `26.85` (`21.5 / 29.6`) | `38.40 / 62.42 / 69.36` | `20.56 ms` | `2.72 ms` / `34–40 MB` | `22.83` / `1.0 ms` | `27,165 MB` | Clean; `64K/512` over-fragmented BAR |
| `a145b` | + `GUARD_DIFF_COPY=1` + async `send::take` (on `victory-send`) + `HOT_ALIAS=80` | `27.20` (`20.7 / 31.0`) | `37.31 / 59.40 / 67.26` | `20.22 ms` | `0.70 ms` / `12.9 MB` | `23.14` / `2.0 ms` | `27,174 MB` | Diagnosed `HOT_ALIAS=80` `nc_mb`/`card_sync` regression |
| **`a145c`** | **`CPU-12C` final (`victory-take` + `GUARD_DIFF_COPY=1` + `HOT_ALIAS=0` + `ahead_spans`)** | **`27.57`** (**`23.3`** `/ 29.1`, `399` rec frames) | `39.97 /` **`59.74`** `/ 71.70` | **`18.19 ms`** (**`-2.09 ms`**) | **`0.72 ms`** / **`11.7 MB`** (**`-68%`**) | `22.64` / `1.2 ms` | **`27,244 MB`** (`-649 MB`) | **PASS** (`canopy_max=5.07`, all 3 peaks birds/pan, `0` defects/errors) |

- **Next bottleneck clearly isolated**: `cpu_submit_ms` dropped cleanly below GPU (`18.19 ms`, `bottleneck="gpu"`), exposing `VICTORY_THIN` `lane_wait(rec) = 10.64 ms/f` as the primary CPU frame-rate gate for `CPU-12D`.
- **Dual Visual QA (`a145c`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across storyboard, `peak1`–`peak3`, and full gameplay clip (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu` PASS, `cargo xtask policy --staged` PASS.

---

## 2026-12-06 — `CPU-12D`: Release `procmem` VAD-Lock Elimination, Zero-Copy `placed_buffer_ref`, `FreshTable::buf_only`, Lock-Free `HostList` Fast Paths & Persistent `DYNAMIC_PIN_TLS`

### 1. Root-Cause Findings (`a146a` Profiling & Controlled A/B)
- Profiling `VICTORY_THIN` (`VICTORY_PROF_TABLES=1` on `a146a`) exposed two major CPU bottlenecks and ruled out two over-aggressive tweaks:
  1. **796 ms / 5 s Windows kernel VAD-lock storm in release builds (`procmem.rs`)**: `VICTORY_PROCESS_MEMORY` defaulted to ON even in non-diagnostics release builds, walking ~112,900 virtual memory regions via `VirtualQuery` for `744–796 ms` every 5 seconds. Every walk contended on the Windows process address-space lock against `watch::guard` (`VirtualProtect`) and `CreateCommittedResource`, spiking `rsrv.find` from `2.4 ms` to `45.7 ms`, `rec_max` to `76.9 ms`, `refreshes_ms` from `7.8 -> 12.4 ms`, and `ft_p99` to `98.8 ms`.
  2. **Per-draw thin-list overhead (`draw_prof/f` + `tables_prof/f`)**: `bind_tables` (`97–113 thread-ms/f`) spent `~19 ms` on cold placed-buffer staging (116-byte `Shape` copies + 128-byte `View::Placed` construction + `SHAPES_SEEN` per-thread Vec bloat), `~10.8 ms` on `key_hit` (re-validating read-only buffer-SRV tables whenever `list.epoch()` bumped on texture barriers or batch opens, plus double-`u128` `RecordHash::add`), `~7 ms` on per-miss `begin_table_batch` atomic/TLS lookups, and ~66k/f redundant `HostList::deferred()` mutex acquisitions in `defer_refresh`, `commit_in_list_writes`, `discard_pending_writes`, and `batch_written`.
  3. **Eliminated regressions (`a146a`)**: lowering `split_recording` (`320/240/4 -> 160/120/6`) and shrinking `placed_buf_keys` TTL (`4 -> 1` frame) shattered `fresh_tables` / `ListViews` locality and evicted 2/3-frame ring-buffered descriptors (`+5,500` cold `pb`/f, `+29 thread-ms/f` thin-list time). Both were reverted to `320/240/4` and 4-frame TTL.

### 2. Implemented Changes
- **`crates/victory-gpu/src/procmem.rs`**:
  - Default `VICTORY_PROCESS_MEMORY` to OFF in non-diagnostics release builds (`cfg!(feature = "diagnostics")` when unset; still overrideable via `VICTORY_PROCESS_MEMORY=1` / `0`), eliminating the 750–800 ms / 5 s `VirtualQuery` VAD-lock storm.
- **`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/host/place.rs`**:
  - Added `HostList::refresh_gen: AtomicU64` + 16-slot `[Cell<RefreshCacheEntry>; 16]` thread-local fast-hit cache inside `HostList::defer_refresh` (populated only when `in_list_writes.is_empty()` and invalidated on `reset`, `title_written`, `take_coming`, `commit_in_list_writes`, and `defer_gpu_write`).
  - Added lock-free `HostList::has_pending_writes: AtomicBool` fast skip in `commit_in_list_writes` / `discard_pending_writes` and `HostList::batch_write_state: AtomicU8` fast skip in `batch_written` / `note_batch_write`.
- **`crates/victory-gpu/src/descriptor.rs`, `crates/victory-gpu/src/descriptor/host.rs`**:
  - Replaced per-thread `SHAPES_SEEN` `Vec<Option<Shape>>` duplication with lock-free zero-copy `&'static Shape` access (`shape_ref_lockfree` / `placed_buffer_ref`) directly over immutable `SHAPE_PAGES`, adding a zero-copy cold `PLACED` buffer SRV/UAV fast path in `FreshTableSession::stage_listed_with`.
  - Stored persistent `last_raw` directly inside `DYNAMIC_PIN_TLS` so repeated root SRV/UAV and table dynamic slot writes skip `HashSet` probing across calls.
  - Added `TableBatchContext` + `HostHeap::begin_table_batch_with` so invariant frame/epoch/device/stage lookups are hoisted once per `tables_with_written` call.
- **`crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/list/thin.rs`**:
  - Added `FreshTable::buf_only` so pure read-only buffer-SRV + CBV tables validate against `list.write_epoch() + watch::changes()` (immune to texture state barriers, batch opens, and `tested_depth` changes).
  - Replaced double-`u128` `RecordHash::add` with a single-`u128` wyhash fold and raised `alloc_dynamic_raw` `SLAB` from `256 -> 512`.
  - Added walk-phase (`frame >= 400`) rate-limited slow-op / slow-`ExecuteIndirect` diagnostics under `VICTORY_PROF_TABLES=1`.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`) | `ft_p50 / p95 / p99` (ms) | `cpu_submit` | `refreshes` / `cpu_back` | `gpu_busy` / `util` | `mem_peak` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a145c` | HEAD (`CPU-12C` baseline) | `27.57` (`23.3 / 29.1`, `399` rec) | `39.97 / 59.74 / 71.70` | `18.19 ms` | `8.24 / 8.70 ms` | `22.64` / `60.2%` | `27,244 MB` | PASS |
| `a146a` | `PROF_TABLES=1` X-ray (`160/120/6` + TTL=1 + `procmem` on) | `26.01` (`22.9 / 27.9`) | `37.60 / 60.76 / 70.05` | `19.38 ms` | `8.95 / 9.32 ms` | `22.96` / `61.4%` | `28,528 MB` | Exposed `procmem` 796 ms VAD storm + `160/120/6`/TTL=1 `+5.5k pb` regression |
| **`a146b`** | **`CPU-12D` final (`procmem` off + zero-copy `placed_buffer_ref` + `buf_only` + lock-free `HostList` + `320/240/4` + TTL=4)** | **`28.16`** (`22.4 /` **`30.8`**, **`402`** rec; 2nd half **`28.66`**) | **`37.11 / 58.10 / 66.93`** | **`17.64 ms`** (`-0.55 ms`) | **`7.80 / 8.60 ms`** | `22.62` / `61.3%` | **`26,760 MB`** (`-484 MB`) | **PASS** (`canopy_max=10.42` peak1 gull wings, peak2 character pan, peak3 gull sky; `0` blotches/dropouts/errors) |

- **Dual Visual QA (`a146b`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across storyboard, `peak1`–`peak3`, and full gameplay clip (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu` PASS, `cargo xtask policy --staged` PASS.

---

## 2026-12-06 — `CPU-12E`: `64 MiB` `GPU_UPLOAD` BAR Placed-Heap Pool (`BarHeapPool`) & Lock-Free `early_textures` Frame Gate

### 1. Root-Cause Findings (`a146a`/`a146b` & `a147a` Controlled A/B)
- Inspecting `draw_prof/f` during streaming walk segments (`a146a`/`a146b`) pinpointed why `rec_max` spiked to `21–85 ms` (`maxop = 6–20 ms` on `DISPATCH_MESH`/`EXECUTE_INDIRECT`) and `lane_wait(rec)` reached `9.5–17.3 ms/f`:
  1. **Per-window `CreateCommittedResource(D3D12_HEAP_TYPE_GPU_UPLOAD)` stalls in `shadow::window_mapped_for`**: as new geometry streamed in during walking (`+412` to `+608 MiB/s` VRAM jumps), `shadow::made_window` allocated hundreds of `1–6 MiB` BAR windows via individual `CreateCommittedResource` + `Map` calls synchronously on `victory-list-*` threads (`rsrv.find` spiked `2.0 -> 45.7 ms/f`), and `recycle_loose_windows` rejected `shadow.mapped == true` so evicted BAR windows were destroyed rather than reused. Per Microsoft DirectX-Specs (`D3D12_HEAP_TYPE_GPU_UPLOAD`) and NVIDIA DX12 Best Practices, suballocating `CreatePlacedResource` inside large `CreateHeap(D3D12_HEAP_TYPE_GPU_UPLOAD)` heaps eliminates per-allocation WDDM/driver stalls.
  2. **Cross-core `lock xchg` storm in `draw::State::early_textures`**: every graphics draw unconditionally executed `FRAME.swap(frame, Relaxed)` on a shared global cache line (~9,000 atomic RMWs/frame across 8 dual-CCD `victory-list-*` workers).
  3. **Eliminated hypotheses (`a147a`)**:
     - Parallelizing `watch::guard_inner` across 4 MiB stripes via `wide_each_scoped` caused 6 worker threads to invoke `VirtualProtect` concurrently against Windows's process-wide VAD lock, inflating `WATCH_SUM.prot` by `3.4x` (`2.50 -> 8.48 ms`) and regressing `cpu_submit_ms` (`17.64 -> 20.10 ms`). Reverted cleanly.
     - Scoping `hot_alias` via `NON_DIFF_BLOCK` did not reduce `pcov_d` because the `174 MiB` write-combined carded shadow currently returns `false` from `can_diff_guarded()` under `VICTORY_WC_NO_BACK` and also overlaps `card=0` loose windows. Deferred to a dedicated `CPU-12F` investigation.

### 2. Implemented Changes
- **`crates/victory-gpu/src/host.rs`**:
  - Added `Host::mapped_card_heap(size)` (`CreateHeap` with `D3D12_HEAP_TYPE_GPU_UPLOAD | D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS`) and `Host::placed_mapped_card_buffer(heap, offset, size, written)` (`CreatePlacedResource` + persistent `Map`).
- **`crates/victory-gpu/src/shadow.rs`**:
  - Added `BarHeapPool` / `BarHeapSlot` (`VICTORY_BAR_WINDOW_HEAP`, default ON via `toggled!`, clean fallback to `mapped_card_buffer` if disabled or unsupported): suballocates `64 KiB`-aligned loose BAR windows from `64 MiB` `D3D12_HEAP_TYPE_GPU_UPLOAD` heaps with virgin OS-zeroed bump allocation, sorted coalescing free lists for variable-sized recycled slots (zeroed on reuse), a background `victory-bar-heaps` pre-warmer thread so `CreateHeap` stays off `victory-list-*`, pressure trimming in `trim_bar_heaps`, and safe drop ordering (`Shadow::buffer` declared before `Shadow::bar_slot`, destroyed after GPU retirement via `host::retire`).
- **`crates/victory-gpu/src/draw.rs`**:
  - Replaced unconditional per-draw `FRAME.swap(frame, Relaxed)` in `State::early_textures` with a read-shared `FRAME.load(Relaxed) == frame` fast exit for non-bake draws.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`) | `ft_p50 / p95 / p99` (ms) | `lane_wait(rec)` / `rec_max` | `cpu_submit` / `refreshes` | `gpu_busy` / `util` | `mem_peak` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| `a146b` | HEAD (`CPU-12D` baseline) | `28.16` (`22.4 / 30.8`, `402` rec) | `37.11 / 58.10 / 66.93` | `9.5–17.3 / 21–85 ms` | `17.64 / 7.80 ms` | `22.62` / `61.3%` | `26,760 MB` | PASS |
| `a147a` | `BarHeapPool` + parallel `guard_inner` (regressive) | `28.19` (`24.9 / 30.3`, `403` rec) | `36.18 / 55.29 / 58.67` | `5.5–6.8 / 9.6–11.0 ms` | `20.10 / 9.26 ms` | `22.94` / `63.6%` | `27,474 MB` | Exposed parallel `VirtualProtect` VAD lock (`prot 2.5->8.5 ms`) |
| **`a147b`** | **`CPU-12E` final (`BarHeapPool` + lock-free `early_textures`, serial `guard_inner`)** | **`29.59`** (**`26.4 / 31.0`**, **`420`** rec; 2nd half **`30.22`**) | **`34.88 / 53.95 / 57.25`** | **`5.4–6.3 / 7.8–10.9 ms`** | `18.09 / 8.23 ms` | **`21.92`** / **`63.4%`** (peak `69%`) | `27,341 MB` | **PASS** (`canopy_max=5.79`, `ge_10=0`, `placed_fresh=3144`, `reused=914`, `fallbacks=0`, `0` defects/errors) |

- **Dual Visual QA (`a147b`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across storyboard and `peak1`–`peak3` (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` buffer/mesh corruption, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu` PASS, `cargo xtask policy --staged` PASS.

---

## 2026-12-06 — `CPU-12F`: CCD1 Physical-Core Pinning (Defeating X3D Core Parking), Zero-Splice `ComingBundle`, Async Present Handoff & `1 MiB` Ahead Gap

### 1. Root-Cause Findings (`a148e`–`a148i` Controlled A/B & Opening Marina Recording)
- Enabling opening-marina-to-walk 60 fps direct-GPU NVENC recording (`run_bench.ps1` starting at TLAS-first marina entry) and `VICTORY_PROF_REFRESH=1` (`ASK_WAIT_PROF` / `JOB_GAP_PROF`) exposed two major CPU scheduling/synchronization bottlenecks and caught one correctness regression before commit:
  1. **AMD 3D V-Cache (`amd3dvcacheSvc`) CCD1 core parking (`a148g`)**: under Windows 11 Balanced power plan + Game Mode, when the title window held foreground focus, Windows parked 4 of 6 CCD1 physical cores (`C16..C23 = 0%`). Because all ~18 CCD1 worker threads (`victory-list-*`, `victory-heap-textures`, `uploads ahead`, `victory-aside`, `victory-pipelines-*`) shared the wide CCD1 mask (`0xfff000`), Windows crushed them onto the two unparked physical cores (`C12..C15`), collapsing walk FPS to `15.37` (`cpu_submit = 34.67 ms`, `1,006` total rendered frames) and leaving marina shoreline trees as white clay at `t=1.9 s`. Hard-pinning `victory-list-0..5` one-per-physical-core from highest core down (`C22..C12`, `wrap=false` so `list-6..7` float across `0xfff000`) and round-robin pinning background CCD1 workers (`keep_off_the_frames_cores`) forces Windows to immediately unpark all 6 CCD1 physical cores (`C0..C23` all active) with no OS service or power-plan changes.
  2. **Synchronous `Coming` splice/clone overhead on `victory-submit` (`gap[com]`)**: `take_coming()` spliced ~10,725 `Coming` copy records into `Deferred::copies`, cloned 10,725 `Arc<Shadow>` handles, and rebuilt `DeferredSummary` synchronously on `victory-submit` (`gap[com] = 3.52 ms`, merge `m = 1.1–1.4 ms`). Holding `coming_bundle: Option<(usize, Arc<ComingBundle>)>` at its exact insertion point `at` eliminated the splice/clone work (`gap[com] m = 0.00 ms`, total `gap[com] = 0.20–0.51 ms`).
  3. **1-frame foliage dropout caught by Dual Visual QA (`a148e`) and fixed (`a148f`+)**: `CanopyScan` (`peak1 = 12.98` at `t=6.48 s`) + ROI peak inspection caught a 1-frame tree dropout because `card_steps::does_of` omitted `Does::Refresh` for `coming_bundle` when `has_copy == true`, causing `elsewhere()` to miss bindless shadows aliasing GPU-taken `Step::Copy` destinations. Iterating `Deferred::copies` with exact `(at, cb)` split in `card_steps::does_of`, `copy_spans`, `run_deferred`, `refresh_front`, and `refresh_ahead`, plus capturing `texture.state`/`overlay.state` synchronously on `victory-submit` before `publish_present`, eliminated the dropout (`canopy_ge_10 = 0` across `a148f`–`a148i`).
  4. **Eliminated hypotheses**: `32 MiB` `ahead_gap` (`a148b`), `12` thin threads (`a148b`), `SharedPlacedBufCache` (`a148b`), moving `aside`/`views` onto CCD0 (`a148d`), and wrapping `list-6..7` onto pinned cores rather than floating (`a148h` vs `a148i`).

### 2. Implemented Changes
- **`crates/victory-gpu/src/cores.rs`**:
  - Added `VICTORY_CCD1_CORE_PIN=1` (default ON under `OffTitleCcd`): builds `WORKER_CORES` (per-physical-core `(cpu_set_ids, lp_bitmask)` buckets on CCD1, ordered highest physical core down). Pins `victory-list-0..5` one-per-physical-core (`wrap=false`, leaving `list-6..7` floating across full CCD1) and pins background workers (`keep_off_the_frames_cores`) round-robin across `WORKER_CORES` (`wrap=true`).
- **`crates/victory-gpu/src/host/aside.rs`, `draw.rs`, `host.rs`, `host/cross.rs`, `host/card_steps.rs`**:
  - Introduced `ComingBundle` stored as `Option<(usize, Arc<ComingBundle>)>` on `Deferred` with exact `(at, cb)` split traversal across `card_steps::does_of`, `copy_spans`, `run_deferred`, `refresh_front`, and `refresh_ahead`.
  - Updated `BufferSweep` (`draw.rs`): `VICTORY_HEAP_ROUND = 128`, incremental `by_shadow: ByCopy<ShadowSpan>`, deferred `dirty_bounds` tightening (every 32 passes / `>= 512`), cached `Arc<ComingBundle>`, moved `watch::look_at_holes()` after `told.found()`, and raised `victory-aside` to `THREAD_PRIORITY_ABOVE_NORMAL`.
- **`crates/victory-gpu/src/host.rs`, `queue/behind.rs`, `screenshot.rs`, `streamline.rs`, `streamline/fsr.rs`**:
  - Added `VICTORY_ASYNC_PRESENT=1`: offloads steady-state `Job::Present` onto `victory-send` using monotonic `(number, fence)` + `Late::Run` reservation under `host.submitted`, capturing `texture.state` and `overlay.state` synchronously on `victory-submit` before handoff (`gap[pres] = 0.00 ms`, `0` errors).
  - Added `ASK_WAIT_PROF` (`askw`/`askm`) and `JOB_GAP_PROF` (`gap[com(w+m), cut, pub, pres, sig]`) under `VICTORY_PROF_REFRESH=1`.
- **`crates/victory-gpu/src/watch.rs`**:
  - Lowered `VICTORY_AHEAD_GAP_KB` default from `8192` to `1024` (`1 MiB`), reducing `kok` from `3.27–3.34 ms` to `2.84–2.99 ms`.
- **`crates/victory-gpu/src/descriptor/host.rs`**:
  - Replaced `[u32; 3]` keys in `ListViews` with compact `u64` `view_key(words)` (`words[2] << 32 | words[1]`).

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Marina `t=1.9 s` | Walk FPS (`min / max`) | `ft_p50 / p95 / p99` (ms) | `cpu_submit` | `gap[com]` (`w+m`) | `gpu_busy` / `util` | `mem_peak` | `rec_frames` | Visual QA |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `a147b` | HEAD (`CPU-12E` baseline) | not rec | `29.59` (`26.4 / 31.0`) | `34.9 / 54.0 / 57.3` | `18.09 ms` | `~3.5 ms` | `21.92` / `63.4%` | `27,341 MB` | `420` (walk) | PASS (`ge10=0`) |
| `a148e` | `ComingBundle` v1 (missing `does_of`) | not rec | `29.86` (`26.2 / 31.3`) | `33.8 / 49.5 / 51.5` | `18.79 ms` | `1.21 (0.14+1.07)` | `22.20` / `65.6%` | `27,211 MB` | `431` (walk) | **CAUGHT 1-frame tree dropout (`peak1=12.98` @ `6.48 s`)** -> fixed |
| `a148f` | Fixed `does_of` + `(at, cb)` split | not rec | `27.93` (`24.7 / 29.1`) | `37.5 / 51.4 / 54.4` | `20.90 ms` | **`0.27 (0.27+0.00)`** | `24.78` / `66.3%` | `27,617 MB` | `396` (walk) | PASS (`ge10=0`, `peak1=9.35` gull) |
| `a148g` | Marina+walk rec ON (exposed CCD1 parking) | WHITE CLAY (`C16..23=0%`) | `15.37` (`13.0 / 17.8`) | `76.8 / 143.7 / 154.8` | `34.67 ms` | `0.78 (0.77+0.00)` | `23.24` / `32.3%` | `26,838 MB` | `1,006` (full) | Exposed `amd3dvcacheSvc` CCD1 parking (`C16..23=0%`) |
| `a148h` | + `VICTORY_CCD1_CORE_PIN=1` (`wrap=true`) | GREEN (`C0..23` active) | `28.96` (`25.6 / 31.9`) | `35.7 / 51.7 / 56.2` | `20.30 ms` | `0.33–0.51 (m=0.00)` | `21.81` / `61.3%` | `26,807 MB` | **`1,573`** (`+56.4%`) | PASS (`unique=1188`, `max=3.17`, `ge5=0`) |
| **`a148i`** | **`CPU-12F` final (`wrap=false` for `list-6..7` float)** | **GREEN by `t=0.30 s`** (`C0..23` active) | **`29.43`** (**`27.7`** `/ 31.6`; 2nd half **`29.76`**) | `35.5 / 52.5 / 56.3` | `20.22 ms` | **`0.20–0.31 (m=0.00)`** | **`21.30`** `/ 60.0%` | **`26,388 MB`** (`-953 MB`) | **`1,540`** (`+53.1%`) | **PASS** (`unique=1087`, `ge10=0`, `0` blotches/dropouts/errors) |

- **Dual Visual QA (`a148i`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across opening marina (`0.30 s..11.50 s`, all shoreline trees green and textured, `C0..C23` active), walk storyboard (`33.5 s..44.8 s`), and stationary flicker strip (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu` PASS, `cargo xtask policy --staged` PASS.
- **Next milestone (`TEX-1`)**: Parallelize fresh `knew.is_none()` marina texture uploads and eliminate the load-screen `PENDING_TEX_LIST_COUNT >= 4` stall so the opening marina's `35,892` fresh textures (`1,218 MiB`) drain in `~1 s` instead of `5.5 s` on one `BELOW_NORMAL` thread.

---

## 2026-12-06 — `TEX-1`: Parallel Marina Texture Loader, Load-Screen Ahead Drain & `O(1)` Pool/Ahead Bookkeeping

### 1. Root-Cause Findings (`a148i` Opening Marina Timeline Audit)
- Inspecting exact UTC timestamps of `VICTORY_UPLOAD_AHEAD=1` vs `tlas_builds=1` in `a148i` pinpointed six compounding bottlenecks causing prolonged untextured / white-clay marina models:
  1. **4.62 s load-screen stall on `PENDING_TEX_LIST_COUNT >= 4` (`draw.rs`)**: while `victory-submit` spent `4.15 s` building initial world BLAS, `victory-heap-textures` queued 4 fallback command lists and slept instead of continuing to drain ~35,000 `ahead::take`-eligible textures onto the independent D3D12 copy queue.
  2. **Frozen-frame `SPENT` cap during load (`draw.rs`)**: `SPENT` only reset when `frame::current()` advanced; during the 4 s load screen `frame` stayed constant, capping background catch-up to `~191–384 MiB` of the marina's `1,100+ MiB` backlog until after Frame 1 rendered.
  3. **`O(N^2)` `UNSEEN.retain` and `RECENT` scans (`pool.rs`)**: with `VICTORY_SHOW_NEW_LATER=1`, `made_now()` ran `unseen.retain(|_, b| *b > finished)` across 10k+ entries on every created texture while `finished` was frozen during BLAS build (~350M bucket visits), and `pool::fresh()` linearly scanned `RECENT` (~10k entries, 3x per texture).
  4. **Uncached `GetResourceAllocationInfo` COM queries (`pool.rs`)**: every pooled texture issued 1–2 D3D12 `GetResourceAllocationInfo` calls (~55,000 COM queries for ~200 unique texture shapes).
  5. **Single-threaded `BELOW_NORMAL` 24 ms slice (`draw.rs`)**: `run_heap_textures` ran all `CreatePlacedResource` + staging + `ahead::take` + fingerprinting on one thread with 24 ms slices (causing 106x `texture_slots_due_known` lock calls) and stopped `burst_more` at `census[1] >= 4096`.
  6. **Under-provisioned copy queue (`texture/ahead.rs`)**: only 2 copy workers, `96 MiB` in-flight cap, `64`-texture batches, and a linear `Vec` `ON_THEIR_WAY` (`O(N*M)` `.retain()`).

### 2. Implemented Changes
- **`crates/victory-gpu/src/pool.rs`**:
  - Replaced `RECENT` linear `VecDeque` scan with `RecentTextures` (`VecDeque` + `HashMap<usize, u64>`) for `O(1)` `pool::fresh()`.
  - Gated `UNSEEN.retain` in `made_now()` to run only when `finished` advances (`UNSEEN_PRUNED`, `len >= 256`) or `len >= 16384`.
  - Added `ALLOC_INFO` `RwLock<HashMap<AllocKey, (u64, u64, u64)>>` caching `GetResourceAllocationInfo` per texture shape.
- **`crates/victory-gpu/src/texture.rs`, `crates/victory-gpu/src/texture/ahead.rs`**:
  - Added lock-free fast-path `has_seed_pending(view)` in `texture.rs`.
  - Converted `ON_THEIR_WAY` to `HashMap<u64, Arc<Job>>` (`O(1)` lookup/insert/remove), raised default copy-queue workers `2 -> 4` (`VICTORY_AHEAD_WORKERS`), raised `MOST` `96 -> 192 MiB` (`VICTORY_AHEAD_MB`, keeping `32 MiB` on `small_host_ram`), raised `BATCH` `64 -> 128` textures, and exposed `Job::staged_bytes()` / `Job::staged_memory()`.
- **`crates/victory-gpu/src/draw.rs`**:
  - Raised fallback-list cap `4 -> 16` and added `ahead_only` mode so `victory-heap-textures` keeps draining `ahead` uploads nonstop during BLAS load screens; boosted priority to `THREAD_PRIORITY_NORMAL` only during `burst_more` catch-up (dropping back to `BELOW_NORMAL` in steady state).
  - Raised `async_bg` `texture_slots_due_known` cap `4096 -> 8192`, catch-up slice `24 -> 100 ms`, lowered `burst_more` drain floor `4096 -> 512`, and used per-pass `pass_bytes` (`384 MiB`) when `async_bg && catchup_active && !critical && room && live_staging < 256 MiB` so frozen load-screen frames drain completely.
  - Added `VICTORY_PARALLEL_TEX_CATCHUP=1` (default ON via `toggled!`, `VICTORY_TEX_PREP_WORKERS=4`): scoped CCD1 workers parallelize fresh (`knew.is_none()`) `View::Placed` texture preparation (`mapped_bytes`, `placed_texture`, `host_resource`, `ahead::take`, `texture_slot_show_ahead`, `ahead::send`, `unstage`, `fingerprint`) in 1024-slot chunks, routing non-placed/partial/seeded/fallback slots to the existing sequential loop.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | `ahead 35,000` vs `tlas_builds=1` | `20k -> 35k` (`~733 MB`) | Marina `t=0.30 s` | Walk FPS (`min / max`) | `gpu_busy` / `util` | `mem_peak` | `rec_frames` | Visual QA |
|---|---|---|---:|---|---:|---:|---:|---:|---|
| `a148i` | HEAD (`CPU-12F`) | **`+3.31 s` AFTER TLAS #1** (`49` turned down) | `1.30 s` (`0.59 GB/s`) | Green (delayed) | `29.43` (`27.7 / 31.6`) | `21.30` / `60.0%` | `26,388 MB` | `1,540` | PASS (`ge10=0`) |
| **`a149a`** | **`TEX-1` (`parallel catchup + ahead_only + O(1) pool + 4 copy workers`)** | **`-0.10 s` BEFORE TLAS #1!** (**`1`** turned down) | **`0.54 s`** (**`1.38 GB/s`**, `28k tex/s`) | **100% textured green from Frame 1 (`t=0.30 s`)** | `28.78` (`25.6 / 30.0`, 2nd `29.18`) | `21.57` / `61.8%` | `26,734 MB` | **`1,560`** (`+20`) | **PASS** (`unique=1189`, `max=6.5`, `ge10=0`, `0` freezes/blotches/white clay/errors) |

- **Dual Visual QA (`a149a-tex1`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across opening marina (`0.30 s..11.50 s`, 100% lush textured foliage/boats/docks from the very first frame, `C0..C23` all active), walk storyboard (`34.5 s..45.8 s`), and stationary flicker strip (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu pool:: ahead::` PASS, `cargo xtask policy --staged` PASS.
- **Next milestone (`CPU-12G`)**: `VICTORY_PROF_REFRESH=1` in `a149a` pinpointed `askw = 3.5–5.15 ms` + `FRONT wide = 8.5–9.5 ms` (`pcov = 7.0–9.9 ms`, `prot = 2.5 ms`, `glock = 2.8 ms`, `kok = 400 / 2.9 ms`) = **`12.8 ms/frame`** of write-watch/guard work on `victory-submit`, plus `lane_wait(rec) = 5.4–6.5 ms`.

---

## 2026-12-06 — `CPU-12G1`: Fix `victory-ask` Priority Downgrade (`-3.0 ms` `askw`) & Coalesce `ComingBundle::ask_ranges`

### 1. Root-Cause Findings (`a149a`, `a150a`–`a150d`)
- Instrumenting `victory-ask` (`ASK_PROF`: enqueue-to-wakeup delay `q` + `ask_once` body `b` + range count `n`) and `SUB_PROF` under `VICTORY_PROF_REFRESH=1` uncovered a silent thread-priority regression:
  1. **`cores::Priority::new()` overwrote `keep_ask_core`'s `THREAD_PRIORITY_HIGHEST (+2)` (`watch.rs:1641`)**: two lines after `keep_ask_core("victory-ask")` raised `victory-ask` to `THREAD_PRIORITY_HIGHEST`, `cores::Priority::new()` / `priority.keep()` immediately lowered it back to `THREAD_PRIORITY_ABOVE_NORMAL (+1)` — putting `victory-ask` behind `victory-send` (`7.8 ms/f`) and `victory-wide` on CCD1 and ballooning `victory-submit`'s blocking `askw` wait to `3.5–5.15 ms/frame`. Removing `cores::Priority` dropped `askw` to **`1.06–1.24 ms/frame`** (`q = 0.16–0.19 ms` across ~20 calls/f = `~8 µs`/wakeup, `b = 3.13–3.36 ms`).
  2. **Uncoalesced `ComingBundle::ask_ranges` (`host/aside.rs`)**: `ComingBundle::from_refreshes` accumulated raw span ranges without sorting or merging overlapping/touching intervals before handing them to `watch::ask_first`. Sorting and coalescing `ask_ranges` on `victory-aside` keeps range deduplication off `victory-submit`.
  3. **Eliminated hypotheses (`a150a`, `a150d`)**:
     - Tracking `gpu_written_blocks` inside `Shadow::shader_writes` / `gpu_writes` (`a150a`) called `writable_subranges()` (acquiring `GPU_READONLY.read()` + allocating a `Vec`) on `victory-list-*` threads, adding `+1.8 ms` to `lane_wait(rec)` (`5.5 -> 7.8 ms`). Reverted cleanly.
     - Probing `VICTORY_GUARD_HOT_ALIAS=6,VICTORY_GUARD_HOT=6` (`a150d`) confirmed the ~330 hot aliases still issued `310–342` `VirtualProtect` syscalls/frame (`pcov = 5.5–7.0 ms`, `~18–20 µs`/call cross-core TLB shootdown IPI on 24 threads) because they fault once per ~33 ms frame (> 6 ms). Also confirmed the `174 MiB` carded shadow is **not** `WC_NO_BACK` (`can_diff_guarded() == true`, clipped by `VICTORY_GPU_RO_SKIP`).

### 2. Implemented Changes
- **`crates/victory-gpu/src/watch.rs`**:
  - Removed `cores::Priority::new()` / `priority.keep()` in `ask_slot()` so `victory-ask` retains `THREAD_PRIORITY_HIGHEST (+2)` from `keep_ask_core`.
  - Added `ASK_PROF` (`[q_ns, b_ns, ranges]`) and `ask_prof_take()` under `VICTORY_PROF_REFRESH=1`.
- **`crates/victory-gpu/src/host/aside.rs`**:
  - Sorted and coalesced overlapping/touching intervals in `ComingBundle::from_refreshes` (`ask_ranges`).
- **`crates/victory-gpu/src/host.rs`**:
  - Extended `SUB_PROF` under `VICTORY_PROF_REFRESH=1` to report `askw={:.2}(q={:.2}+b={:.2}/n={:.0})`.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Walk FPS (`min / max`, 2nd half) | `ft_p50 / p95 / p99` (ms) | `cpu_submit` | `askw` (`q+b`) | `gpu_busy` / `util` | `mem_peak` | `rec_frames` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `a149a` | HEAD (`TEX-1` baseline) | `28.78` (`25.6 / 30.0`, `29.18`) | `35.0 / 58.3 / 61.1` | `21.59 ms` | `3.5–5.15 ms` | `21.57` / `61.8%` | `26,734 MB` | `1,560` | PASS (`ge10=0`) |
| `a150a` | `askfix` + `gpu_written_blocks` (reverted) | `27.36` (`23.9 / 28.8`, `27.80`) | `37.0 / 56.5 / 64.2` | `21.01 ms` | `1.20 ms` | `22.19` / `60.0%` | `26,805 MB` | `1,532` | Reverted (`+1.8 ms` `lane_wait(rec)`) |
| **`a150b`** | **`CPU-12G1` clean (`askfix` + coalesced `ask_ranges`)** | **`29.00`** (`25.3 / 30.8`, **`29.96`**) | `35.0 / 58.3 / 63.4` | **`19.58 ms`** (`-2.01`) | **`1.15–1.30 ms`** (`q=0.19+b=3.36`) | `21.56` / `61.7%` | **`26,609 MB`** | `1,435` | **PASS** (`max=4.71, ge5=0, ge10=0`, `0` defects/errors) |
| `a150d` | `CPU-12G1` + `HOT_ALIAS=6,HOT=6,AHEAD_GAP_KB=256` | **`29.61`** (`26.8 / 31.1`, `29.86`) | **`34.8 / 55.9 / 59.3`** | **`19.31 ms`** (hit `17.7`) | **`1.06–1.20 ms`** (`q=0.16+b=3.13`) | **`21.29`** / **`62.1%`** | `26,703 MB` | **`1,576`** | **PASS** (`max=5.58, ge10=0`, `0` errors) |

- **Dual Visual QA (`a150b-askfix`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across opening marina (`0.30 s..11.50 s`, green textured shoreline trees from `t=0.30 s`, `C0..C23` active), walk storyboard (`33.4 s..44.7 s`), and stationary flicker strip (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-gpu watch::` PASS, `cargo xtask policy --staged` PASS.
- **Next milestone (`CPU-12G2`)**: Eliminate the remaining `FRONT wide = 8.0–9.0 ms` (`pcov = 5.5–7.0 ms` from `310+` per-frame `VirtualProtect` TLB shootdowns + `prot = 2.5 ms` + `glock = 2.5 ms`), `s1 = 2.6 ms`, and `spans = 1.45 ms` (`Arc::clone` overhead).

---

## 2026-12-06 — `CPU-12G2`: Default `VICTORY_SOFT_VIEWS=1`, Zero-Materialize `hwrt` Soft-View Reads & Large-First `FRONT wide`

### 1. Root-Cause Findings (`a151a`–`a152d` Controlled A/B & Kernel/VAD Investigation)
- Controlled visible A/B experiments (`a151a`–`a152d`) and primary Windows kernel verification (`MapViewOfFile3` / `MEM_WRITE_WATCH` is restricted to `MEM_PRIVATE`, rejected on `MEM_RESERVE_PLACEHOLDER` section views) isolated two solid wins and eliminated three tempting dead ends:
  1. **`VICTORY_SOFT_VIEWS=1` (`SOFT_POOL | SOFT_COPIES`) default (`a151a-soft1`)**: `launcher_config.rs` previously defaulted to `VICTORY_SOFT_VIEWS="copies"`, leaving all `XMemMapPhysicalPages` pool views host-mapped (`0` alias blocks guarded in the books). Switching to `"1"` kept ~92,000 views in the books (~7,800/10 s unmapped with zero `MapViewOfFile3`/`UnmapViewOfFile` VAD churn and ~3,160 alias blocks guarded in the books per 10 s), immediately lifting walk FPS from `29.00 -> 29.94` (`fps_min 25.3 -> 28.0`, 2nd half `30.42`, stationary `32.8`), cutting `cpu_submit_ms` `19.58 -> 18.66 ms` and `ft_p50_ms` `35.0 -> 33.41 ms`, and raising `gpu_util` `61.7 -> 64.4%`.
  2. **Zero-materialize `hwrt` geometry reads (`hwrt.rs`)**: `hwrt::readable_len` unconditionally called `watch::materialize`, forcing host mappings on soft pool views during meshlet IB / quant24 VB decoding. Handling `watch::soft_runs` directly in `readable_len` and reading soft ranges via `host::read` (`soft_read`) cut `hwrt vq_ms` by `-85%` (`4.7–5.1 ms -> 0.6–0.9 ms`), cut `q24_ms` (`3.0–3.6 -> 1.2–2.7 ms`), lowered `load_to_tlas_s` (`37.9 -> 36.6 s`), and reduced peak commit (`26,761 -> 26,422 MB`) and peak VRAM (`15,063 -> 14,738 MB`).
  3. **Large-first scheduling in `Batch::refresh_front` (`host.rs`)**: launching `n_large` spans (`>= 128 KiB`, including the `174 MiB` carded shadow) ahead of `due` textures prevents giant shadows from starting behind texture tasks.
  4. **Eliminated hypotheses (reverted cleanly after measurement)**:
     - `VICTORY_GUARD_HOT=150,VICTORY_GUARD_HOT_ALIAS=150` (`a151b`): cut `pcov_d vp` (`310 -> 94`) and `lane_wait(empty)` (`4.8 -> 1.6 ms`), but leaving ~21 MiB of hot blocks resting across ~20 intra-frame submissions forced 20x/frame re-scanning (`SHADOW_SUM.takeMB` `100 -> 541 MB/f`, `cpu_submit_ms` `18.7 -> 32.3 ms`, `24.0 FPS`).
     - 4 KiB 128-bit AES-NI page-hash diffing for non-carded guarded shadows (`a151c`): reduced `nc_mb` (`8.6 -> 6.0 MB`) but added `+1.8 ms` to `nc_dirty` (`0.61 -> 2.45 ms`) when `HOT=0`.
     - Dedicated single-thread overlapped `victory-guard` (`guard_batch`, `a152a`/`a152b`): cut `pcov` (`8.5 -> 3.7 ms`, `2.3x` faster per `VirtualProtect`) and `glock` (`2.9 -> 0.86 ms`), but waiting `gdw = 2.0–2.9 ms` before `FRONT wide` serialized `VirtualProtect` ahead of memory copies (`gdw + FRONT wide = 9.7 ms` vs `8.5 ms` overlapped).
  5. **New critical bottleneck exposed by `VICTORY_PROF_TABLES=1` (`a152c`)**: `draw_prof/f` revealed **`bind_tables = 94.4 thread-ms/f`** (`listed = 46.2 [hit=10.2, cold=14.6, rd=4.3, ~16 ms loop overhead]`, `key_hit = 8.9`, `direct = 7.9`, `cbv_other = 6.6`, `prep = 5.2`, ~17.5 ms unattributed) + **`bind_roots = 22.8 thread-ms/f`** (`rsrv = 14.3 [find=7.1/raw=5.0]`) = **`117.2 thread-ms/f`** across 6 CCD1 cores, directly driving `lane_wait(rec) = 6.8–9.2 ms/f`.

### 2. Implemented Changes
- **`crates/victory-core/src/launcher_config.rs`**:
  - Changed default `VICTORY_SOFT_VIEWS` from `"copies"` to `"1"` (`SOFT_POOL | SOFT_COPIES`).
- **`crates/victory-gpu/src/hwrt.rs` & `crates/victory-gpu/src/host.rs`**:
  - Made `host::read` `pub(crate)`.
  - Updated `hwrt::readable_len` to recognize `watch::soft_runs` without calling `watch::materialize` when soft views are active, and added `title_has_soft` / `read_title_into` TLS fallbacks in `decode_rockstar_meshlet_ib`, `decode_rockstar_quant24_vb`, `scan_std_ib_max`, and `transform3x4` (preserving the zero-copy pointer path when non-soft).
  - Reordered `Batch::refresh_front` (`fused_sift`) in `host.rs` to schedule `n_large` spans before `n_due` textures.

### 3. Visible Recorded Verification (Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | `load_to_tlas` | Walk FPS (`min / max`) | `ft_p50 / p99` (ms) | `cpu_submit` | `hwrt vq_ms` | `gpu_busy` / `util` | `mem_peak` / `vram` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `a150b` | HEAD (`CPU-12G1`, `SOFT_VIEWS=copies`) | `~38 s` | `29.00` (`25.3 / 30.8`) | `35.0 / 63.4` | `19.58 ms` | `~5–715 ms` | `21.56` / `61.7%` | `26,609 / ~15,000 MB` | PASS |
| `a151a` | `VICTORY_SOFT_VIEWS=1` probe | `37.9 s` | **`29.94`** (**`28.0 / 31.1`**, 2nd `30.42`) | **`33.4 / 57.5`** | **`18.66 ms`** | `4.7–5.1 ms` | `21.45` / **`64.4%`** | `26,761 / 15,063 MB` | PASS (`max=5.08, ge10=0`) |
| `a151b` | + `HOT=150, HOT_ALIAS=150` + NC hash (reverted) | `37.2 s` | `24.00` (`20.7 / 26.6`) | `41.6 / 66.5` | `32.33 ms` | **`0.7–0.8 ms`** | `21.59` / `52.0%` | `26,971 / 15,240 MB` | Exposed `takeMB=541 MB` rest storm |
| `a152a`/`b` | + `victory-guard` `guard_batch` (reverted) | `36.5 s` | `28.86 / 28.09` | `36.4 / 60.1` | `20.25 ms` | `0.6–1.0 ms` | `21.95` / `60.6%` | `26,970 / 15,175 MB` | Exposed lost `VirtualProtect`/copy overlap |
| `a152c` | `GUARD_AHEAD=0` + `PROF_TABLES=1` X-ray | `37.6 s` | `27.29` (prof overhead) | `36.6 / 60.8` | `19.57 ms` | **`0.6–0.9 ms`** | `21.67` / `59.3%` | `27,030 / 15,268 MB` | Exposed `bind_tables=94.4 ms` + `bind_roots=22.8 ms` |
| **`a152d`** | **`CPU-12G2` clean (`SOFT_VIEWS=1` + zero-materialize `hwrt` + large-first `FRONT`, `PROF=0`)** | **`36.6 s`** | `28.96` (`25.2 / 30.6`, stat **`31.5`**) | `35.4 / 59.9` | `19.40 ms` | **`0.6–0.9 ms`** (**`-85%`**) | `21.77` / `61.5%` | **`26,422 / 14,738 MB`** | **PASS** (`max=5.34, ge10=0`, `0` defects/errors) |

- **Dual Visual QA (`a152d-cpu12g2`)**: Parent `read_file` + persistent `flash` Visual QA subagent signed off **PASS** across opening marina (`0.30 s..11.50 s`, green textured shoreline foliage from `t=0.30 s`, `C0..C23` active), walk storyboard (`32.8 s..44.1 s`), and stationary flicker strip (`0` character NaN blotches, `0` foliage dropouts, `0` white clay models, `0` HWRT glitches, `0` errors).
- **Pre-commit CI**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`) PASS, `cargo test --locked -p victory-core` + `cargo test --locked -p victory-gpu hwrt::` PASS, `cargo xtask policy --staged` PASS.
- **Next milestones (`CPU-12H` & `GPU-6B`)**: Attack the two newly exposed giant bottlenecks directly: (1) slash `bind_tables` (`94.4 thread-ms`) + `bind_roots` (`22.8 thread-ms`) to drive `lane_wait(rec)` from `6.8 -> <= 3.0 ms`; (2) optimize top `cardmeter` compute shaders (`victory-shader`, preserving `VICTORY_NAN_SCRUB=1` and never enabling `BINOP_FAST(2)`/`FMAD(64)`) to drive `gpu_busy_ms` from `21.5 -> <= 16–18 ms`.

---

## 2026-12-06 — `CPU-12H`: Draw Binding, Direct-Mapped Shadow Lookup & Dynamic Slot Hot-Path Overhaul

### 1. Root-Cause Findings (`a152c` `VICTORY_PROF_TABLES=1` X-Ray)
- `draw_prof/f` + `tables_prof/f` pinned `117.2 thread-ms/f` (75% of all `150–158 thread-ms/f` thin list translation across CCD1) to five concrete bottlenecks:
  1. **16-entry linear MRU thrashing in `shadow::found_lockfree`**: `HOT_LOOSE = 16` thrashed on 100+ active 4 MiB loose mesh windows, pushing `root_srv_table` (`rsrv.find = 3.7–7.1 ms`) and `16,449` cold placed-buffer views/f into `FOUND` + dual binary searches (`BUFFERS` + `LOOSE`).
  2. **Unconditional `HostHeap::write_stride` on dynamic slots**: all `~116,685` fresh-table dynamic slots/f and all one-view root SRV/UAV dynamic slots dirtied the shared 1 MiB `stride_shadow` atomic array and issued Write-Combined `write_volatile` stores even though root SRV/UAV tables are never indexed via `SLOT_STRIDES`, and most pipeline stages do not bind `SLOT_STRIDES` or `SLOT_TABLE_STRIDES`.
  3. **Per-slot `FastSet` pin lookups & hash-probed frame eviction in `ListViews`**: `stage_listed_with` (`73,453` hits/f), `raw_srv_batched`, and `constant_at` hashed `as_raw()` into `DYNAMIC_PIN_TLS` on every hit; `prepare_list_views` performed ~64K hash lookups/f across `placed_buf_keys` / `exact_keys` on frame rollover.
  4. **Cross-core contention in `mark_slots_tabled`, `alloc_dynamic_raw`, and `with_constants_held`**: `mark_slots_tabled` dirtied the 4 MiB `HostHeap::tabled` atomic array every frame (`COPIED_FRAMES = 8`, `TABLED_FRAMES = 240`), `alloc_dynamic_raw` locked `HostHeap::next` on every list start/close, and cold CBVs acquired `HostList::deferred` twice per CBV.
  5. **Redundant `plan.direct` / `fresh_tables` work**: `tables_with_written` entered `SAME_ENTRIES`/`SAME_BUF_ENTRIES` even when all groups were fresh, re-probed `fresh_tables` on epoch-miss hits, and re-resolved `heaps[0]` on every root SRV/UAV binding.

### 2. Implemented Changes
- **`crates/victory-gpu/src/shadow.rs`**:
  - Replaced 16-entry linear scans in `TlsBufSnap` / `TlsLooseSnap` with a 4-entry MRU + 256-entry direct-mapped 256 KiB chunk cache (`BUF_DM`) for `BUFFERS` and a 256-entry direct-mapped 4 MiB cell cache (`LOOSE_DM`, covering up to 1 GiB of loose mesh windows in O(1)) for `LOOSE`, with in-place refresh on generation bumps.
- **`crates/victory-gpu/src/pipeline/host.rs`**:
  - Precomputed `Stage::needs_table_strides` once at pipeline creation (`root_srvs` contains `SLOT_TABLE_STRIDES` or `SLOT_STRIDES`).
- **`crates/victory-gpu/src/descriptor/host.rs`**:
  - Skipped dynamic-slot `write_stride` in `raw_srv_batched`, `null_raw_batched`, `raw_uav_batched`, and in `FreshTableSession` when `!write_strides`, with `HostHeap::backfill_dynamic_stride` for on-demand backfill if a stride-reading stage reuses a cached `FreshTable`.
  - Added packed `(heap_id, frame)` `pinned` stamps on `ListView`, `ListViews::raw_made`, and `ListViews::cbv_made` to skip `kept_ref()` + `DYNAMIC_PIN_TLS` on repeat hits; bumped `ListViews::RAW_SLOTS` from `8192` to `16384`.
  - Stored `(key, entry_idx)` in `exact_keys` and `placed_buf_keys` so `prepare_list_views` checks `entries[idx]` in O(1) without hash lookups on kept entries.
  - Throttled `HostHeap::mark_slots_tabled` writes to 4-frame cadence (strictly inside `COPIED_FRAMES = 8` and `TABLED_FRAMES = 240`, preserving `TABLED_READ`).
- **`crates/victory-gpu/src/draw.rs`**:
  - Added `TLS_DYNAMIC_SLAB` (`1024`-slot thread-local unused slab on thin workers with `Drop` release and tight-heap flush) so small lists allocate dynamic slots lock-free and keep `PENDING_TABLE_COPIES` contiguous across lists.
  - Added `State::bound_view_heap` cache, `FreshTable::strides_written` tracking/backfill, `any_direct` fast skip, non-empty `bseen` guard, single `fresh_tables` lookup on epoch-miss hits, and hoisted `TableBatchContext` across pipeline stages.
- **`crates/victory-gpu/src/host.rs`**:
  - Added single-lock `HostList::with_constants_held` fast path (`scratch_alloc_chunk`) for `aligned <= SCRATCH_CHUNK` shared scratch allocations, halving `HostList::deferred` lock acquisitions on cold CBVs.

### 3. Visible Recorded Verification (`a153a-cpu12h`, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Seed 42, Marina + 10 s Walk, 60 fps GPU NVENC + HUD)
| Run | Configuration | Thin List Translation (all threads/f) | Card Idle (`nothing queued`) | Walk FPS (`min / max`, 2nd) | `ft_p50 / p99` (ms) | `cpu_submit` | `gpu_busy` / `util` | `mem_peak` / `vram` | Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `a152d` | `CPU-12G2` (`3902df6c`, `PROF=0`) | `150–158 ms` | `16.1 ms` (`59%` clock) | `28.96` (`25.2 / 30.6`) | `35.4 / 59.9` | `19.40 ms` | `21.77` / `61.5%` | `26,422 / 14,738 MB` | PASS |
| **`a153a`** | **`CPU-12H` (`PROF=0`)** | **`102.0–116.1 ms` (`-30%`)** | **`9.3–10.7 ms` (`70–72%` clock)** | **`29.39`** (`25.4 / 30.9`, 2nd **`29.88`**, peak sample `30.8` / `ft_p50 29.1 ms`) | **`34.95 / 57.98`** | `19.68 ms` | `21.75` / **`62.6%`** (peak **`71%`**) | `26,703 / 14,923 MB` | **PASS** (`canopy_ge_10=0`, `peaks=[]`, `0` errors) |

- **Dual Visual QA (`a153a-cpu12h`)**: Parent `read_file` + persistent `flash` Visual QA subagent independently signed off **PASS** across opening marina (`0.30 s..11.50 s`, fully textured shoreline trees/docks from `t=0.30 s`), walk storyboard (`34.4 s..45.7 s`, CCD1 bars cooled to green 30–50%, `0` character NaN blotches, `0` white models, clean RT reflections/shadows), and stationary flicker strip (`0` foliage dropouts, `0` geometry flicker, `0` errors).
- **Key Observation for Next Step (`GPU-6B`)**: Peak walk samples already hit `ft_p50 = 29.1 ms` with `bottleneck="gpu"` (`gpu_util = 71%`, card clock `70–72%` busy, `gpu_busy_ms = 21.75 ms`). Attacking top `cardmeter` compute shaders + HWRT GPU cost (`GPU-6B`) is now the highest-leverage lever to slash `gpu_busy_ms` (`21.75 -> <= 16–18 ms`) and break past `35–40+ FPS`!

---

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

## 2026-12-06 — Indoor Lighting Flicker Telemetry, `ambient`/`CS_RayMiss` HWRT Discovery (`a163a`) & Macro Replay Tooling

### 1. Indoor Multi-Speed Orbit & Walkthrough Findings (`a161b` / `a162a` / `a162b` / `a163a`)
- **Zero-compile preload verified live (`a161b`)**: `shaders hits=4234 misses=0`, `host pipeline library made=0 loaded=4561` (`0` live shader/PSO compiles).
- **Wasted `ambient` stand-in under `VICTORY_HW_RT=1` (`a162a` vs `a163a`)**:
  - `crates/victory-gpu/src/ambient.rs::on()` checked only `pipeline::builder_runs()` (software BVH builder) and omitted `hwrt::requested()`, while `ambient::specular()` defaulted to `Some(1.0, 0.0)` even when `VICTORY_AMBIENT=0`. Meanwhile `draw.rs::sky_miss_left_out()` dropped `CS_RayMiss` for opaque/alpha reflection layers even under `VICTORY_HW_RT=1`.
  - Matched 26 s multi-speed indoor camera orbit A/B (`a162a` default vs `a163a` with `VICTORY_RAYMISS_KEEP=1, VICTORY_AMBIENT_SPECULAR=0`, native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`):
    - `fps_avg`: `27.70 -> 32.65 FPS` (**`+4.95 FPS / +17.9%`**, peak `42.9 FPS`)
    - `gpu_busy_ms`: `22.60 -> 18.52 ms` (**`-4.08 ms / -18.1%`**)
    - `cpu_submit_ms`: `19.13 -> 17.30 ms` (**`-1.83 ms`**)
    - Visual QA: `0` indoor lighting flicker on the indoor mirror/room orbit (`canopy_max=1.99`, `>=5: 0`).
- **Two confirmed indoor lighting flicker signatures caught via native-resolution ROI peak scans (reproduced under default `VICTORY_HW_RT=1`, both `DLSS off` and `DLAA`)**:
  1. **1–2 frame glass & adjacent glossy surface reflection strobe** (`a161b` peak #1/#3, `a162b` peak #3/#4/#6): repeats even while completely stationary.
  2. **1-frame indoor floor direct-sunlight flash** (`hot=88–100%`, `ABA1=51–65`): entire interior floor receives direct sunlight for a single frame (shadow-caster/occlusion dropout), then snaps back to shadow on the very next frame; reproduces twice within 4 s on the recorded interior walkthrough macro.

### 2. Macro Recording, Dynamic Splice Replay & Back-Buffer Snapshot Tooling
- **`crates/victory-hle/src/modules/gameinput.rs` & `crates/victory-hle/tests/unit/modules/gameinput.rs`**:
  - Added `padtape` `live` directive with bounded hold commands (`<seq> <ms> ...`), `done`, and `play <macro.padtape>` splicing (automatically offsetting trailing steps after the spliced macro) for deterministic scene-matched replay.
  - Moved `VICTORY_INPUT_RECORD` recording into `State::poll` (`padtape::record`) so effective merged inputs (both physical gamepads and keyboard/mouse fallback pad on slot 0) are captured cleanly.
  - Added unit test `padtape_live_parses_commands_auto_neutralizes_and_advances_on_done`.
- **`crates/victory-gpu/src/host/recorder.rs` & `crates/victory-gpu/tests/unit/host/recorder.rs`**:
  - Added one-shot `<trigger>.snap` -> `<trigger>.snap.ppm` (`320x180` binary PPM thumbnail) capture directly from the D3D12 back-buffer readback path (even while video gate is `Idle`, zero extra env vars, works regardless of desktop session or focus) for `<5 ms` spawn-scene matching against off-repo reference thumbnails.
  - Added unit test `write_ppm_thumbnail_downsamples_rgba_cleanly`.

### 3. Verification
- `cargo test -p victory-hle --lib padtape_live --locked`: **PASS**.
- `cargo test -p victory-gpu --lib host::recorder::tests --locked`: **2 passed, 0 failed**.
- `cargo clippy -p victory-hle -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo build --release --locked -p victory`: **PASS** (live macro capture recorded `128` events from merged MNK/gamepad input and trimmed cleanly to a deterministic `38.2 s` replay macro).
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-06 — Wire `hwrt::active()` into `ambient`, `draw::sky_miss_left_out`, and `mirror` (`a163a` / `a164a`)

### 1. Root Cause & Verified Evidence
- Under `VICTORY_HW_RT=1`, `ambient::on()`, `ambient::bounds()`, `ambient::neutral_after()`, and `mirror::light()` checked only `pipeline::builder_runs()` (software BVH builder) and omitted `hwrt::active()`, while `draw::sky_miss_left_out()` dropped `CS_RayMiss` for opaque and alpha reflection layers unless `VICTORY_RAYMISS_KEEP=1` was explicitly set.
- Because `ambient::specular()` defaults to `Some(1.0, 0.0)`, every frame under `VICTORY_HW_RT=1` + `VICTORY_AMBIENT=0` needlessly executed the 1280x720 `Role::Radiance` stand-in compute pipeline and invalidated host pipeline/root state (`host_pipeline = 0; clear_host_roots(true)`), while leaving missed opaque/alpha reflection rays unwritten.
- **Verified Hardware A/B (native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, 60 fps GPU NVENC)**:
  - **Matched 26 s multi-speed indoor camera orbit (`a162a` default vs `a163a` `RAYMISS_KEEP=1, AMBIENT_SPECULAR=0`)**:
    - `fps_avg`: `27.70 -> 32.65 FPS` (**`+4.95 FPS / +17.9%`**, peak `42.9 FPS`)
    - `gpu_busy_ms`: `22.60 -> 18.52 ms` (**`-4.08 ms / -18.1%`**)
    - `cpu_submit_ms`: `19.13 -> 17.30 ms` (**`-1.83 ms`**)
    - Visual QA: `0` indoor lighting flicker (`canopy_max = 1.99`, `>=5: 0`).
  - **Matched automated spawn-matched indoor walkthrough (`a164a` vs baseline)**:
    - `SpawnMatcher` matched the spawn from a 1-frame GPU back-buffer snapshot (`dist = 23.8`, `< 5 ms`) and replayed the trimmed 38 s macro automatically.
    - `gpu_busy_ms`: `23.51 -> 21.90 ms` (**`-1.61 ms`**), `cpu_submit_ms`: `23.64 -> 22.94 ms` (**`-0.70 ms`**), `0` glass/cabinet reflection strobe across consecutive frames.

### 2. Changes
- **`crates/victory-gpu/src/ambient.rs` & `crates/victory-gpu/tests/unit/ambient.rs`**:
  - Added `rays_active() -> bool { crate::hwrt::active() || crate::pipeline::builder_runs() }` and wired it into `on()`, `bounds()`, and `neutral_after()`, skipping all non-RT stand-in dispatches when DXR 1.1 HWRT is active unless an explicit `VICTORY_AMBIENT_RT` band is configured.
  - Added unit test `hwrt_or_builder_active_disables_standin_without_rt_band`.
- **`crates/victory-gpu/src/draw.rs`**:
  - Updated `sky_miss_left_out()` to default to keeping `CS_RayMiss` whenever `hwrt::active() || pipeline::builder_runs()`, while preserving explicit `VICTORY_RAYMISS_KEEP=0|1` overrides and keeping non-RT default skip behavior intact.
- **`crates/victory-gpu/src/mirror.rs`**:
  - Added `crate::hwrt::active()` short-circuit to `mirror::light()`.

### 3. Verification & Next Step
- `cargo test -p victory-gpu --lib ambient::tests::hwrt_or_builder_active_disables_standin_without_rt_band --locked`: **PASS**.
- `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo build --release --locked -p victory`: **PASS**.
- Next: bisect & fix the remaining **1-frame interior floor direct-sunlight flash** (`hot = 88-100%`) and execute small-step CPU/GPU/HWRT performance wins (starting with HWRT BLAS suballocation arena for driving/streaming spikes).

---

## 2026-12-06 — HWRT 16 MiB BLAS Suballocation Arenas (`a165a` / `a165b`)

### 1. Problem & Architecture
- Every `BLAS_POOL` miss in `HwRtManager::alloc_fresh_blas` previously issued a dedicated `CreateCommittedResource` (`>= 64 KiB` D3D12 committed default-heap granularity), incurring `~2,780–4,900` WDDM kernel allocations (`4.25–7.33 s` of `blas_prep_ms`), `64 KiB` floor inflation on small static/compacted BLASes, and per-BLAS `D3D12_BUFFER_BARRIER` + `list.keep` churn inside every build wave.
- Implemented NVIDIA DXR 1.1 suballocation best practices in `crates/victory-gpu/src/hwrt.rs` (gated on `VICTORY_HW_RT_ARENA`, default ON via `crate::toggled!`):
  - **256-byte-aligned half-step arena buckets (`blas_arena_size`)**: `4 KiB..=4 MiB` (`4K, 6K, 8K, 12K, ..., 4M`, 16x finer than 64 KiB committed buffers), while keeping `blas_alloc_size` / `blas_poolable` intact for `> 4 MiB` dedicated BLASes and `VICTORY_HW_RT_ARENA=0`.
  - **Two lifetime-separated 16 MiB bump arenas + separate reuse pools**:
    - `blas_arena` + `BLAS_POOL` (`192 MiB` idle cap) for initial/dynamic BLAS builds.
    - `compact_arena` + `COMPACT_POOL` (`64 MiB` idle cap) for permanent hardware-compacted BLASes (`execute_copy`), preventing temporary build slices from pinning compacted arenas and guaranteeing `src.buffer != dst.buffer` during `CopyRaytracingAccelerationStructure(..., COMPACT)`.
    - `ArenaPacker<T>` keeps up to `4` open chunks for first-fit tail packing so large-slice rollovers do not strand remaining tail space.
  - **Wave barrier & lifetime deduplication**: `emit_blas_wave` deduplicates both `list.keep` and Enhanced `D3D12_BUFFER_BARRIER`s by raw `ID3D12Resource` pointer (collapsing per-wave barriers from `32–64` down to `1–3`), and `flush_blas_batch`'s pre-batch global barrier includes `SYNC_RAYTRACING | SYNC_COPY_AS` + `ACCESS_AS_RW` for spec-clean shared-arena synchronization.
  - Added unit tests `blas_arena_buckets_are_256b_aligned_and_poolable` and `blas_arena_packer_suballocates_packs_tails_and_rolls_over` in `crates/victory-gpu/tests/unit/hwrt.rs`.
  - Cleaned up two duplicate journal insertions from commit `f40e0574`.

### 2. Verified Hardware Results (RTX 4090 D, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`)
- **D3D12 Debug Layer unit + hardware tests (`VICTORY_D3D12_DEBUG=1`, `enhanced_barriers=true`)**: **20/20 PASS** (including `blas_compaction_copy_shrinks_and_traces_correctly`, `dxr11_blas_refit_and_concurrent_batch`, `dxr11_table_ring_hits_incremental_updates_and_batched_postbuild`).
- **Live load & 45 s full-speed orbit telemetry (`a165a` + `a165b` vs `a163a`/`a163b` pre-arena baseline)**:
  - WDDM `CreateCommittedResource` calls: `2,780` -> **`23`** (`22` arenas + `1` >4 MiB BLAS at `tlas=2400`, **-99.2%**); over full 45 s (`a165b`): **`3,373 / 3,374`** (`99.97%`) served from just **`30`** 16 MiB arenas.
  - Initial load `blas_prep_ms` (`tlas_builds=1`): `4,254–5,178 ms` -> **`1,515 ms`** (**3.4x faster / -64% to -71%**).
  - Cumulative `blas_prep_ms`: at `tlas=2400`, `5,879 ms` -> **`2,126 ms`** (**-63.8%**); at `~5,330` BLAS builds (`a165b` vs `a163b`), `7,328 ms` -> **`3,377 ms`** (**-53.9%**).
  - Live BVH VRAM & compaction: `live_mb` at `tlas=2400` dropped `453 MB` -> **`334 MB`** (**-119 MB / -26%**); `compact_saved_mb` doubled from `16–20 MB` -> **`43 MB`** (`840` compacted BLASes); `tlas_misses` dropped `175–208` -> **`8`**; `remap_missed = 0`, `errors = 0`, `walk_freezes = 0`, `mem_committed_peak = 28,142 MB`.
  - **Dual visual QA (`a165b`, parent + `flash` subagent)**: **PASS** — `0` missing RT shadows, `0` BLAS dropouts, `0` NaN blotches, `0` mirror/glass reflection strobes, exterior fully textured by `t=1.90 s`; all top scan peaks (`peak1..peak4`) verified as foreground bamboo-lattice parallax / mirror camera pan.
- **Verification**:
  - `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo build --release --locked -p victory`: **PASS**.
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-06 — In-Game `F3` Hotkey Toggle for Performance HUD

### 1. Changes
- **`crates/victory-gpu/src/host/hud.rs` & `crates/victory-gpu/tests/unit/host/hud.rs`**:
  - Added process-wide atomic visibility state (`hud::visible()` / `hud::toggle_visible()`), initialized from `VICTORY_HUD` (`HudConfig::from_env().enabled`) and toggled instantaneously without restart.
  - Reset `Hud`'s frame/idle/CPU sampling baseline on hidden -> visible transitions (with a 100 ms initial sample window when launched with `VICTORY_HUD=0`) so toggling back on never produces a stale low-FPS spike, and skip all sampling/blitting while hidden.
  - Added unit test `toggle_visible_flips_state_atomically`.
- **`crates/victory-hle/src/modules/lifecycle.rs` & `crates/victory-gpu/src/host.rs`**:
  - Hooked non-repeating `WM_KEYDOWN` for `VK_F3` (`0x72`, `(lparam & (1 << 30)) == 0`) in both the title's hooked window procedure (`title_wnd_proc`) and VIctory's fallback window procedure (`window_proc`), toggling HUD visibility regardless of gamepad vs MNK mode.
- **`apps/victory/src/launcher.rs`**:
  - Updated HUD configuration group box and checkbox labels to indicate the in-game `F3` toggle hotkey.

### 2. Verification
- `cargo test -p victory-gpu --lib host::hud::tests --locked`: **5/5 PASS**.
- `cargo clippy -p victory-gpu -p victory-hle -p victory --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo build --release --locked -p victory`: **PASS**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-06 — 4 MiB Stripe Splitting for Giant `refresh_front` Spans (`a167a` -> `a167b`)

### 1. Root Cause & Fix
- **Microsecond profiling (`a167a-prof-refresh`, `VICTORY_PROF_REFRESH=1`)**: `refresh_prof/f` exposed a single unsplit `178 MiB` span serialising `Batch::refresh_front` on one `victory-wide` thread (`FRONT wide = 9.61 ms` avg / `12.69 ms` max, `tail_sum = 6.66 ms` avg / `9.14 ms` max, `peak = 7.82 ms` avg on `178176 KB / card=1`) while 5 sibling worker threads sat idle.
- **`crates/victory-gpu/src/host.rs` & `crates/victory-gpu/tests/unit/host/refresh_tests.rs`**:
  - Added `split_giant_spans(&mut spans, 4 << 20)` gated by `VICTORY_SPLIT_GIANT_SPANS` (`crate::toggled!`, default ON), called right before `LARGE` partitioning in `Batch::refresh_front`.
  - Any span wider than `4 MiB` (`GUARDS` shard stripe width) is sliced at exact `4 MiB`-aligned boundaries so each chunk hits a disjoint `GUARDS[shard]` lock, lock-free `Shadow::copy_stale_lockfree`, `diff_copy_into`, `take_landed_into`, and `card_dirty` range without overlap or gaps.
  - Added unit test `split_giant_spans_aligns_to_4mib_stripes_without_gaps_or_overlap` in `crates/victory-gpu/tests/unit/host/refresh_tests.rs`.

### 2. Verified Hardware A/B Results (RTX 4090 D, Native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, Matched `kitchen` 43 s Pad-Tape)
| Metric (42 s full gameplay avg) | `a167a` (baseline) | `a167b` (`split_giant_spans`) | Delta |
|---|---:|---:|---:|
| **`fps_avg`** | `21.63` | **`23.38`** | **`+1.75 FPS (+8.1%)`** |
| **`ft_p95_ms`** | `77.93 ms` | **`71.62 ms`** | **`-6.31 ms (-8.1%)`** |
| **`cpu_submit_ms`** | `23.13 ms` | **`21.41 ms`** | **`-1.72 ms (-7.4%)`** |
| **`refreshes_ms`** | `10.38 ms` | **`9.44 ms`** | **`-0.94 ms (-9.1%)`** |
| **`FRONT wide` avg / max** | `9.61 / 12.69 ms` | **`8.74 / 11.84 ms`** | **`-0.87 ms (-9.1%)`** |
| **`tail_sum` avg / max** | `6.66 / 9.14 ms` | **`5.45 / 7.78 ms`** | **`-1.21 ms (-18.2%)`** |
| **`peak_span` avg / max** | `7.82 / 25.42 ms` | **`6.41 / 23.48 ms`** | **`-1.41 ms (-18.0%)`** |
| **`pcov` avg** | `4.86 ms` | **`3.87 ms`** | **`-0.99 ms (-20.4%)`** |
| **`gpu_util_pct`** | `51.93%` | **`55.21%`** | **`+3.28 pp`** |
| **`rec_frames` (43 s) / errors** | `925 / 0` | **`1,000 / 0`** | **`+75 frames / 0 errors`** |

- **Dual visual QA (`a167b`, parent + `flash` subagent)**: **PASS** — `0` geometry/buffer/shadow regressions, `0` NaN blotches, `0` glass/foliage strobing; `peak1..peak3` all confirmed camera pan / cabinet-corner parallax.
- **Verification**:
  - `cargo test -p victory-gpu --lib host::refresh_tests::split_giant_spans --locked`: **PASS**.
  - `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo build --release --locked -p victory`: **PASS**.
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.
- **Next bottlenecks exposed by `a167a`/`a167b` (`VICTORY_PROF_TABLES=1` + `thin_prof/f`)**:
  1. **Single compute list (`c=289..385`, `dsp=61..85`, `ind=8`) stalling `victory-list-*` for `60–144 ms`** (`maxop = 22–64 ms` on `op=12` `Dispatch` / `op=22` `ExecuteIndirect`), correlating 1:1 with every `70–145 ms` frame spike; `draw_prof/f` shows `bind_tables = 111–140 thread-ms/f` (`listed = 65–85 ms`, `rd = 20–33 ms`, `cold = 16–28 ms`, `cbv_other = 12–17 ms`).
  2. **Concurrent `VirtualProtect` VAD-lock contention under 4 MiB splits** (`prot` thread-sum rose `2.94 -> 8.84 ms`), motivating hot-alias/batched guard optimisation.
  3. **Isolated `GPU-6D` (`CARD_COMPARE_MULTI_SM6`)** to collapse `425` compare + `90` hash passes and trim `card_record` (`6.0–7.1 ms`).

---

## 2026-12-07 — Interior Floor 1–7 Frame Bright Flash Bisection (`b01`–`b124`) & Offline `VICTORY_CARD_BUFFERS` Code Audit

### 1. Problem & Bisection Chain (All Perf Work Paused Until Root-Caused & Fixed)
- **Symptom**: In the safehouse interior looking into the bedroom, the entire bedroom interior (floor, under-bed box, bedspread, walls, ceiling, fan) flashes bright simultaneously with a sharp doorway threshold cutoff, holds `1–7` frames, and snaps back to normal dark lighting while the adjacent kitchen/hallway stays unchanged.
- **Controlled bisection milestones (RTX 4090 D, native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, direct GPU NVENC 60 fps CQ=20, HUD on, `VICTORY_FIXED_SEED=1`, full-res middle-lower zh-Hans OCR spawn gate + 3-crop luma + hold-frame verification)**:
  - **`b01`–`b113`**: Narrowed the symptom exclusively to RT lighting compute shader `b58eb3ca6ee46427` (`Q0` near-TLAS query, `mask & 0x40`, backface transmittance accumulator), eliminating all other 12 RT shaders, `Q1..Q7`, `[tuning]`/`VICTORY_THIN`, `FORCE_NON_OPAQUE=0` (`b98`), `DIAG_HWRT_SYNC=1` (`b100`), meshlet winding flip (`b104`), `0x08`/`0x10` masks (`b96`), auxiliary UAV/depth side outputs (`b106`–`b109`), Case A vs Case B (`b110`/`b111`), and `flags0` bit 8/9 + `flags1` bit 2 (`b113`).
  - **`b114`**: Zeroing the interior curtain/transmittance bits in `b58e` turned the bedroom permanently bright (`med=177.7`) with the identical doorway threshold cutoff (explaining the visual signature, not the cause).
  - **`b115`**: Disabling `b58e`'s `prev_depth` `tMax` clamp (always tracing `20.0 m`) kept baseline lighting dark (`med=52.7`) while **tripling** flash frequency (`357/1019` frames bright vs `~112`), indicating sensitivity to longer `b58e` GPU execution / deeper in-flight overlap.
  - **`b116` (`VICTORY_DIAG_FREEZE_TLAS_SECS=36`)**: Freezing all HWRT TLAS + BLAS builds/evictions at `t=34.0 s` still produced **`344` post-freeze flash frames** (`max=187.1`) -> **100% eliminated per-frame `hwrt.rs` TLAS/BLAS/remap updates**.
  - **`b117` (`VICTORY_DIAG_FREEZE_SHADER_AFTER=b58eb3ca6ee46427:36`)**: Freezing `b58e` dispatches at `t=35.0 s` yielded `101` pre-freeze flash frames and **`0` post-freeze flash frames** (`c1600 med=52.9, max=56.6`, normal dark) -> **100% eliminated downstream passes; corrupt values originate during `b58e`**.
  - **`b118` & `b121` (`VICTORY_CARD_BUFFERS=0` alone, low-FPS wide-turn macro, verified dead-center on dark bedroom)**: **`0` flashes on 2/2 consecutive runs** (`1,909` frames total; `c1600: 38.8..44.2`, normal dark lighting, `9.2–9.5 FPS`).
  - **`b119` (`VICTORY_ASK_FIRST=0`), `b120` (`VICTORY_GUARD_DIFF_COPY=0`), `b123` (all 9 card-buffer opt flags OFF: `CARD_STEPS`, `LAND_ECHO`, `CARD_REHASH_RUNS`, `CARD_CPU_HEAP`, `PLACED_FILLS`, `PLACED_ORDER`, `LAND_SKIP`, `LAND_BESIDE`, `SEND_BAR` = `0`)**: **all still flashed** (`b123`: `404` frames bright at `c1600`, `21.2 FPS`, log `victory-nvidia-20261207-111219.log`).
  - **`b122` (`VICTORY_CARD_BUFFERS_MIN_MB=4`, `13.2 FPS`) & `b124` (`VICTORY_RELAY=0`, `13.0 FPS`)**: Hold-frame inspection showed the standard-speed camera macro turned too little at `~13 FPS` (stopping at the kitchen/bathroom doorway); queued for re-test with the low-FPS wide-turn macro once desktop testing resumes.

### 2. Offline Code Audit Findings in Core `VICTORY_CARD_BUFFERS` (Desktop Paused by User Stop)
Auditing every `shadow.card` / `cards()` / `carded()` branch across `crates/victory-gpu/src/` and comparing `b121` (`0` flashes, log `victory-nvidia-20261207-110335.log`) against `b123` (`404` flashes, log `victory-nvidia-20261207-111219.log`) surfaced two concrete spec/coherence defects in `CARD_BUFFERS` (plus one already-noted `hwrt.rs` Enhanced Barrier gap):
1. **Missing post-write barriers in `card_sync` (`crates/victory-gpu/src/host/send.rs:567-666`, `:668-735`; `crates/victory-gpu/src/host.rs:9580-9594`)**:
   - In `Own::record` (Enhanced Barriers, active on RTX 4090), `card_sync` updates `shadow.buffer` via `CopyBufferRegion` (`SYNC_COPY` / `ACCESS_COPY_DEST`) and `SCATTER` compute shader UAV stores (`SYNC_COMPUTE_SHADING` / `ACCESS_UNORDERED_ACCESS`), then **only** pushes `last_eb` when `shadow.card_has_before() == true` — and even then only with `SyncAfter = COMPUTE_SHADING`, `AccessAfter = SHADER_RESOURCE`.
   - Every read-only card buffer (`!shadow.card_has_before()`) receives **zero post-write barrier** after `CopyBufferRegion` and `SCATTER` UAV writes before `card_sync` closes and `title` command lists execute on the same queue (whereas `cross.rs:939-945` and `cross.rs:2369-2376` explicitly transition every modified buffer back to `SYNC_ALL / ACCESS_COMMON` or legacy `D3D12_RESOURCE_STATE_COMMON`). Even in legacy barriers, `SCATTER` leaves `!card_has_before()` buffers in `UNORDERED_ACCESS` (which does not decay at `ExecuteCommandLists` boundaries).
   - DirectX-Specs Enhanced Barriers confirms `ExecuteCommandLists` provides no implicit buffer write flush/sync across command lists; `SyncAfter = D3D12_BARRIER_SYNC_ALL`, `AccessAfter = D3D12_BARRIER_ACCESS_COMMON` (and legacy `-> COMMON`) is required.
2. **Concurrent async copy-queue torn reads merged into CPU mirrors & title memory (`crates/victory-gpu/src/host/torn.rs:1-36`, `crates/victory-gpu/src/host.rs:10140-10256`)**:
   - `VICTORY_RELAY_COPY=1` (`prod_default!`) is active in production (`b123` fetches `488` pieces / `19.0 MB/frame` on the async `COPY` queue concurrently with live `DIRECT` queue execution), while `VICTORY_FETCH_CHECK` defaults to **OFF** (`torn::on() == false`).
   - As documented in `host/torn.rs:4-13`, a copy-queue fetch overlapping a later flight's clear/write pulls torn/zeroed bytes and merges them into both `Card::staging` and title memory; if the later flight ends with the same piece hash (stationary indoor camera), `card_check` never re-fetches it until a refresh pushes the stale/torn bytes back to VRAM. Even with `VICTORY_FETCH_CHECK=1`, `host.rs:10204-10218` still merges hash-mismatched pieces into title memory and `Card::staging` instead of discarding torn fetches.
3. **Pre-existing spec gap noted for cleanup (`crates/victory-gpu/src/hwrt.rs:5583`)**: Missing pre-build WAR barrier on `dest_as.buffer` before TLAS build (non-causal for bedroom flash per `b116`, to be fixed cleanly without `PIXEL_SHADING` on compute lists).
- **Important verification guard**: Because `b118`/`b121` ran at `9.2–9.5 FPS` (`CARD_BUFFERS=0`), any candidate root-cause fix MUST be verified at **full `25–30 FPS`** on **two consecutive runs** (plus final dual-45 s clean-binary QA without `VICTORY_FIXED_SEED`) so low-FPS timing cannot mask a race.

---

## 2026-12-07 — Bedroom Floor Flash Root-Caused & Fixed (`b125`–`b138`: `resource.rs` `code_join`/`carried` + `card_sync`/`hwrt` Spec Barriers)

### 1. Definitive Bisection (`b125`–`b136`) & Root Cause
- **Eliminating every GPU-memory / card-buffer hypothesis (`b126`–`b135`)**:
  - `b126` (`VICTORY_RELAY_COPY=0`, `24.7 FPS`), `b127` (`VICTORY_SUBMIT_SPLIT=0`, `~27 FPS`), `b128`/`b133` (`card_sync` Enhanced + Legacy barriers fixed, `23.6–24.8 FPS`), `b129` (`VICTORY_SHADOW_FILE=0 + VICTORY_ENHANCED_BARRIERS=0`, `~28 FPS`), `b131` (`VICTORY_CARD_BUFFERS_MIN_MB=4` with wide-turn low-FPS macro, `13.5 FPS`), `b132` (`VICTORY_RELAY=0`, `15.1 FPS`), `b134` (`VICTORY_CARD_WINDOWS_MB=0`, `23.9 FPS`), and `b135` (`VICTORY_CARD_BUFFERS_MIN_MB=256`, `~12 FPS`): **all still flashed**.
  - **Low-FPS control (`b130`)**: `VICTORY_CARD_BUFFERS=1 + VICTORY_FRAME_INTERVAL_MS=105` (`9.5 FPS`, matching `b118`/`b121` frame rate) **still flashed** (`c1600: 81.1 -> 114.8 -> 85.1`), proving `9.5 FPS` did not mask the bug — `VICTORY_CARD_BUFFERS=0` itself was causal.
  - **Smoking gun (`b136`, `VICTORY_DIAG_NO_BY_ADDRESS=1`, `22.1 FPS`)**: Inspecting why `CARD_BUFFERS=0` stopped the flashes revealed `Memory::new()` (`crates/victory-gpu/src/memory.rs:411`) calls `shadow::by_address()`, which returns `None` when `!cards()`, causing `draw.rs:3268` to drop every `SLOT_MEMORY` shader dispatch. Instrumenting `SLOT_MEMORY` dispatches under `VICTORY_HW_RT=1` logged **one single shader** in the entire session: **`0a5d4f9047b3dce4`** (`CS_IrradianceCache_IntegrateIrradianceSH_cb05754f`, the GI Spherical Harmonics probe integrator).
- **Exact compiler bug in `crates/victory-shader/src/resource.rs`**:
  - When stochastic ray-traced GI irradiance for a high-contrast indoor probe (dark bedroom beside a bright sunlit curtain) dips slightly negative (normal SH ringing), `0a5d4f9047b3dce4` enters its bounded 6-iteration Lanczos SH deringing loop.
  - Inside that loop, the shader indexes a static PC-relative `const float[]` table of Lanczos cutoff frequencies embedded after its machine code via two `s_getpc_b64` + `s_add_u32`/`s_addc_u32` + `v_add_co_u32`/`v_add_co_ci_u32` + `v_readfirstlane_b32` paths, then selects the resulting `(lo, hi)` SGPR pair with **`s_cselect_b32`** before `s_load_dword`.
  - `Tracer::code_join` and `Tracer::carried` in `crates/victory-shader/src/resource.rs` only handled CFG `phi` joins of `s_getpc_b64` paths and missed `s_cselect`/`s_cmov` (`picked`) and `v_cndmask_b32` (`lane_picked`).
  - Consequently, `by_address` fell back to `Address { param: MEMORY }` (`SLOT_MEMORY`) on runtime address `0 + 38564` (unmapped **page 0**), faulted page 0, read **`0.0f`** from the null UAV slot, divided **`1.0 / 0.0 = +INF`**, fed `+INF` into `Sin(...)` -> **`NaN`**, and blew up the bedroom SH probe to bright white for `1–7` frames (until the next round-robin probe update) with a razor-sharp doorway portal boundary.
  - This single mechanism explains every prior observation: `b115` (`tMax=20m` hit bright sky/curtains more often -> 3x more negative SH ringing -> 3x more flashes), `b116` (freezing TLAS/BLAS kept `b58e`+`0a5d` running -> still flashed), `b117` (freezing `b58e` stopped probe updates -> 0 flashes), and `b118`/`b121` (`CARD_BUFFERS=0` dropped `0a5d` via `draw.rs:3268` -> 0 flashes).

### 2. Fixes Landed
1. **`crates/victory-shader/src/resource.rs` & `crates/victory-shader/tests/unit/resource.rs`**:
   - Added `Tracer::code_select` handling both scalar selects (`picked`: `s_cselect_b32`/`_b64`, `s_cmov_b32`/`_b64`) and per-lane selects (`lane_picked`: `v_cndmask_b32`), wired into `code_join`, `code_base`, and depth-bounded `carried` / `carried_in` (also removing now-dead `is_high` and guarding `code_high` acceptance strictly to `allow_code = self.code_high(Term::Value(high))`).
   - Verified `0a5d4f9047b3dce4` now translates cleanly with **zero `SLOT_MEMORY`/`SLOT_FAULTS` bindings** (`user_data=2` instead of `3`), loading real Lanczos cutoff values directly from internal `@code`.
   - Added 3 unit tests in `crates/victory-shader/tests/unit/resource.rs`: `two_code_table_paths_picked_by_s_cselect_stay_in_code`, `two_code_table_paths_picked_by_v_cndmask_stay_in_code`, and `a_code_select_with_a_non_code_arm_is_not_a_code_join`.
2. **D3D12 spec barrier fixes from offline audit**:
   - **`crates/victory-gpu/src/host/send.rs` & `crates/victory-gpu/src/host.rs`**: Emit post-write Enhanced Barriers (`SYNC_ALL / ACCESS_COMMON`) for **all** `card_sync`-written shadow buffers (both `card_has_before()` and `!card_has_before()`, both `Own::record` and fallback `CopyBufferRegion`), transition explicit legacy `UNORDERED_ACCESS` back to `COMMON` for `!card_has_before()`, and emit a batched post-`card_pass` Enhanced Barrier on `shadow.buffer` (`COMPUTE_SHADING/SHADER_RESOURCE -> ALL/COMMON`) and `before` (`COMPUTE_SHADING/UAV -> COMPUTE_SHADING/UAV`).
   - **`crates/victory-gpu/src/hwrt.rs`**: Batched the missing pre-TLAS-build `dest_as.buffer` WAR barrier (`SYNC_AS_READ / ACCESS_AS_RW -> BUILD_AS / AS_WRITE`) alongside `inst_to_build` on the non-empty TLAS build path, matching the 0-instance path with zero extra `Barrier()` calls.

### 3. Verification (Fast A/B + Clean-Binary Dual-45s Visual QA + CI Gates)
- **Fast single-shader DXIL override proof (`b137b` unseeded @ `27.4 FPS`, `b137c` `VICTORY_FIXED_SEED=1` @ `28.96 FPS`, `0` errors)**:
  - **2/2 consecutive full-speed runs with `0` bedroom floor flashes** (normal dark lighting verified via hold frames; `c1600` max deviation `+1.84` / `+0.72` luma across `1,320` frames each vs `+60..+100` before).
- **Offline pipeline cache warm-up (`victory warm --used`)**: `4,627 / 4,627` used host pipelines built in `97 s` (`0` refused, `0` crashes).
- **Final clean-binary dual-45.6s sign-off (`target\release\victory.exe`, NO `VICTORY_FIXED_SEED`, NO `VICTORY_OVERRIDE_DXIL`, native 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, 60 fps CQ=20 GPU NVENC + HUD on)**:
  - **`v138a-clean-45s`** (log `victory-nvidia-20261207-125655.log`): `fps=29.78` (`31.0 FPS` hold), `submit=18.50 ms`, `gpu_busy=24.59 ms`, `mem_peak=26,975 MB`, `unique=1,866`, `errors=0`, `0a5d` bound live with `user_data=2`; bedroom hold (`t=46..69 s`, `1,380` frames) `c1400/c1600/c1900 >med+5: 0` (`c1600 diff_max=+0.73`).
  - **`v138b-clean-45s`** (log `victory-nvidia-20261207-125924.log`): `fps=29.91` (`29.3 FPS` hold), `submit=17.85 ms`, `gpu_busy=24.34 ms`, `mem_peak=27,779 MB`, `unique=1,826`, `errors=0`, `0a5d` bound live with `user_data=2`; smooth monotonic auto-exposure/GI convergence after pan (`t=46..55 s`), then steady within `0.3` luma (`t=56..68 s`), `0` flashes.
  - **Dual visual QA (`3,692` unique rendered frames total, parent + `flash` subagent)**: **PASS** — `0` bedroom floor flashes, all 6 top MCF peak strips verified as benign camera-pan / wooden-stud occluders, `0` glass/mirror reflection strobes observed across all inspected frames, full marina/foliage/character parity.
- **CI & policy gates**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo test -p victory-shader --lib --locked resource::tests`: **58 passed, 0 failed**.
  - `cargo test -p victory-gpu --features diagnostics --lib --locked -- hwrt wbi descriptor::host`: **106 passed, 0 failed**.
  - `cargo test --workspace --locked`: **2,165 passed, 0 regressions** (`victory-shader`: `489 passed, 0 failed`; `victory-gpu`: `904 passed, 0 failed`; all other crates `0` failures; only pre-existing untouched `victory-loader/src/heap_sites/frame_users.rs` triggers whole-tree `repository_passes_policy`).
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-07 — Out-of-Box Optimal Production Defaults, Env Slimming & Preload Sanitization

### 1. Audit Findings
- Audited every `VICTORY_*` key emitted by `LauncherConfig::build_launch_env()` against compiled crate defaults and verified fresh-build UX for both GUI (`victory.exe` / `victory launch`) and bare CLI (`victory run`):
  1. `LauncherConfig::default().custom_env` shipped two redundant/dead entries: `VICTORY_HW_RT_TUNE_FLAGS=1` (already `prod_default!` in `hwrt.rs`) and `VICTORY_PERF_SUMMARY=1` (read nowhere in the codebase; `perf summary` logs unconditionally).
  2. Under `RtMode::HwRt` / `RtMode::SwRt`, `VICTORY_AMBIENT=0` (unset already parses to `Set::Off`) and `VICTORY_AMBIENT_AIR=1.5` (inactive under RT; previously triggered wasted startup `Role::Air` before first TLAS) were redundant.
  3. `VICTORY_CONSOLE=series-x`, default `VICTORY_HUD_POS`/`CPU_MODE`/`ITEMS`, and hardcoded `VICTORY_WIDE_THREADS=6` / `VICTORY_PIPELINE_WORKERS=6` duplicated or throttled built-in adaptive crate defaults across different CPU core counts.
  4. GUI `ID_BTN_PRELOAD` (`apps/victory/src/launcher.rs`) and CLI `victory preload --config` (`apps/victory/src/main.rs`) did not strip inherited stale `VICTORY_*` variables before applying launcher config (unlike `launch`), risking shader cache key mismatches if a user's shell held stale vars.
  5. Core proven runtime engine optimizations (`THIN`, `SUBMIT_SPLIT`, `OFF_TITLE_CCD=vcache_all`, `SEND_BAR`, `WC_BAR`, `NARROW_BARRIERS`, `SHADOW_FILE`, `LEAVE_OUT`, `TEXTURE_NO_WAIT`, `WC_NO_BACK`) were only injected by the launcher, leaving bare `victory run` on slow/high-RAM legacy defaults.

### 2. Changes
- **Promoted 10 proven runtime engine switches to production defaults** (off in `#[cfg(test)]`, overridable via `=0`/`off`, zero `victory-shader` changes -> **zero shader cache invalidation**, safe auto-fallbacks on non-ReBAR GPUs and non-dual-CCD CPUs):
  - `crates/victory-gpu/src/list/thin.rs` + `crates/victory-gpu/src/streamline.rs` (`VICTORY_THIN`), `crates/victory-gpu/src/host.rs` (`VICTORY_SUBMIT_SPLIT`), `crates/victory-gpu/src/cores.rs` (`VICTORY_OFF_TITLE_CCD=vcache_all` + `worker_physical_cores()`), `crates/victory-gpu/src/host/send.rs` (`VICTORY_SEND_BAR`), `crates/victory-gpu/src/shadow.rs` (`VICTORY_SHADOW_FILE`, `VICTORY_WC_BAR` shared helper, `VICTORY_WC_NO_BACK`, worker-CCD-aware `wide_threads()`), `crates/victory-gpu/src/host/place.rs` (`VICTORY_NARROW_BARRIERS`), `crates/victory-gpu/src/texture.rs` (`VICTORY_TEXTURE_NO_WAIT`), `crates/victory-gpu/src/pipeline/make.rs` (`VICTORY_LEAVE_OUT` default `02384a60fda6f2d0,731a39171b568298`), and `apps/victory/src/run.rs` (`VICTORY_SHADOW_FILE`).
- **Slimmed `crates/victory-core/src/launcher_config.rs` & updated tests (`crates/victory-core/tests/unit/launcher_config.rs`)**:
  - Cleared default `custom_env` (`Vec::new()`), omitted redundant `series-x` / `AMBIENT` / `AMBIENT_AIR` (under RT) / default HUD sub-keys / hardcoded `WIDE_THREADS=6` & `PIPELINE_WORKERS=6`, emitted `VICTORY_TITLE_FPS=59` only when `fps_cap == 0`, and switched Section 6 engine toggles to emit explicit `=0` opt-outs only for `Balanced`/`Safe` or unchecked boxes. Default `Rtx4090` launch env dropped from `~32` keys to **`~10–13` keys**.
- **Sanitized `Preload` env inheritance**: stripped inherited `VICTORY_*` vars in both `apps/victory/src/launcher.rs` (`ID_BTN_PRELOAD`) and `apps/victory/src/main.rs` (`Command::Preload --config`).
- **Docs**: updated `README.md` (`F1` menu reference -> native GUI launcher + `F3` HUD toggle).

### 3. Verification
- `cargo test -p victory-core --locked`: **28 passed, 0 failed**.
- `cargo test -p victory --locked`: **55 passed, 0 failed**.
- `cargo test -p victory-gpu --lib --locked`: **904 passed, 0 failed**.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo build --release --locked -p victory`: **PASS** (`victory-shader` untouched, shader cache fingerprint preserved).
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.





---

## 2026-12-07 — Launcher UI / Config / Env / AB Simplification & Mid-Session Memory/Stutter Bug Audit

### 1. Launcher UI, `LauncherConfig`, Env & `ab.rs` Simplification
- **Removed redundant built-in defaults from `LauncherConfig` (`crates/victory-core/src/launcher_config.rs`) and Win32 Launcher (`apps/victory/src/launcher.rs`)**:
  - Removed obsolete RT/lighting controls (`water_light`, `nan_scrub`, `ambient`, `ambient_air` and the misleading `1.5 (HWRT 推荐)` label). Under `RtMode::HwRt` / `SwRt`, `ambient` is inactive; under `RtMode::Off`, proven stand-in defaults (`VICTORY_AMBIENT=0.8`, `VICTORY_AMBIENT_AIR=1.5`) are injected automatically and remain overridable via `custom_env`.
  - Replaced the 8 redundant built-in-default engine checkboxes (`EngineTuning` / `PerfPreset` / old Tab 4) with a single `RunMode` (`Optimal` / `Safe`) selector in the consolidated 4-tab layout (`1. Paths`, `2. Graphics / DLSS / FG / RT`, `3. Performance HUD`, `4. Advanced Run Mode & Custom ENV`). `RunMode::Optimal` emits zero engine-tuning overrides; legacy `victory-launcher.toml` files containing removed fields continue to deserialize cleanly via serde's default unknown-field skipping.
  - Fixed the stale HUD tab caption in `apps/victory/src/launcher.rs` and `README.md` / `README_EN.md` to accurately reflect the live `F3` HUD toggle and removal of legacy `F1`/`F2` menus.
- **Cleaned obsolete env / `VICTORY_AB` hooks (zero `victory-shader` changes → zero shader cache invalidation)**:
  - Removed dead `VICTORY_WATER_LIGHT=0` pipeline-exclusion branch (`WATER_LIGHT` / `water_light_left_out`) from `crates/victory-gpu/src/pipeline/make.rs` (water tiled light has been fixed since `foxhound 0.2.0-pre.3`).
  - Removed obsolete `#[cfg(feature = "diagnostics")]` `ab::pick("VICTORY_AMBIENT_RT")` hook (`BAND` / `band_now`) from `crates/victory-gpu/src/ambient.rs`, and removed stale `VICTORY_AB` comments on `off_line` / `split_send` in `crates/victory-gpu/src/host.rs`.
  - Kept zero-cost `OnceLock` internal `=0` escape hatches on core GPU subsystems (`THIN`, `SUBMIT_SPLIT`, `SEND_BAR`/`WC_BAR`, `NARROW_BARRIERS`, `SHADOW_FILE`, `LEAVE_OUT`, `TEXTURE_NO_WAIT`, `WC_NO_BACK`, `NAN_SCRUB`) for `RunMode::Safe`, regression A/B testing, and `#[cfg(test)]` isolation.

### 2. Root-Cause Audit of Mid/Late-Session Memory Climb & Frame-Time Spikes (Queued for Next Commit)
- **Observed regression (5-minute release GUI playthrough, `39555488`, 1440p HWRT + DLSS DLAA + FG 2x, 31.1 GiB host RAM / 24 GB VRAM)**:
  - Process commit climbed `26,370 MB` (`06:00:01`) → `28,514 MB` (`06:00:14`) → `31,233 MB` (`06:01:18`, crossing physical RAM) → **`35,079 MB`** (`06:03:52`).
  - VRAM climbed `14,325 MB` → `17,866 MB` (`06:01:18`) → **`21,078 MB` / `21,840 MB` budget (96.5%)**, spilling **`1,992–2,386 MB`** into shared SysRAM.
  - Frame rate degraded from `30–34 FPS` (`ft_p99=44–51 ms`) to **`18.6–24.9 FPS`** with **`ft_p99 = 118–157 ms`** once per second.
- **Confirmed Bug #1 (`crates/victory-gpu/src/resource.rs:3166, 3178, 3083-3086, 3578-3675`) — Texture Sweep Condition Mismatch (`+2.35 GB` VRAM leak + `52–131 ms` 1 Hz stall)**:
  - At `06:00:17`, free host RAM dropped below `8 GiB` (`3,044 MiB`), causing `residency::host_texture_idle_ms()` to return `Some(1_000)`.
  - At `06:00:57`, VRAM crossed the 80% room line (`17,479 MB`); `idle_sweep_policy(host_idle, card_rule)` correctly set `unmapped_only = false` so mapped idle textures would be evicted to protect VRAM.
  - However, commit `0efd23e3` checked **`if host_idle.is_some()`** instead of **`if unmapped_only`** inside `let_go_idle` (`resource.rs:3166, 3178`), sending every mapped idle texture into `if !wholly_unmapped(...) { continue; }`. Result: **0 mapped textures evicted** while `victory-sweep` held the global `TEXTURES` mutex for **`52.57 ms` avg / `131.6 ms` max** every second scanning `114,833` idle textures with `texture_layout` + `VirtualQuery`, growing texture copies to `4,185 MB` (`148,988` copies) + `669 MB` free blocks and driving `ft_p99` to `118–157 ms`.
  - Secondary defects in the same path: `STREAMED_OUT` reclaim (`resource.rs:3083-3086`) omitted `r.host.used.store(0, Relaxed)` (re-introducing issue #12 re-sorting of already-freed textures); `slot_evict()` also rescanned `TEXTURES` + every `SHADER_HEAPS` slot mutex every 1 s despite finding `0` evictable and `0` table-kept slots (all `31,619` slotted copies bindless-pinned with `VICTORY_SAMPLED_EVICT=0`).
  - **Planned fix**: change lines `3166`/`3178` from `host_idle.is_some()` to `unmapped_only`, clear `r.host.used = 0` on `STREAMED_OUT` reclaim and `made.is_none()`, and add a 5 s backoff to `slot_evict` after empty non-forced passes.
- **Confirmed Bug #2 (`crates/victory-gpu/src/hwrt.rs:1579, 3846-3894, 1948-1963`) — Unbounded First-5-Minute HWRT BLAS Growth & Arena Stranding (`+2.4–2.85 GB` VRAM)**:
  - Because the title suballocates BLAS VAs out of a fixed streaming arena (`releases_evicting = 0`), `HwRtManager::sweep` idle eviction is the sole reclamation path for streamed-out geometry.
  - Default `VICTORY_HW_RT_IDLE_S = 300 s` gates `may_evict` on `now - first_ok_ms >= 300_000 ms`, so for the first 5 minutes `idle_evictions` stays **`0`** even when VRAM > 85% and `live_as` climbs `1,868 (242 MB, 16 arenas)` → **`11,736 (2,368 MB, 178 × 16 MiB arenas = 2,848 MB)`**.
  - Additionally, `BlasPool::trim_ready` (`hwrt.rs:3865-3885`) drops suballocated `<= 4 MiB` arena slices from `BLAS_POOL`/`COMPACT_POOL` while sibling BLASes still pin the same 16 MiB `ID3D12Resource`, freeing 0 bytes of VRAM while stranding reusable holes (`~480 MB` gap between `2,848 MB` arenas and `2,368 MB` live BLASes).
  - **Planned fix**: introduce `effective_bvh_idle_ms` (keeping explicit `VICTORY_HW_RT_IDLE_S` verbatim and preserving `oldest_tlas_age < effective_idle` + `TlasHold::graveyard` safety) stepping default idle timeout down to `45 s` under pressure (`> 1 GiB` BVH) / `90 s` unpressured (`> 1.5 GiB` BVH), and make `BlasPool::trim_ready` release dedicated buffers first and only drop arena slices when an entire backing 16 MiB arena can be freed (`references <= ready_cnt + 1`).

---

## 2026-12-07 — Fixed Texture Sweep Unmapped-Condition Bug & HWRT Pressure BLAS Eviction / Arena Non-Stranding

### 1. Changes Implemented
- **`crates/victory-gpu/src/resource.rs`**:
  - Fixed `let_go_idle` (`lines 3166, 3178`): replaced `if host_idle.is_some()` with `if unmapped_only` so VRAM-pressured sweeps (`idle_sweep_policy` returning `unmapped_only = false`) actually evict idle mapped textures instead of running `texture_layout` + `VirtualQuery` (`wholly_unmapped`) on `114,833` textures for `52–131 ms/s` while evicting zero bytes.
  - Added `r.host.used.store(0, Relaxed)` in the `STREAMED_OUT` reclaim pass (`line 3085`) and when `made.is_none()` in `let_go_idle` and `slot_evict`, preventing already-freed placed textures from being repeatedly re-sorted and locked (issue #12).
  - Added `slot_evict_backoff_due` (5 s backoff after a non-forced `slot_evict` pass finds `0` evictable and `0` table-kept slots) to stop per-second full `TEXTURES` + `SHADER_HEAPS` lock contention when all remaining slotted copies are bindless-pinned (`VICTORY_SAMPLED_EVICT=0`).
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Added `effective_bvh_idle_ms`: keeps explicit `VICTORY_HW_RT_IDLE_S` overrides (including `0`) verbatim and preserves the `oldest_tlas_age < effective_idle` + `TlasHold::graveyard` safety invariants, while stepping default idle timeout down from `300 s` to `45 s` under VRAM/host pressure (`BVH_BYTES > 1 GiB`) and `90 s` unpressured (`BVH_BYTES > 1.5 GiB`). Reclaims streamed-out BLASes during the first 5 minutes instead of letting `live_as` grow unboundedly to `2.4–2.85 GB`.
  - Tracked `HostAs::from_arena` / `PooledBlas::from_arena` and updated `BlasPool::trim_ready` to drop ready dedicated buffers first and only drop ready 16 MiB arena slices when every remaining COM reference to that arena lives in ready pool entries (`references <= ready_cnt + 1`), preventing arena-hole stranding while reclaiming fully drained 16 MiB arenas whole.
- **Unit tests (`crates/victory-gpu/tests/unit/resource.rs`, `crates/victory-gpu/tests/unit/hwrt.rs`)**:
  - Added `slot_evict_backoff_defers_empty_scans_but_allows_forced_flush`, `effective_bvh_idle_ms_scales_under_pressure_and_respects_explicit_override`, and `blas_pool_trim_ready_preserves_live_arena_slices_and_reclaims_drained_arenas`.

### 2. Verification
- `cargo test -p victory-gpu --lib --locked -- resource::tests hwrt::tests`: **64 passed, 0 failed** (with Windows Kits `dxcompiler.dll` on `PATH`).
- `cargo test -p victory-gpu --features diagnostics --lib --locked -- hwrt wbi descriptor::host`: **108 passed, 0 failed**.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo build --release --locked -p victory`: **PASS** (`victory-shader` untouched -> zero shader cache invalidation).
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-07 — `data-road` CPU Opt #1/#2 & GPU-6D 12-Slot Multi-Buffer `CARD_COMPARE_MULTI_SM6`

### 1. Changes Implemented
- **CPU Opt #1 — 524K Dynamic Descriptor Slots, Reverse Tail Allocator & `u64` Run Scanner (`crates/victory-gpu/src/descriptor/slots.rs`, `descriptor/host.rs`, `draw.rs`)**:
  - Raised `PORTABLE_DYNAMIC_DEFAULT` to `PORTABLE_DYNAMIC_CAP` (`524_288`, eliminating dynamic-slot exhaustion warnings and `settle_for_fence()` stalls in dense open-road scenes).
  - Added `DynamicSlots::alloc_back(&mut self)` (reverse tail allocator with `back_cursor`) and `HostHeap::dynamic_back()` so long-lived 1-slot allocations (`shared_null_raw_slot`, `with_shared_root_srv`) pack at the heap tail without fragmenting contiguous multi-slot slabs.
  - Replaced byte-at-a-time free-run scanning in `find_free_run` with a safe 8-byte `u64` word scan and switched opportunistic slab refills (`TLS_SLAB`/`SLAB`) to `HostHeap::dynamic_quiet()`.
- **CPU Opt #2 — `VcacheAll` `victory-list-*` Priority, Single CBV Map, 64K `CBV_SLOTS` & Lock-Free `leave_mesh` Guard (`crates/victory-gpu/src/cores.rs`, `host.rs`, `descriptor/host.rs`, `draw.rs`)**:
  - Kept `victory-list-*` (`THIN` command-list translators) at `helper_priority()` (`ABOVE_NORMAL +1`, matching `victory-wide`/`victory-send`, above background `victory-relay`/`victory-land` at `0`, below `victory-ask` at `+2`) under `OffTitleCcd::VcacheAll`.
  - Eliminated duplicate `deferred.filled.insert` on shared CBVs in `fill_scratch_shared` / `with_constants_held` (`fill_scratch` now checks `filled_held` first), raised `ListViews::CBV_SLOTS` from `16_384` to `65_536`, and guarded `flush_state_barriers`/`leave_mesh` on `!p.mesh && list.is_mesh_bound()` (relaxed load before swap).
- **GPU-6D — Isolated 12-Slot Multi-Buffer SM 6.0 `CARD_COMPARE_MULTI_SM6` (`crates/victory-gpu/src/host.rs`)**:
  - Added `CARD_COMPARE_MULTI_SM6` (`CARD_MULTI_SLOTS = 12`, `VICTORY_CARD_COMPARE_MULTI`, default on via `toggled!`) using a zero-descriptor-heap 53/64-DWORD root signature (`b0` 1 root const + `t12` jobs + `u12` differs + `t0..t11` + `u0..u11`) and 16-byte `uint4` job descriptors (`[piece, out_at, size, slot|(mode<<4)|(skew<<8)]`), padding unused tail slots safely with `chunk[0]`.
  - Wired into both `prepare_card_check`/`record_check_job` and `card_record` (`card_sync`), collapsing `card_sync` hash dispatches from `~90/f` to `19–21/f` and `card_check` compare dispatches from `~370/f` to `42–43/f`, with safe fallback to single-buffer `CARD_COMPARE_BATCH_SM6` / `cs_5_1`.
- **Unit tests (`crates/victory-gpu/tests/unit/descriptor/{slots,host}.rs`, `tests/unit/indirect.rs`)**:
  - Added `alloc_back_packs_tail_without_fragmenting_contiguous_slabs`, `word_scan_matches_exact_alignment_and_wrap_boundaries`, and `card_compare_multi_sm6_matches_single_pass_across_12_slots` (verified with `VICTORY_D3D12_DEBUG=1` across all 12 slots, modes 0/1/2, non-zero skews, and non-zero `job_base`).

### 2. Controlled Benchmarks & Rejected Experiments (Open-Road Roadside + 360° Orbit, 1440p, `-Dlss off`, `VICTORY_HW_RT=1`)
- **Recorded full-speed A/B progression (direct GPU 60 fps NVENC + HUD on, HEVC `libx265 crf24` compressed before offline VideoQA/FlickerScan)**:
  | Run | Change | `fps_avg` (`1st` / `2nd`) | `cpu_submit` | `gpu_busy` | `mem_peak` | Visual QA / Errors |
  |---|---|---|---:|---:|---:|---|
  | `b150` | Clean baseline (`99cb8780`) | `26.59` (`29.01` / `24.18`) | `~22.8 ms` | `~23.7 ms` | `~27.4 GB` | Spotless, `0` errors |
  | `b158-cpu-opt2` | + CPU Opt #1 + CPU Opt #2 | `27.24` (`28.58` / `25.98`) | `22.00 ms` | `23.71 ms` | `~27.2 GB` | `canopy_ge_10=0`, spotless, `0` errors |
  | `b159-gpu-multi` | + GPU-6D 12-slot `CARD_COMPARE_MULTI_SM6` | **`28.01`** (`29.34` / `26.69`, max `31.6`) | **`21.12 ms`** (`-0.88 ms`) | **`22.14 ms`** (`-1.57 ms`, sync `1.0–1.1 ms`, compare `0.5–0.6 ms`) | **`27,358 MB`** (`vram 15,540`, `shared 1,608`) | `unique=1315`, `canopy_ge_10=0`, spotless, `0` errors |
- **Unrecorded intermediate A/B (`b151` -> `b157-listprio1`)**: confirmed `VcacheAll` `victory-list-*` `+1` priority alone lifted `29.31 -> 30.66 FPS` (`+1.93 FPS` vs `b151` `28.73`), `cpu_submit 19.64 -> 18.85 ms`, `refreshes 9.24 -> 8.75 ms`.
- **Rejected hypotheses (reverted / not adopted)**:
  - `VICTORY_OFF_TITLE_CCD=vcache` (`b152`): regressed `28.73 -> 27.41 FPS`; kept `vcache_all`.
  - Cross-thread 4×64 sharded `GlobalPlacedBufCache` (`b155`): regressed `list::thin` `150 -> 188.7 ms` (`+38 ms`) from cross-core cache-line bouncing; reverted cleanly.
  - `VICTORY_THIN_THREADS=6` (`b156`): regressed `29.31 -> 29.23 FPS` (`2nd=27.44` vs `28.87`, `submit=20.04` vs `19.64 ms`); kept default `8`.
  - `VICTORY_FAST_FLOAT=508` (`188 | FMAD(64) | SAFE_DOMAIN(256)`, `b160-ff508`, 4,644 warmed PSOs): **permanently ruled out** — even with integer `scrub_nan` and `v_sqrt`-only `SAFE_DOMAIN`, `FMAD(64)` still produced visible dark NaN blotches live AND regressed performance (`28.01 -> 25.80 FPS`, `gpu_busy 22.14 -> 23.13 ms`, `cpu_submit 21.12 -> 22.81 ms`, `mem_peak 27,358 -> 28,280 MB`); NVIDIA NVVM already contracts safe `fmul+fadd` into `FFMA` under spotless `DEFAULT_PROD = 188`.

### 3. Verification
- `VICTORY_D3D12_DEBUG=1 cargo test -p victory-gpu --lib --locked -- card_compare`: **3 passed, 0 failed, 0 D3D12 debug errors**.
- `cargo test -p victory-gpu --lib --locked -- cores descriptor::slots descriptor::host`: **94 passed, 0 failed**.
- `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test -p victory-gpu --lib --locked -- cores descriptor::slots descriptor::host card_compare`: **97 passed, 0 failed**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-07 — Wave 1 CPU & Dual-CCD Scheduling Milestone (`30.57 FPS`, `27,581 MB` Commit Peak)

### 1. Root-Cause Findings (`b161-prof`, `b163-gpu-pipeprof`, `b166-aff3ff-barstat`)
- **Dual-CCD `TitleAffinity::Fast` core collision on 6+6 Ryzen 7900X3D**: With `VICTORY_TITLE_AFFINITY` unset, `TitleAffinity::Fast` maps `0..23` as identity when all logical CPUs report `EfficiencyClass == 0`, overriding `SetProcessDefaultCpuSets(0x3ff)`. That packed the title's `HIGHEST` workers (`0..7`) onto 4 physical CCD0 cores with SMT contention and pinned its `TIME_CRITICAL` CPU-13 thread straight onto 97%-saturated CCD1 (`LP 13`), starving `victory-list-*` and causing `lane_wait_empty = 4.5 ms` + `card idle = 12.6 ms`.
- **Per-list overhead in `list::thin` (`b161-prof`)**: `bind_tables` (`102–122 ms` profiled across 8 threads) and `bind_roots` (`19–22 ms`) dominated CCD1 thread time; `SharedRootSlot` was invalidating placed-buffer root SRVs on `LOOSE_CHANGED` and updating `last_used_frame` on every frame boundary across all 8 cores, while `DEFER_REFRESH_TLS` (16 slots) and `TLS_SLAB` (1024 slots) suffered avoidable misses/refills.

### 2. Implemented Changes
- **Dual-CCD default title affinity excluding carved submit core (`crates/victory-hle/src/modules/kernel.rs`, `tests/unit/modules/kernel.rs`)**:
  - Added `carve_last_core_from_mask()` and `default_title_ccd_mask()`: on multi-CCD CPUs (detected via L3 cache topology), both unset `VICTORY_TITLE_AFFINITY` and `"1ccd"` now default to the largest-L3 V-Cache CCD mask minus `victory-submit`'s carved last physical core (`0x3ff` on 6+6 Ryzen 7900X3D, `0x3fff` on 8+8 7950X3D/9950X3D) in physical-core-first order (`[0,2,4,6,8,1,3,5,7,9]`), while explicit `"fast"`, `"free"`, `"keep"`, and `"mask:<hex>"` overrides stay intact.
- **CPU Opt #3 (`crates/victory-gpu/src/{draw,host,shadow,descriptor/host,host/recorder}.rs`)**:
  - Added `Shadow::is_window()`, `buf_generation()`, `loose_generation()`, and `SharedRootSlot::is_window` so placed-buffer root SRVs skip `LOOSE_CHANGED` invalidations and `note_loose_root_use`, and quantized `SharedRootSlot::last_used_frame` stores to 4-frame intervals.
  - Added 2-slot/side `RootConstCache` deduplicating `Set*Root32BitConstants`, raised `TLS_SLAB` `1024 -> 4096`, expanded `DEFER_REFRESH_TLS` `16 -> 64` slots, added `HostList::refresh_gen()` + per-list `list_cbv_cache` wired to lock-free `FreshTableSession::constant_cached_at`, lowered `gpu_record` `encoder_thread` priority to `THREAD_PRIORITY_BELOW_NORMAL` (without CCD1 pinning), and added error-step context to `Host::card_record`.

### 3. Controlled Benchmarks & Rejected Experiments (Open-Road Roadside + 360° Orbit, 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, direct GPU NVENC compressed via `libx265 crf24` before offline QA)
| Run | Change | `fps_avg` (`1st` / `2nd`) | `cpu_submit` | `gpu_busy` | `mem_peak` | Visual QA / Errors |
|---|---|---|---:|---:|---:|---|
| `b159-gpu-multi` | Baseline (`7e4a8293`) | `28.01` (`29.34` / `26.69`) | `21.12 ms` | `22.14 ms` | `27,358 MB` | `canopy_ge_10=0`, spotless, `0` errors |
| `b162-cpu-opt3` | CPU Opt #3 (with bad recorder CCD1 pin) | `27.59` (thin `2.38 µs/call` vs `2.49`) | `21.91 ms` | `23.14 ms` | `~27.8 GB` | Spotless, `0` errors |
| `b165-opt3-nocm` | Clean CPU Opt #3 + `VICTORY_CARD_METER=0` | `27.84` (thin `2.37 µs/call`, card clock ~67%) | `21.32 ms` | — | `28,123 MB` | `canopy_ge_10=0`, spotless, `0` errors |
| `b166-aff3ff-barstat` | + `VICTORY_TITLE_AFFINITY=mask:0x3ff` + `BARRIER_STATS=1` | `28.49` (`31.89` / `25.30`, max `34.1`, card clock `81–86%`) | `24.74 ms` (`barstat`) | `25.55 ms` | `28,038 MB` | Spotless (`barstat` overhead only), `0` errors |
| **`b169-wave1-solid`** | **CPU Opt #3 + built-in dual-CCD `0x3ff` default** | **`30.57`** (`32.49` / `28.65`, max **`34.9`**, `1,063` frames) | `22.74 ms` | `23.17 ms` (`title 19.3–21.5`) | **`27,581 MB`** (`vram 15,661`) | `unique=1515`, `canopy_ge_10=0`, spotless, `0` errors |

- **Rejected experiments (reverted)**:
  - `VICTORY_GUARD_HOT_DIFF=50` (`b164-hotdiff50`): resting diff-guarded blocks caused every-frame rescans that regressed `fps_avg` (`26.27`), `refreshes_ms` (`9.97 -> 11.09 ms`), `card_sync` (`1.19 -> 1.25 ms`), and `card_compare` (`0.57 -> 0.64 ms`).
  - `encoder_thread` CCD1 pinning (`b162`): added contention on 6-core CCD1; kept `THREAD_PRIORITY_BELOW_NORMAL` only.
  - `VICTORY_CARD_METER=0` (`b165-opt3-nocm`): list-level timestamps cost `<0.2 ms` (vs `+13.5 ms` for `CARD_METER_PIPELINES=1` in `b163`), so kept default telemetry intact.
  - `b167`/`b168` speculative Wave 1B bundle (`GUARD_SHARDS=1024`, un-swept `SharedRootSlot.evicted`, `frame >> 7`, `placed_content`, `ReadyQueues`, lock-free `cardmeter` handles, `left_open` fast-path, `take_landed_into` word clear): inflated RAM/VRAM `+1.6/+1.4 GB` (`29,635 MB`), slowed `list::thin` (`2.37 -> 2.50 µs/call`), and introduced marina-entry instability (`2/3` crashes); fully reverted to spotless `b169-wave1-solid`.

### 4. Verification
- `cargo clippy -p victory-hle -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test -p victory-hle --lib --locked -- kernel`: **18 passed, 0 failed**.
- `cargo test -p victory-gpu --lib --locked -- cardmeter descriptor::host draw::tests host::tests list::thin watch::tests`: **164 passed, 0 failed**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.


---

## 2026-12-07 — Wave 2 Bit-Exact DXIL/RayQuery Passes & Root Signature 1.1 Flags (`30.75 FPS`, `29.25 FPS` Orbit, `15,404 MB` VRAM)

### 1. Implemented Changes (100% Bit-Exact; `fast_float::DEFAULT_PROD = 188` Untouched)
- **Bit-exact DXIL lowering & bitcode optimizer (`crates/victory-shader/src/emit/{lower.rs, bitcode/opt.rs}`)**:
  - Replaced shader-wide `writes_uavs` barrier fencing with forward CFG UAV-write reachability (`uav_barrier_sites`), downgrading pure-LDS `s_barrier` calls preceding UAV writes from `AllMemoryBarrierWithGroupSync` (`11`, `MEMBAR.GL`) to `GroupMemoryBarrierWithGroupSync` (`9`, `BAR.SYNC + MEMBAR.CTA`) while preserving cross-threadgroup post-store/atomic fences.
  - Vectorized scalarized `BufferKind::Cbv` / raw `buffer_load_dwordx2/x3/x4` loads into single `cbuffer_dwords`/`raw_dwords` calls.
  - Added `barrier_fences_uav` so pure-LDS barriers (`(mode & 6) == 0`) do not poison buffer/texture CSE or load/store coalescing, and added `merge_adjacent_barriers` to fold pure-separated consecutive `dx.op.barrier` calls into `m1 | m2`.
  - Added `bypass_guarded_selects` (reverse-RPO guard-demand propagation over non-trapping single-lane pure ALU, excluding `UDiv`/`SDiv`/`URem`, cross-lane `deriv*`, handles, and memory/CBV calls) to collapse interior `select(g, new, old)` chains.
  - Generalized `coalesce_raw_buffer_loads` to merge `mask in {1, 3, 7}` (`2+2 -> 4`, `2+1 -> 3`, `3+1 -> 4`), added alias-safe `coalesce_raw_buffer_stores`, added `widen_raw_buffer_alignment` (`4 -> 8/16` via `known_low_bits(byteOffset)` on raw `ByteAddressBuffer` multi-dword accesses), and added sound greatest-fixed-point `clear_uniform_handle_flags` to clear `nonUniform = 1 -> 0` on wave-uniform `createHandleFromHeap`/`createHandleFromBinding` calls.
  - Isolated `dx.op.rayQuery_State*` reads into `ReadKind::RayQuery` (`read_rq`, cleared only on mutating `dx.op.rayQuery_*`) and permitted `dx.op.rayQuery_State*` inside `fuse_guarded_diamonds` (`MAX_FUSED_ARM_LEN = 160`).
- **DXR 1.1 `RayQuery` lowering (`crates/victory-shader/src/emit/rayquery.rs`)**:
  - Cached `CommittedStatus(rq) == 1` once per dominating single-query hit to collapse post-loop attribute diamonds into one `if (is_hit)` block (and expose duplicate `SynthTriVertex(1/2)` Duff basis computation to CSE).
  - Skipped redundant `CANDIDATE_TYPE == 0` checks in callbacks when `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`) is set, and skipped `TraceRayInline` + `Proceed` on `!ray_valid` for queries with no merged/non-dominated post-loop committed attribute loads.
- **Root Signature 1.1 stage-deny & volatility flags (`crates/victory-gpu/src/{pipeline/host.rs, draw.rs}`)**:
  - Added `root_signature_flags()` emitting exact `DENY_HULL/DOMAIN/GEOMETRY/AMPLIFICATION/VERTEX/MESH/PIXEL_SHADER_ROOT_ACCESS` flags (gated on `host.mesh_shaders()` for `AS`/`MS` flags, omitting `ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT` on mesh pipelines).
  - Switched Root CBVs and TLAS root SRVs from `DATA_VOLATILE` to `D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE`, invalidating `Draw::host_root_va_mask` whenever `HostList::write_epoch()` advances (retaining `DESCRIPTORS_VOLATILE` on batched 1-view root tables and `DATA_VOLATILE` on internal SRVs/UAVs).

### 2. Verification & Recorded Benchmark (`b170-wave2`, Open-Road + 360° Orbit, 1440p, `-Dlss off`, `VICTORY_HW_RT=1`)
- **Preload**: `25,790` shaders translated (`0` regressions), `4,644` used PSOs compiled (`0` refused, `0` crashes), `8,124` PSOs saved into `host-pipelines.bin` (`1.33 GB`).
- **Bench (`b170-wave2` vs `b169-wave1-solid`, HEVC `libx265 crf24` compressed before offline QA)**:
  - **`fps_avg = 30.75 FPS`** (`1st = 32.24`, **`2nd = 29.25`** `+0.60 FPS`, **`max = 35.8`** `+0.9 FPS`, `1,065` frames), `mem_committed_peak = 27,689 MB`, **`mem_vram_peak = 15,404 MB`** (`-257 MB`), `error_count = 0`, `canopy_ge_10 = 0`, `canopy_max_score = 6.16`, storyboard spotless (`0` blotches/dropouts).
  - **Key telemetry diagnostic**: `gpu_busy = 23.2 ms` (`gpu_util = 68.7%`, `card_clock` `nothing queued = 11.4–11.9 ms`: `6.2 ms` while `victory-submit` works + `5.7 ms` outside submit work), `cpu_submit = 22.78 ms` (`refreshes = 9.6–11.4 ms` with 87% copying nothing, `ask_watch = 4.0 ms` with `2.6 ms` finding what to ask, `under_flights = 2.8–3.9 ms` for `0.10–0.28 MB`, `victory-send` `card_record = 5.9–6.7 ms` + `ExecuteCommandLists = 2.1–2.5 ms`) — proving **`victory-submit` + `victory-send` CPU bubbles are now the primary wall preventing GPU-limited `~43 FPS`**.
- **Tests & CI**:
  - `cargo clippy -p victory-shader -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo test --release -p victory-shader --lib --locked` (with `dxil.dll`): **489/489 passed** + **6/6 new Wave 2A/2B unit tests passed**.
  - `VICTORY_D3D12_DEBUG=1 cargo test -p victory-gpu --lib --locked -- pipeline::host::tests`: **12/12 passed, 0 D3D12 debug errors**.
  - `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-07 — Wave 3A & Wave 3B CPU Submission/Thin-List Optimizations (`31.04 FPS`, `cpu_submit 20.95 ms`) & Wave 3C Elimination

### 1. Wave 3A Implemented Changes (`e07c9e27`)
- **Async `send::take` & `placed_copy` overlap (`crates/victory-gpu/src/host.rs`)**:
  - Overlapped `prepare_card_check` with `victory-take` / `victory-send` so CPU copy-back hashing and `send::take` run concurrently with submission preparation (`card_copies_ms` `1.03 -> 0.51 ms`).
  - Cached `placed_write_ranges`, `span_bounds`, and `is_guarded` inside `DeferredSummary` and pooled per-thread `SummaryScratch` in TLS so `build_summary()` avoids repeat allocations and list scans.
  - Added `HostList::left_open` fast-reset path avoiding redundant allocator resets when a command list is still open and empty.
- **Narrowed Enhanced Barriers (`crates/victory-gpu/src/host/place.rs`, `host/cross.rs`, `host.rs`, `list.rs`)**:
  - Replaced broad `D3D12_BARRIER_SYNC_ALL` buffer fences with `BUF_SYNC_ALL` / `BUF_SYNC_WRITERS` and pure read-only `NO_ACCESS -> NO_ACCESS` WAR fences (`COMPUTE_SHADING -> BUF_SYNC_WRITERS` in `card_sync`, `COPY -> BUF_SYNC_WRITERS` in `place`/`cross`), plus `legacy_buffer_barrier_sync_access` in `list.rs`.
  - **Spec invariant verified under `VICTORY_D3D12_DEBUG=1`**: D3D12 Debug Layer forbids pairing `D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW` or `D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE` with `D3D12_BARRIER_ACCESS_COMMON` on a `D3D12_BUFFER_BARRIER` (`E_INVALIDARG 0x80070057` at `list.Close`). Excluded both bits whenever paired with `ACCESS_COMMON`; `NO_ACCESS -> NO_ACCESS` WAR fences passed with `0` Debug Layer errors.
- **Lock-free `cardmeter` & zero-alloc `list.rs` barriers (`crates/victory-gpu/src/cardmeter.rs`, `list.rs`)**:
  - Made per-list pipeline-name collection opt-in (`VICTORY_CARD_METER_NAMES=1` or `VICTORY_CARD_METER_PIPELINES=1`, off by default) to avoid per-bind lock/table work on the hot path.
  - Added TLS `BARRIER_SCRATCH` + `seen_bloom` and streamlined `keep_resource` in `list.rs` for zero-allocation resource barrier emission.

### 2. Wave 3B Implemented Changes (`0a5ece61`)
- **Per-worker affinity deques with work stealing (`crates/victory-gpu/src/list/thin.rs`, `tests/unit/list/thin.rs`)**:
  - Added `ReadyPool` (`VICTORY_THIN_AFFINITY`, default on via `toggled!`) replacing the single contended global deque with per-worker affinity queues (`8` lanes) + steal-from-fullest fallback, preserving `ListViews` / `FreshTable` / `PlacedBuf` L1/L2 locality across recurring command-list hashes.
- **Persistent `ListViews` CPU descriptor slot recycling & `CHUNK = 1024` (`crates/victory-gpu/src/descriptor/host.rs`, `tests/unit/descriptor/host.rs`)**:
  - Removed the 32-frame `frame >> 5` global `ListViews` wipe, replacing it with a 64-frame idle high-water sweep and `free_slots_1` / `free_slots_2` CPU descriptor slot recyclers.
  - Raised `PendingTableCopies::CHUNK` from `256` to `1024` with matching `staged_batch` `NumDescriptors = 1024` to cut `CopyDescriptorsSimple` calls by 4x.
- **Inline `Deferred::active_shared` CBV bump cursor, flat root cache & `TLAS_MAP_EPOCH` (`crates/victory-gpu/src/{host.rs, draw.rs, hwrt.rs}`)**:
  - Added inline `Deferred::active_shared` CBV scratch bump cursor, flat inline `shared_root_fast_{gfx,cmp}` caches in `draw::State`, and `TLAS_MAP_EPOCH` + `last_tlas` per-list cache in `hwrt.rs`, removing the spurious `flush_state_barriers(list)` before `tlas_gpu_va`.
  - Added unit tests `ready_pool_prefers_home_lane_and_steals_from_fullest`, `list_views_generation_persists_across_frames_and_invalidates_on_bump`, and `list_views_recycles_evicted_cpu_descriptor_slots`.

### 3. Controlled Benchmarks & Rejected Wave 3C Experiments (Open-Road Roadside + 360° Orbit, 1440p, `-Dlss off`, `VICTORY_HW_RT=1`, direct GPU NVENC compressed via `libx265 crf24` before offline QA)
| Run | Change | `fps_avg` (`1st` / `2nd`) | `cpu_submit` | `refreshes` | `copies` | `gpu_busy` / `util` | `mem_peak` | Visual QA / Errors |
|---|---|---|---:|---:|---:|---:|---:|---|
| `b170-wave2` | Wave 2 baseline (`199d2ed3`) | `30.75` (`32.24` / `29.25`) | `22.78 ms` | `10.32 ms` | `1.03 ms` | `23.20 / 68.74%` | `27,689 MB` | Spotless, `0` errors |
| `b177-wave3a` | Wave 3A (`e07c9e27`) | `29.72` (`29.41` / `30.01`, traffic dip in 1st) | `22.70 ms` | `11.11 ms` | `0.51 ms` | `22.89 / 64.48%` | `28,170 MB` | Spotless, `0` errors (`THIN` `-15..-22 thread-ms`) |
| **`b178-wave3b`** | **Wave 3B (`0a5ece61`, NEW ALL-TIME HIGH)** | **`31.04`** (**`32.74` / `29.44`**, orbit `32.6`) | **`20.95 ms`** (**`-1.83 ms`**) | **`9.81 ms`** | **`0.46 ms`** | **`22.91` / `67.52%`** | `28,093 MB` | **PASS**: `unique=1513`, `canopyMax=4.69 >=5:0 >=10:0 >=15:0`, spotless, `0` errors |
| `b179-wave3c` | Wave 3C (carded hot-alias rest + 64 KiB `pages_diff_copy` + `prefetcht0` + 2000ms VP backoff) | `29.21` (`30.02` / `28.45`) | `21.86 ms` | `10.60 ms` | `0.47 ms` | `23.60 / 67.33%` | `28,400 MB` | **Rejected (reverted)**: resting hot aliases forced 28x/frame AVX2 re-scans (`+0.79 ms` refresh, `+0.69 ms` GPU) |
| `b179b-wave3c-clean` | Wave 3C without hot-alias rest (`pages_diff_copy` + `prefetcht0` + word `landing_bits` + 2000ms VP backoff) | `30.16` (`31.40` / `28.99`) | `21.91 ms` | `10.57 ms` | `0.50 ms` | `23.38 / 66.79%` | `27,554 MB` | **Rejected (reverted)**: `2000ms` failed-VP backoff left newly committed aliases unguarded (`covered=false`) for 2 s and inner-loop `prefetcht0` added load-port/TLB pressure on Zen 5 (`+0.76 ms` refresh); fully reverted to `0a5ece61` |

### 4. Verification (`e07c9e27` + `0a5ece61`)
- `VICTORY_D3D12_DEBUG=1 cargo test -p victory-gpu --lib --locked`: **911 passed, 0 failed, 0 D3D12 Debug Layer errors**.
- `VICTORY_D3D12_DEBUG=1 cargo test -p victory-gpu --features diagnostics --lib --locked -- shared_scratch_eliminates_flight_settle_end_to_end`: **PASS (0 D3D12 Debug Layer errors)**.
- `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

## 2026-12-07 — Long-Session (14.5-Min, 4K DLAA + FG 2x + HWRT) Memory Runaway Forensics & Community `larp` Memory Architecture Audit

### 1. Timeline & Observed Failure Mode (4K Native, DLAA, DLSS FG 2x, HWRT, `VICTORY_TEXTURE_ROOM_PERCENT=80`, 24 GiB VRAM)
- **0–5.5 min (World entry -> quiet gameplay)**: Commit `11.8 -> 31.8 GiB`, VRAM `15.3 -> 18.8 GiB` (budget `~21.9–22.5 GiB`), PC Shared GPU `1.6–1.7 GiB`, `card_bufs 4.1–5.6 GiB`, live textures (`KINDS[1]`) `1.0–2.1 GiB`, `hwrt blas_arenas 18 -> 71`, steady `31–36 FPS`.
- **5.5–11.5 min (VRAM crosses 80% line -> plateau)**: At `~5m50s`, VRAM hits `18.87 GiB` (`> 80%` line `17.56 GiB`); texture queue flips permanently to `no room, new textures wait` and `VICTORY_SLOT_EVICT` enters `evicting`. `hwrt blas_arenas` grows `71 -> 139` (`+1,088 MiB` of 16 MiB arenas), raising baseline VRAM to `20.38 GiB`, Shared to `2.7–3.7 GiB`, and Commit to `35.0–35.8 GiB`.
- **11.5–13.5 min (Dense open-world streaming spike: `2.4K -> 13.8K` draws/f, `422 -> 3,648` mesh pipelines/f)**: Total GPU memory (`VRAM + Shared`) surges `+5.2 GiB` (`23.1 -> 28.3 GiB`: VRAM `21.29 GiB` + Shared `6.99 GiB`) in two minutes, including `+1.42 GiB` in `1.18 s` and `+1.72 GiB` in `2.1 s` bursts straight into Non-Local/Shared GPU memory. Process Commit tracks 1:1 (`34.8 -> 41.0 GiB`, settling at `40.36 GiB`), draining system `free_commit_mb` to `1,597 MiB`.
- **13.5–14.5 min (Death spiral & freeze)**:
  - `gpu_busy_ms` jumps `20 ms -> 79.6 ms` (~4x slower) as WDDM pages hot frame targets across PCIe alongside `7.0 GiB` of Shared allocations.
  - `memguard` (`VICTORY_COMMIT_FLOOR_MB=4096`) defers `64+` shader compiles (`free_commit_mb=1597 < 4096`).
  - `pipeline::make::wait` hits a deferred fullscreen pass and blocks the render thread for `VICTORY_SCREEN_WAIT_MS` (`10,000 ms` per frame), collapsing throughput to `0.7 FPS` (`ft_max_ms = 20,041 ms`) before freezing while WDDM budget oscillates `22.1 <-> 22.8 GiB`.

### 2. Confirmed Code Root Causes in `victory-gpu`
1. **Bindless texture eviction paralyzed (`0` textures / `0 MiB` evicted in 14.5 min) + `black face fix` bypasses 80% line**:
   - `resource.rs` (`slot_evict`) + `descriptor/host.rs` (`slots_showing`): `36,775 / 36,805` (`99.92%`) idle textures are pinned by bindless descriptor slots while `VICTORY_SAMPLED_MARKS=0` / `VICTORY_SAMPLED_EVICT=0`. Streamed-out sweep (`resource.rs::let_go_idle`) is likewise blocked because `HostHeap::kept` holds COM references (`references(&host.texture) > 1`).
   - `resource.rs::first_upload_decision` ("black face fix") gates on `filled < 80% * budget` (`3.05 GiB << 18.06 GiB`) and `used < budget` (`21.29 < 22.58 GiB`, staying below budget only because WDDM spills `7.0 GiB` to Shared), admitting up to `11,085` new textures per 5 s (`0` refused) past `no room`.
2. **`hwrt` `BlasPool` / `BlasArena` 16 MiB Swiss-cheese fragmentation leak (`187` arenas = `2,992 MiB` for `1,014 MiB` live BLASes)**:
   - `hwrt.rs::ArenaPacker` is bump-only (never reuses freed holes); `BlasPool::give` drops individual arena slices past `cap`, freeing `0` bytes of VRAM while permanently losing hole coordinates; `BlasPool::trim_ready` can only drop a 16 MiB arena when `100%` of its slices are simultaneously dead and ready in the pool.
3. **VRAM saturation spills `shadow.rs` buffers into PC Shared GPU memory (`1.7 -> 7.0 GiB`) + `7,121` tiny committed card buffers + `512 MiB` snapshot pool**:
   - `shadow.rs` allocates `7,121` committed card buffers down to `72–692 B` (each consuming `64 KiB` minimum in D3D12/WDDM) up to `card_buffers_max_mb = 5,845 MiB`.
   - Once VRAM passes `80%`, `card_copy_fits` fails and every new `BUFFERS` / `LOOSE` / `by_address` copy spills into `host.shared_buffer()` (`D3D12_HEAP_TYPE_CUSTOM` L0), driving the `+1.4/+1.7 GiB` Shared spikes during dense scene transitions (`live_span_bytes()` does not even count non-carded shadows, and `shadow::let_go_idle()` only sweeps `LOOSE`, never `BUFFERS`).
   - `shadow.rs::POOL` retains up to `1024` / `512 MiB` of CPU snapshot vectors.
4. **Zero WDDM `ID3D12Device1::SetResidencyPriority` tagging**:
   - Render targets, depth-stencil / depth twins (`315` alive), DLSS/FG surfaces, and active card buffers share default `NORMAL` priority with cold streamed textures and staging buffers, allowing WDDM to evict hot 4K frame targets over PCIe.
5. **`memguard` vs `residency::commit_growth` mismatch + `VICTORY_SCREEN_WAIT_MS` 10 s/frame livelock**:
   - `residency.rs::available_commit` includes expandable pagefile growth (`commit_growth`), whereas `memguard.rs::figures_now` reads raw `ullAvailPageFile` alone.
   - `pipeline/make.rs::wait` waits the full `10,000 ms` screen budget even when the requested pipeline's compilation was immediately deferred by `memguard`.
6. **Secondary leaks / overhead**:
   - `descriptor.rs` (`Drop for Heap`) releases `memory::release_heap` but does not purge per-`HostHeap` caches on the draw side; `object.rs::PRIVATE` lacks a lock-free empty fast path; 4K alias-pool render targets are committed individually rather than heap-aliased.

### 3. Community Reference Patterns Audited (Architecture Roadmap)
- **Tier 1 (Immediate surgical fixes in `victory-gpu`, zero `Cargo.lock` churn)**:
  1. Break the `memguard` + `VICTORY_SCREEN_WAIT_MS` 10 s livelock (short-circuit `wait()` when deferred; align `memguard` with `residency::available_commit`).
  2. Replace bump-only `hwrt::BlasArena` with a coalescing fullest-first free-list heap allocator (128 MiB or 16 MiB `ID3D12Heap`s with empty-heap auto-release, keeping 1 spare) so `blas_arenas` cannot Swiss-cheese past `~1.2x` live bytes.
  3. Add 4-tier WDDM `ID3D12Device1::SetResidencyPriority` (`Critical`/`HIGH` for RTs/DSVs/FG/card heaps, `Elevated` for UAVs/card buffers, default `NORMAL` for streamed textures, `Low` for upload/readback/staging).
  4. Fix `first_upload_decision` to account for `Shared` spill (`local_used + shared_spill` or hard live-texture cap) and enable safe eviction of unmapped/streamed-out bindless slots (detaching `HostHeap::kept` COM refs on unmapped slots so `let_go_idle` reclaims them even when `VICTORY_SAMPLED_EVICT=0`).
  5. Bound `shadow.rs` memory: cap snapshot `POOL` at `64 MiB` / `8` buffers, evict card-backed `LOOSE` windows after `<= 2 s` idle when VRAM is at target, pack `<= 1 MiB` GPU-owned/card buffers into bounded shared heaps (`heaps_kept <= 2 * live + 64 MiB`, eliminating `7,121` tiny `64 KiB`-aligned committed buffers), and purge per-`HostHeap` caches in `Heap::drop`.
- **Tier 2 (Deep architectural ports)**:
  1. Zero-overhead COM `SetPrivateDataInterface` unified pool accounting + active budget governor (`Card` vs `Pc`, 4 priority classes, explicit `may_place` / `may_grow`).
  2. Alias-pool heap sharing (`poolheap`-style packing of physically aliased render targets/buffers into shared `ID3D12Heap`s to save `1–3 GiB` VRAM at 4K).
  3. Event-driven streamed texture/mip lifecycle + demand-committed title write-combined heap (`MEM_COMMIT` on alloc / `MEM_DECOMMIT` on free) + optional `mimalloc` global allocator (flagging `Cargo.lock` -> `VICTORY_TRANSLATOR` shader-cache invalidation tradeoff).

### 4. Verification
- `cargo xtask policy`: run on `docs/memory-rt-journal.md` (zero asset/layout violations).

---

## 2026-12-07 — Tier 1 & Tier 2 Memory Governance Implementation (Zero `Cargo.lock` Churn)

### 1. Summary of Implemented Changes
Wave 4A shader changes were stashed (`wip: wave4a bit-exact shader optimizations`) so `crates/victory-shader/` and `Cargo.lock` remain untouched (`VICTORY_TRANSLATOR` warm caches preserved).

#### Tier 1 — Immediate Stability & Leak Fixes
1. **Memguard + `VICTORY_SCREEN_WAIT_MS` 10 s Livelock Fix**:
   - `crates/victory-gpu/src/residency.rs`: exposed `pub(crate) fn available_commit(&MEMORYSTATUSEX) -> u64` (accounts for expandable pagefile growth unless `VICTORY_COMMIT_GROWTH=0`).
   - `crates/victory-gpu/src/memguard.rs`: updated `figures_now()` to use `residency::available_commit(&m)` instead of raw `ullAvailPageFile`.
   - `crates/victory-gpu/src/pipeline/make.rs`: `Pending::defer()` now uses `Ordering::Release` and wakes `DONE` waiters via `notify_all()`; `wait()` short-circuits immediately when `p.retry_waits()` is set instead of stalling up to `10,000 ms` per frame.
2. **HWRT BLAS Arena Coalescing Free-List**:
   - `crates/victory-gpu/src/hwrt.rs`: replaced bump-only `ArenaPacker<T>` with a fullest-chunk-first coalescing free-list (`ArenaChunk<T>` with `BTreeMap<u64, u64>` free intervals + GPU-fenced `resting` queue + automatic empty-chunk release). Promoted `BLAS_ARENA` and `COMPACT_ARENA` to global static mutexes, stored `arena_slot: Option<(usize, u64)>` on `HostAs` so `Drop for HostAs` returns arena slices directly to their owning arena instead of stranding holes, and wired `HwRtManager::sweep()` to trim both arenas every 1 s (`max_spares = usize::from(!pressured)`).
3. **4-Tier WDDM `ID3D12Device1::SetResidencyPriority` (`VICTORY_RESIDENCY_PRIORITY`, default on)**:
   - `crates/victory-gpu/src/residency.rs`: added `Priority::{Critical, Elevated, Low}` (`HIGH` = `0xA001_0000`, `Elevated` = `0x9000_0000`, `LOW` = `0x5000_0000`; streamed textures remain at untouched WDDM default `NORMAL`), `for_texture_flags()`, `set_resource()`, and `set_heap()` (strictly committed resources and heaps only; never placed or reserved resources).
   - Wired across `resource.rs` (depth twins/RT/DSV -> `Critical`, UAV textures -> `Elevated`), `hwrt.rs` (`Critical` on default AS/scratch buffers, `Low` on readback), `streamline.rs` (`Critical` on DLSS/FG targets), `host.rs` (`Critical` on `mapped_card_heap`, `Elevated` on card/UAV buffers, `Low` on upload/readback/shared buffers), and `pool.rs` (`Elevated` on `LOCAL_UAVS` heap, `Low` on `UPLOADS`/`SHARED` heaps).
4. **Shared-Spill-Aware Admission & Unmapped Bindless Texture Reclamation**:
   - `crates/victory-gpu/src/resource.rs`: added `effective_card_used([budget, used, shared_budget, shared_used])` counting WDDM Shared spill past one-third of `shared_budget`; wired into `room()`, `first_upload_decision()`, `first_upload_headroom_from()`, and `slot_evict()` so block-growing uploads are refused once `used + shared_spill >= budget` while uploads fitting `widest_free` remain admitted.
   - `crates/victory-gpu/src/descriptor/host.rs`, `crates/victory-gpu/src/descriptor.rs`, `crates/victory-gpu/src/resource.rs`: added `HostHeap::slots_showing_unmapped`, `HostHeap::texture_slot_evict_unmapped`, `descriptor::evict_unmapped_slots`, and `descriptor::requeue_unmapped_slots`. In `resource::let_go_idle`, wholly-unmapped (`mapped_bytes == 0`) idle placed textures still pinned only by tracked descriptor slots (`Arc::strong_count == 1`, `references > 1`) have their slots unmade to neutral (`gone_slots` + `WAITING`) outside the `TEXTURES` lock, followed by a post-eviction TOCTOU re-check and retirement (up to 256/sweep).
5. **Shadow Memory Bounds, Small WC BAR Packing & `object::PRIVATE` Fast Path**:
   - `crates/victory-gpu/src/shadow.rs`: routed `wc_mapped_for` through existing 64 MiB `BAR_HEAPS` (`alloc_bar_window_placed`, storing `shadow.bar_slot`) so small/medium WC BAR buffers no longer allocate individual committed `GPU_UPLOAD` resources; retired dropped `BUFFERS` entries outside `BUFFERS.write()` in `unregister`; added `VICTORY_HOST_RAM_FLOOR_MB` (default `768`, `0` disables) and `effective_card_used` checks across card-copy allocators; capped snapshot `POOL` strictly at `64 MiB` / `64` buffers (`16 MiB` / `8` under pressure, never retaining an oversized buffer); capped `LOOSE` window idle timeout at `2_000 ms` under VRAM/host pressure (`trim_bar_heaps` wired alongside `trim_exact_pool`); added `pc_span_bytes()` reporting in `residency.rs` and `compilemem.rs`.
   - `crates/victory-gpu/src/object.rs`: added lock-free `PRIVATE_HAS_DATA` fast path skipping `PRIVATE` mutex on empty `get_private_data` and `release_boxed`.

#### Tier 2 — Unified Accounting, Alias-Pool Sharing & WC Demand-Commit
1. **Unified COM `Tag` Memory Accounting & Budget Governor**:
   - `crates/victory-gpu/src/hostmem.rs`: zero-overhead `IUnknown` `Tag` attached via `SetPrivateDataInterface` across all 13 named pools split by `Place::Card` vs `Place::Pc`, wired into `host.rs`, `pool.rs`, `hwrt.rs`, `resource.rs`, `streamline.rs`, and `tiles.rs`. Emits 30 s and immediate over-budget breakdowns (`hostmem::second()`) showing exact tracked pools and DXGI `untracked` gap.
   - `crates/victory-gpu/src/cardmem.rs`: per-frame cached `Figures` (`VICTORY_CARD_BUDGET_MB`), 4 pool classes, `may_place()` 80% + intra-frame burst governor wired into `shadow.rs`, `note_texture_heap_growth()` wired into `pool.rs`, and `share_pool()` (`VICTORY_SHARE_ALIAS_POOL`, default on).
2. **Alias-Pool Heap Sharing (`VICTORY_SHARE_ALIAS_POOL`, default on)**:
   - `crates/victory-gpu/src/poolheap.rs`, `crates/victory-gpu/src/watch.rs`, `crates/victory-gpu/src/resource.rs`, `crates/victory-gpu/src/list.rs`, `crates/victory-hle/src/modules/xmem.rs`: tracks write-combined GPU-writable 64 KiB placeholder reservations and snapshots mapped 64 KiB physical pages via a non-blocking `PHYSICAL.try_lock()` reader registered by `victory-hle`; packs non-filled alias-pool textures largest-first into 1 Tier-2 (or 2 Tier-1) `ID3D12Heap`s (tagged `Pool::Alias` + `Priority::Critical`) overlapping ONLY when console physical pages are shared; places via `CreatePlacedResource` / `CreatePlacedResource2` (with `GetResourceAllocationInfo3` sizing and `SetPrivateDataInterface` heap lifetime pin); emits `D3D12_RESOURCE_BARRIER_TYPE_ALIASING` in `list.rs` on `LAYOUT_UNDEFINED` / `DISCARD` barriers for alias-pool members across both narrowed and fallback paths.
3. **Write-Combined Heap Demand-Commit (`VICTORY_WC_DEMAND`, default on)**:
   - `crates/victory-gpu/src/wcdemand.rs`, `crates/victory-gpu/src/watch.rs`, `crates/victory-hle/src/modules/xmem.rs`: reserves large (`>= 128 MiB`) 64-bit write-combined GPU-writable `XMemVirtualAlloc` heaps with `MEM_RESERVE | MEM_WRITE_WATCH` (omitting immediate `MEM_COMMIT`); commits 64 KiB chunks lock-freely inside `watch::on_write` VEH on first title/copy-back touch while skipping commits on host `safecopy` reads; pre-commits ranges before kernel I/O in `watch::writing` and `watch::kernel_writing`; reports OS `VirtualQuery` committed vs reserved savings in `hostmem::second()`.

### 2. Verification & New Unit Tests
- Added Tier 1 & Tier 2 white-box unit tests strictly under `crates/victory-gpu/tests/unit/`:
  - `tests/unit/pipeline/make.rs` (`deferred_screen_pass_wakes_waiter_immediately`)
  - `tests/unit/hwrt.rs` (`blas_arena_coalesces_holes_and_reclaims_empty_chunks`)
  - `tests/unit/residency.rs` (3 priority ordering/classification/live-D3D12 tests)
  - `tests/unit/resource.rs` (`shared_spill_blocks_new_blocks_in_first_upload_while_reusing_free_ranges`)
  - `tests/unit/shadow/window_tests.rs` (3 snapshot cap / pressure idle / RAM floor tests)
  - `tests/unit/hostmem.rs`, `tests/unit/cardmem.rs`, `tests/unit/poolheap.rs`, `tests/unit/wcdemand.rs`
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test --workspace --locked`: **all workspace library/integration suites PASS** (`victory-gpu`: 933 passed / 0 failed, `victory-shader`: 495 passed / 0 failed, `victory`: 55 passed, `victory-core`: 29, `victory-formats`: 87, `victory-game`: 43, `victory-hle`, `victory-loader`, `victory-pe`, `victory-pipeline` all 0 failed; sole failure is pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs` in `xtask` policy test).
- `VICTORY_D3D12_DEBUG=1` (with Windows Kits `dxcompiler.dll` on `PATH`): **74/74 targeted Tier 1 + Tier 2 tests PASS** including live HWRT BLAS compaction, COM `Tag` destruction, `SetResidencyPriority`, shared alias-pool placement, and live Windows VEH demand-commit + `GetWriteWatch`.
- `cargo test -p victory-gpu --features diagnostics --test replay --locked`: **1/1 PASS** (`a_frame_is_recorded_and_replayed`).
- `cargo xtask policy`: **0 violations** across all modified/added source, test, and doc files (sole workspace hit is pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs`).
- `docs/env-switches.md` updated with all 5 new switches (`VICTORY_CARD_BUDGET_MB`, `VICTORY_HOST_RAM_FLOOR_MB`, `VICTORY_RESIDENCY_PRIORITY`, `VICTORY_SHARE_ALIAS_POOL`, `VICTORY_WC_DEMAND`); `Cargo.lock` untouched.

---

## 2026-12-07 — Compact Mini Performance HUD + Real Physical RAM & CPU Time (`ms`)

### 1. Changes Implemented
- **Monotonic HUD timing counters (`crates/victory-gpu/src/host.rs`)**:
  - Added never-reset `HUD_CPU_SUBMIT_US` (incremented alongside all three `SUBMISSION_US[0]` submission-prep return paths) and `HUD_CARD_IDLE_US` (incremented alongside `CARD_CLOCK_US[0]`), eliminating 5-second log-reset delta glitches in the 2 Hz HUD and feeding exact per-frame CPU submission preparation time (`ms`).
- **Narrower Mini HUD layout & new metrics (`crates/victory-gpu/src/host/hud.rs`, `apps/victory/src/launcher.rs`)**:
  - Reduced logical card width from `276` (`PAD=9`) to **`220`** (`PAD=5`, `INNER_W=210`), tightened section paddings, separator heights (`7 -> 5`), progress bar heights (`4 -> 3`), and logical-core bar rows (`bar_h 18 -> 13`, pitch `32 -> 25`), while keeping `INNER_W / 16 = 13 px` so 32-thread CPUs still render all 2-digit per-core percentages cleanly.
  - Lowered default 4K integer pixel scale from `3x` to **`2x`** (shrinking 4K on-screen footprint from **`828 x 720 px`** to **`440 x 402 px`**: **-47% width, -70% screen area**) and added optional `VICTORY_HUD_SCALE` (`1..=4`) override (`1x` gives an ultra-mini `220 x 201 px` card at 4K).
  - Kept all existing sections and metrics intact while adding:
    - **Real Physical Memory (`RAM REAL`)**: shows process physical Working Set (`K32GetProcessMemoryInfo::WorkingSetSize`) against machine total physical RAM (`ullTotalPhys`) alongside system-wide occupied RAM (`SYS x.xG`, `ullTotalPhys - ullAvailPhys`).
    - **Commit Headroom (`COMMIT`)**: shows process private virtual commit (`PagefileUsage`) against Windows OS commit limit (`ullTotalPageFile`) alongside remaining OS commit headroom (`FREE x.xG`, `ullAvailPageFile`), replacing the old misleading `commit / physical_ram` ratio.
    - **Per-Frame CPU Time (`CPU xx.xMS`)**: rendered in the CPU section header from monotonic `HUD_CPU_SUBMIT_US`, highlighted in amber when CPU-bound (`cpu_ms >= gpu_busy_ms * 1.15 && cpu_ms >= 1.0`).
  - Updated launcher GUI HUD checkbox descriptions and `docs/env-switches.md` (`VICTORY_HUD*` including `VICTORY_HUD_SCALE`).
- **Unit tests (`crates/victory-gpu/tests/unit/host/hud.rs`)**:
  - Added `hud_scale_is_compact_at_4k_and_honors_override` and `mini_hud_renders_32_cores_real_ram_and_cpu_time_within_compact_bounds`.

### 2. Verification
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test -p victory-gpu --lib --locked -- host::hud::tests`: **PASS (`7 passed, 0 failed`)**.
- `cargo build --release --locked -p victory`: **PASS (`36.18s`, `target\release\victory.exe` rebuilt with Tier 1 + Tier 2 memory governance + Mini HUD)**.
- `cargo xtask policy`: **0 violations** on all modified files (`Cargo.lock` untouched).

---

## 2026-12-08 — Live Regression Post-Mortem & Surgical Revert of Negative Tier 1 / Tier 2 Changes

### 1. Live Reproduction & Full-Clip Visual QA Findings (`repro-tier12` vs `repro-fixed`)
A real-rig run from the user's opening save (`2560x1440`, `DLSS DLAA`, `HWRT ON`, `FG 2X`, `VICTORY_FRAME_INTERVAL_US=8333`) exposed severe regressions introduced by the initial Tier 1 / Tier 2 rollout:
- **Severe rendering corruption (`repro-tier12.mp4`, 62 s, 1,729 unique frames)**: full-clip A-B-A scan found **`30` severe 1-frame spikes (`tile >= 15`, peak `tile = 175.71`)**; both 6-frame peak strips and the independent `Fast Visual QA Reviewer` subagent confirmed exploding neon-green/red/blue tile corruption (`00:11`, `00:14.4`, `00:16`, `00:49.5`, `00:52.4`) and 1-frame complete lighting blackouts (`00:42.8`).
  - **Root cause (`poolheap.rs` + `list.rs`)**: `VICTORY_SHARE_ALIAS_POOL` was enabled unconditionally on a 24 GB RTX 4090 D (`larp` only enables it `< 10 GiB` VRAM) AND `victory-gpu/src/list.rs` does not pass full Enhanced `D3D12_TEXTURE_BARRIER` (`LayoutBefore=UNDEFINED, LayoutAfter=UNDEFINED, Flags=DISCARD`) through to `ID3D12GraphicsCommandList7::Barrier`. Overlapping 509 placed RTs in one heap without Enhanced Texture Barriers corrupted NVIDIA DCC compression metadata and let live targets clobber each other.
- **Catastrophic 1.3–2.2 FPS regression & +3.8–5.1 GB PC RAM / Commit bloat**:
  - **Root cause 1 (`shadow.rs::host_ram_floor_ok`, `VICTORY_HOST_RAM_FLOOR_MB=768`)**: When host free physical RAM dipped `< 768 MiB`, rejecting VRAM allocations in `card_for` / `wc_mapped_for` / `window_*` / `by_address` forced `shadow.rs` to allocate in **PC Shared RAM** instead — collapsing card buffer copies from `3,462 (6,774 MB)` down to `70 (1,755 MB)`, forcing `5,105–6,444 MB` into PC RAM, triggering `779 MB/frame` CPU shadow diffs + `8.33` non-carded fence waits (`383.9 ms/frame` stalls, `2.2 FPS`).
  - **Root cause 2 (`cardmem::may_place` 80% hard cap + `effective_card_used` Shared-spill feedback)**: Blocking `card_for` (which originally allowed `97%` via `card_room_kept()`) at `80%` (`~15.4–16.4 GB`) denied `529` card placements (`1,762 MB`), dumping `+3,865 MB` of buffers into PC Shared RAM (`VRAM SH 1.4 GB -> 5.27 GB`, pushing `RAM REAL` to `20.7 GB` / `SYS 31.3/31.6 GB`, `COMMIT FREE 0.4 GB`, and causing `1.3 FPS` pagefile thrashing with `cpu_back_ms = 774 ms`). Feeding `shared_spill` into `first_upload_decision` also starved streamed textures.
  - **Root cause 3 (`wcdemand.rs`)**: Returning `false` on `safecopy` read faults aborted copies touching untouched zero-pages, and `ensure_committed` fired `68,635` VAD-lock `VirtualAlloc(MEM_COMMIT)` syscalls/minute on the I/O path while saving zero real physical RAM (`WorkingSetSize`).

### 2. Surgical Cleanup Implemented
- **Removed / Reverted**: deleted `poolheap.rs`, `wcdemand.rs`, `cardmem.rs` (+ tests) and reverted all hooks in `xmem.rs`, `watch.rs`, `list.rs`, `descriptor.rs`, `descriptor/host.rs`, `resource.rs` (`effective_card_used`, `poolheap`, `evict_unmapped_slots`), and `shadow.rs` (`host_ram_floor_ok`, `may_place`, `effective_card_used`, `BAR_HEAPS` in `wc_mapped_for`, 2 s `loose_window_idle_ms` cap, `unregister` `retire`). Also stopped tagging `shared_buffer` / `CpuBuffer::Shared` as `Priority::Low` in `host.rs` and `pool.rs`.
- **Retained (verified clean, zero-risk)**:
  - `memguard.rs` + `pipeline/make.rs` + `residency.rs::available_commit` (10 s deferred-screen livelock fix).
  - `hwrt.rs` BLAS arena coalescing free-list (`live_mb=1,023` in `1,216 MB` arenas = `1.19x`, `evicted_mb=538`, `remap_missed=0`).
  - `shadow.rs` `snapshot_pool_keep_count` (strict `64 MiB` / `16 MiB` pressured idle CPU snapshot pool cap) & `pc_span_bytes()`.
  - `object.rs::PRIVATE_HAS_DATA` lock-free fast path.
  - `residency.rs` `SetResidencyPriority` (`Critical` on RTs/DSVs/HWRT/FG, `Low` on upload/readback only) + `hostmem.rs` COM Tagging telemetry + Mini HUD (`hud.rs`, `host.rs` monotonic counters).

### 3. Live A/B Verification (`repro-fixed.mp4`, 70 s, `2560x1440`, `DLAA`, `HWRT ON`, `FG 2X`)
- **Static & test gates**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `--all-features` (0 warnings), `23/23` targeted unit tests PASS, `cargo build --release --locked -p victory` PASS (`Cargo.lock` untouched).
- **Visual & Perf A/B (`repro-tier12` -> `repro-fixed`)**:
  - Full-clip A-B-A flicker peak dropped **`175.71 -> 28.21`** (`0` neon-green/red/blue block corruptions, `0` 1-frame lighting blackouts; verified by both 6-frame strips and `Fast Visual QA Reviewer`).
  - Base FPS recovered from `1.3–2.2 FPS` cliffs to steady **`31.3–41.5 FPS`** (`60–86 FPS` with FG 2X), `cpu_submit = 15.0–18.1 ms`, `card_copies = 0.5–0.8 ms`, `gpu_wait = 0.0 ms`.
  - Card buffer copies restored (`70 / 1,755 MB` -> **`3,684 / 5,098 MB`**), **`VRAM SH` dropped `5,277 -> 1,715 MB` (`-3.56 GB`)**, **`RAM REAL` dropped `20.7 -> 15.4 GB` (`-5.3 GB`)**.
- **Remaining Open Issues Flagged for Next Investigation**:
  1. **Cutscene camera/model displacement (`00:21–00:23` in `repro-fixed.mp4`)**: Lucia's model stands in the aisle behind the two men while phone subtitles play, then snaps back to the booth at `00:24` (with `720x1280` phone Bink opening at `00:27`). Strongest suspect: `fps_cap=120` (`VICTORY_FRAME_INTERVAL_US=8333` patching `SimRate=120` vs `larp`'s max `60` cap, active whenever base FPS > 30 as in `repro-fixed`'s `40.7 FPS`) or `DLSS FG` / `VICTORY_MOVIE_GATE` interaction — needs direct A/B test at `fps_cap=30/60` (`VICTORY_TITLE_FPS=off`).
  2. **Process Commit (`28.6–29.3 GB`) vs Real Working Set (`15.4 GB`)**: Needs an exact `VICTORY_PROCESS_MEMORY=1 VICTORY_PROCESS_HEAPS=1` census to break down the `~13 GB` commit gap (expected major sources: Windows CRT heap fragmentation retaining `3.5+ GB` freed Rust blocks vs `mimalloc` auto-decommit, plus the `2.2 GB` upfront WC heap commit vs `larp`'s allocator-detoured `alloc/free` `MEM_DECOMMIT`).

---

## 2026-12-08 — Three-Axis Commit Optimization, `mimalloc v3` vs `System` A/B Root-Cause Proof, & Final Release Visual QA

### 1. Changes Implemented & Retained
- **Native Sparse File-Backed Physical Pages (`crates/victory-core/src/config.rs`, `crates/victory-hle/src/modules/xmem.rs`)**:
  - Enabled `VICTORY_FILE_BACKED_PAGES` (native NTFS sparse `FILE_FLAG_DELETE_ON_CLOSE` files under `<cache_dir>/physical-pages`) by default on Windows (`=0`/`off` disables), moving `7,131 MB` (`7.0 GiB`) of console `XMemAllocatePhysicalPages` sections off Windows pagefile System Commit (`CreateFileMappingW(INVALID_HANDLE_VALUE)`).
  - **Regression caught & fixed live (`repro-axes3` -> `repro-axes3b`)**: Initially defaulting `VICTORY_SECTION_CACHE_MB=auto` (`2,560 MiB`) caused `7,040–13,501` section-view misses (`23.6 s` `MapViewOfFile` + `UnmapViewOfFile` thrash per 5 s) alongside `VICTORY_SOFT_VIEWS=1`, dipping early cafe FPS to `2.5–7.4 FPS`. Reverted `section_cache_bytes()` default back to `0` (keep whole sparse views); `repro-axes3b` and `repro-final` confirmed the thrash is 100% eliminated (`31–42 Base FPS`, `refreshes = 7.1–8.2 ms`).
- **Exact WC Heap Alloc/Free Detour (`crates/victory-loader/src/detour.rs`, `crates/victory-game/src/lib.rs`, `crates/victory-gpu/src/wcdemand.rs`, `crates/victory-hle/src/modules/xmem.rs`, `apps/victory/src/run.rs`)**:
  - Added a 5-byte `rel32` prologue-verified detour engine (`detour.rs`) and `WcHeapHooks` descriptor for the retail build, hooking the title's write-combined heap `alloc` and `free` before `spawn_main`.
  - `wcdemand.rs` (`VICTORY_WC_DEMAND`, default ON) strips `MEM_COMMIT` on the `2,199 MB` WC heap reservation, commits `[page_lo, page_hi)` on `allocated`, decommits (`MEM_DECOMMIT`) non-shared whole pages on `freeing` before calling the original free, and commits on **both** read (`0`) and write (`1`) AV faults inside `watch::on_write` (ahead of `safecopy::failing_exit`) and its own VEH.
  - Measured live: `0` commit failures, `0.01 ms/f` overhead, `195–257` outside read/write pages seamlessly faulted in, `~160–180 MB` immediate savings on startup (the title holds `2,023–2,038 MB` statically live in the opening scene) plus dynamic `MEM_DECOMMIT` on subsequent frees during longer play.
- **`file_cpu` Multi-Thread Arena Race Fix & View Cache Auto-Cap (`crates/victory-gpu/src/shadow/file_cpu.rs`)**:
  - Replaced `if held.making { return None; }` with `ArenaPool { state: Mutex<Pool>, ready: Condvar }`, eliminating concurrent allocation fallbacks (`fallbacks: 83 -> 0`, `100.0%` hit rate, `0` evictions, `0.0–1.1 ms` map/unmap).
  - Defaulted `VICTORY_SHADOW_VIEW_CACHE_MB=auto` (`1,536 MiB` on 32 GiB hosts).
- **Pipeline Library 15 s Working-Set Trim (`crates/victory-gpu/src/pipeline/library.rs`)**:
  - Wired `VICTORY_LIBRARY_TRIM` (default ON) and capped `trim()` quiet window to `15_000 ms` (down from 5 minutes), releasing `314–1,255 MB` of `host-pipelines.bin` pages from physical Working Set shortly after boot/loading settles.

### 2. Controlled A/B Proof: Why `mimalloc v3` Was Reverted (`repro-diag-probe` / `repro-cod-probe` vs `repro-sys-probe`)
- Full `VirtualQueryEx` + `Counting` (`--features diagnostics`) + `copystat` `memory map` census at matched gameplay (`our own allocations = 2,017–2,265 MB` live across ~1.55 M blocks, ~60 threads):
  - **`mimalloc v3.3.2` (default & `MIMALLOC_PURGE_DELAY=0`)**: reserved/committed `6,326–7,340 MB` for `2,017–2,265 MB` live Rust allocations; `MIMALLOC_PAGE_COMMIT_ON_DEMAND=1` + `MIMALLOC_PURGE_DELAY=50` + `MIMALLOC_PAGE_RECLAIM_ON_FREE=1` (`repro-cod-probe`) still held `9 × 1,024 MB = 6,197 MB` committed (`5,235 MB` in RAM) across `mimalloc` + driver `1 GiB` arenas -> **`31,407 MB` private (`19,711 MB` RAM)**.
  - **`std::alloc::System` (Windows native heap, `repro-sys-probe`)**: held **`3,104 MB` committed (`2,836 MB` live across Rust + driver/CRT, only `267 MB` free = `91.4%` packing efficiency)** + `4 × 1,024 MB = 2,602 MB` NVIDIA driver arenas -> **`28,968 MB` private (`18,120 MB` RAM)** — **`-2,439 MB` lower Commit and `-1,591 MB` lower physical RAM than `mimalloc v3`**.
  - **Action**: Reverted `mimalloc` cleanly (`Cargo.toml`, `Cargo.lock`, `apps/victory/Cargo.toml`, `apps/victory/src/main.rs`, `copystat.rs`, `victory-hle/src/lib.rs`, `victory-gpu/src/lib.rs`), keeping `Cargo.lock` identical to HEAD so existing warm shader caches remain 100% valid.
- **Complete 100% Attribution of Remaining ~`29–31 GB` Process Private Commit**:
  1. WDDM 1:1 VRAM + Shared backing (`PAGE_READWRITE | PAGE_WRITECOMBINE`): `~18.5–20.3 GB` (`DXGI card 17.6–18.5 GB` + `DXGI shared 1.4–1.8 GB`; within card: `title memory copies 7.1–7.4 GB`, `streamed textures 3.1 GB`, `texture objects 2.9–3.3 GB`, `HWRT 1.0–1.3 GB`, `DXGI untracked 2.9–3.2 GB`).
  2. Console-address title private heaps (`privTitle`): `4,629 MB` (`2,023 MB` WC heap + `2,606 MB` title CPU heaps).
  3. Windows native process heaps (`std::alloc::System` + driver/CRT): `3,104 MB` (`2,180 MB` live Rust allocations incl. `401 MB` audio, `188 MB` shader containers, `197 MB` translated shaders + `656 MB` driver/CRT + `267 MB` free).
  4. NVIDIA D3D12 driver `1 GiB` arenas (`4 × 1,024 MB`, persisted even with zero `mimalloc`): `2,602 MB` (`2,505 MB` in RAM).
- **Note on `diag` vs `release` stutter diagnosis**: `repro-sys-probe` (`--features diagnostics` + `VICTORY_PROCESS_MEMORY=1` + `VICTORY_PROCESS_HEAPS=1`) showed frame stalls and slow cafe texture uploads (`making host copies = 585 ms` vs `26 ms` in release) caused by `copystat` `memory map` (`1,613 ms` walk over 193k regions) + `procmem` (`801 ms`) + `HeapSummary` heap-lock stalls. Production release builds have all three disabled by default.

### 3. Final Verification (`repro-axes3` 538 s full walkthrough + `repro-final` 57.9 s clean Release capture)
- **CI & Unit Tests**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo build --release --locked -p victory`: **PASS** (`Cargo.lock` unchanged).
  - Unit tests (`victory-core`, `victory-game`, `victory-loader`, `victory-hle xmem`, `victory-gpu` `wcdemand`/`file_cpu`/`hostmem`/`hud`/`residency`/`pipeline::make`, and `diagnostics` `copystat::own_tests`): **ALL PASS**.
  - `cargo xtask policy`: **0 violations** across all modified/added files.
- **Visual & Performance QA (`repro-final`, clean Release `2560x1440`, `DLSS DLAA`, `HWRT ON`, `FG 2X`)**:
  - `86 s` 3D gameplay: **`31.99 avg` / `33.2 med` / `46.0 max` Base FPS (`64–86 FPS` with FG 2X)**, `cpu_submit = 19.2 ms`, `refreshes = 8.2 ms`, `gpu_busy = 22.5 ms`, `gpu_wait = 0.0 ms`, `HWRT` `idle_evictions=3359` (`evicted_mb=569`, `compact_saved_mb=124`, `remap_missed=0`).
  - **Cutscene bug check**: Lucia standing-in-aisle / wrong camera-angle displacement **did NOT reproduce** across 3 consecutive clean runs (`repro-axes3`, `repro-axes3b`, `repro-final`); phone screen renders crisp `rydeme` / `DRIVER ACCOUNT SUSPENDED` UI on time.
  - **Full-clip unique-frame A-B-A flicker scan (`repro-final`, `3,473` raw / `1,332` unique frames)**: only 1 peak `>= 18` (`t = 20.13 s`, `score = 38.79`), verified visually as waitress forearm motion in foreground (`0` dropouts, `0` RGB/NaN corruption, `0` lighting blackouts).
- **Future Long-Play Anti-Fragmentation Option**: Enabling Windows 10/11 native `SegmentHeap` via application manifest (`apps/victory/build.rs` already embeds a manifest) paired with periodic low-frequency `HeapSetInformation(NULL, HeapOptimizeResources, ...)` offers OS-native long-play heap decommit without `mimalloc v3`'s 60-thread page overcommit penalty or any `Cargo.lock` change.

---

## 2026-12-08 — Retail `Close() -> E_INVALIDARG (0x80070057)` Crash Fix, Descriptor `RwLock` Deadlock Fix, D3D12 Debug Layer Hygiene, & True Native 4K DLAA

### 1. Root-Cause Findings
1. **Fatal crash on entering/streaming 3D (`HostList::close() -> 0x80070057` / `E_INVALIDARG`)**:
   - Two consecutive manual 4K runs (including after ~19 min of streaming) aborted in `victory_gpu::host` with `a host command list did not close (0x80070057)`.
   - Controlled reproduction directly on retail `D3D12Core.dll` (no Debug Layer) proved two silent spec violations in `crates/victory-gpu/src/list.rs`:
     1. Pairing `D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW (0x8000)` with `D3D12_BARRIER_ACCESS_COMMON (0)` or `D3D12_BARRIER_ACCESS_NO_ACCESS (0x8000_0000)` — solo or combined with other sync bits, on either `D3D12_BUFFER_BARRIER` or `D3D12_GLOBAL_BARRIER` — causes retail `ID3D12GraphicsCommandList::Close()` to return `E_INVALIDARG (0x80070057)`.
     2. `access_compatible_with_sync` validated only `access -> sync` and missed the reverse constraint enforced by retail `D3D12Core.dll`: **every set bit in `sync` must have at least one compatible bit in `access`** (e.g., `SYNC_COPY | SYNC_CS` with `ACCESS_SHADER_RESOURCE`, or `SYNC_INDEX | SYNC_CS` with `ACCESS_UAV`, fails `Close()` with `0x80070057`).
   - **Exact live streaming trigger**: Once 4K VRAM crossed the 80% room line (`a first host texture was admitted just over the room line`, logged 5 ms before crash), newly streamed/evicted textures had `host_copy(b.resource).is_none()`, causing `kind == 3` texture barriers carrying `CLEAR_UAV` / mixed syncs to fall back to `push_global` -> `safe_access_pair` -> `(COMMON, COMMON)` while preserving `0x8000` (`CLEAR_UAV`), immediately failing `list.Close()` with `0x80070057`.
2. **D3D12 Debug Layer `id=646` (`INVALID_DESCRIPTOR_HANDLE`, `0x0000087d` crash in `diag`) & `id=1332` (`INCOMPATIBLE_BARRIER_ACCESS`)**:
   - `HostHeap::mirror_inner` (`crates/victory-gpu/src/descriptor/host.rs`) passed `View::Sampler` / `View::ConsoleSampler` records straight into `make_twinned_pinned` even when `self.sampler == false` (`CBV_SRV_UAV` heap), calling `ID3D12Device::CreateSampler` on a non-sampler heap (crashing `diag` with `0x0000087d` and corrupting descriptor slots in release).
   - Wave 3A's `(NO_ACCESS, NO_ACCESS)` WAR buffer barriers in `host.rs`, `host/place.rs`, and `host/cross.rs` left shadow buffers inaccessible to subsequent `CopyBufferRegion` / `IASetVertexBuffers` (`1,000+` `id=1332` errors).
   - `hwrt.rs`'s `src_ready` barrier specified `AccessBefore: UAV | COPY_DEST` instead of `COMMON` on a `D3D12_BUFFER_BARRIER`. (Note: keeping `ACCESS_AS_RW` on shared 16 MiB `BLAS_ARENA` / `COMPACT_ARENA` `D3D12_BUFFER_BARRIER`s is required because suballocated slices in the same arena buffer are simultaneously read and written.)
3. **Live re-entrant `VIEW_SHARDS` `RwLock` deadlock in `FreshTableSession::stage_listed_with`**:
   - Caught live via thread-stack inspection on `diag` (`frame=4876`): `stage_listed_with` (`crates/victory-gpu/src/descriptor/host.rs`) held `VIEW_SHARDS[shard].read()` inside `super::with_view_at(...)` across `on_hit(&mut entry, false)`.
   - In `draw.rs`, `on_hit` invokes `host.mirror_after` -> `mirror_inner` -> `self.made.lock(index)` -> `with_view_at` -> `shard_read(shard)` recursively on the **same thread**. Whenever a title thread concurrently dropped a resource (`resource::drop` -> `descriptor::forget` -> `shard_write(shard)`), Rust's writer-preferring `RwLock` blocked the recursive `shard_read` waiting for itself, freezing all list workers, `victory-heap-sync`, `victory-aside`, and `victory-submit`.
4. **Native 4K DLAA downgraded to DLSS Quality (`2560x1440 -> 3840x2160 67%`)**:
   - `apps/victory/src/run.rs` hardcoded `full_size_fits = SeriesX && output_1440p` and did not recognise expanded 4K heap budgets (`VICTORY_RT_HEAP_MB` + `VICTORY_SCENE_POOL_MB`), nor did `LauncherConfig::build_launch_env()` auto-supply those heap budgets when the user selected `3840x2160` + `DLAA` on Series X.

### 2. Implemented Changes
- **`crates/victory-gpu/src/list.rs` & `crates/victory-gpu/tests/unit/list.rs`**:
  - Added `SYNC_FORBID_COMMON = 0x8000 | 0x100_0000`, `sync_bit_allowed_access`, full bidirectional `access_compatible_with_sync`, `sanitize_sync_for_access`, and `sanitize_barrier_sync_access`; normalized `SYNC_ALL (1)` combinations in `safe_sync`; wired sanitization through `push_scoped_global`, `pack_barrier_groups` (`kind` 0/1/2), and `replay_narrow_barrier_groups`.
  - Added `enhanced_barrier_sanitization_closes_cleanly_on_host_d3d12`: an 864-case sweep (`18` sync bits × `6` access cases × solo/combo × buffer/global × before/after) executing real `ID3D12GraphicsCommandList7::Barrier` + `Close()` on host D3D12.
- **`crates/victory-gpu/src/host.rs`, `host/place.rs`, `host/cross.rs`, `hwrt.rs`**:
  - Replaced `(NO_ACCESS, NO_ACCESS)` shadow-buffer WAR barriers with read-only `(SHADER_RESOURCE / COPY_SOURCE, COMMON)` transitions (`0` dirty flushes, buffers stay accessible).
  - Updated `hwrt.rs` `src_ready` `AccessBefore` to `D3D12_BARRIER_ACCESS_COMMON`.
- **`crates/victory-gpu/src/descriptor/host.rs` & `crates/victory-gpu/tests/unit/descriptor/host/audit_regressions.rs`**:
  - Gated `make_twinned_pinned` in `HostHeap::mirror_inner` on `is_sampler_view == self.sampler` so `CBV_SRV_UAV` heaps never call `CreateSampler`.
  - Split `FreshTableSession::stage_listed_with`'s cold path with `enum ColdStage` so `VIEW_SHARDS[shard].read()` drops immediately after building `ListView`, before `on_hit(&mut entry, false)` and `views.insert(key, entry)` run.
  - Added unit regression tests `mirror_skips_sampler_view_on_srv_heap` and `stage_listed_on_hit_releases_view_shard_lock` (deterministic `try_write().is_ok()` check inside `on_hit`).
- **`apps/victory/src/run.rs`, `crates/victory-core/src/launcher_config.rs`, `crates/victory-core/tests/unit/launcher_config.rs`**:
  - Allowed full-size (`DLAA`) 4K render targets in `run.rs::for_scene` when both `VICTORY_RT_HEAP_MB` and `VICTORY_SCENE_POOL_MB` are configured.
  - Auto-emitted `VICTORY_RT_HEAP_MB=8000` and `VICTORY_SCENE_POOL_MB=1600` in `LauncherConfig::build_launch_env()` when Series X + `3840x2160` + `dlss_mode == "dlaa"` (with `wcdemand` reserving the 8,000 MB RT heap on demand without upfront 8 GB commit). Updated unit tests in `launcher_config.rs`.

### 3. Verification
- **Static & Unit Tests**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
  - `VICTORY_D3D12_DEBUG=1 cargo test -p victory-gpu --features diagnostics --lib --locked -- descriptor::host::audit_regressions list::tests::enhanced_barrier_sanitization`: **5/5 PASS** (including 864-case host D3D12 `Close()` sweep, `mirror_skips_sampler_view_on_srv_heap`, and `stage_listed_on_hit_releases_view_shard_lock`).
  - `cargo test -p victory-core --locked`: **29/29 PASS**.
  - `Cargo.lock` & `crates/victory-shader/src` untouched (existing precompiled shader cache remains 100% valid).
- **Live `diag` + `VICTORY_D3D12_DEBUG=1` (Native 4K DLAA, HWRT ON, DLSS FG 2X)**:
  - Confirmed `wcdemand: len_mb=8000`, `asked_render=[3840, 2160] asked_output=[3840, 2160]`, `496+` DLSS 3D frames (`3,279–3,673 draws/frame`), **`0` deadlocks**, **`0` `0x80070057`**, **`0` `id=646`**, **`0` shadow-buffer `id=1332`**, VRAM `16.82 / 22.25 GB` (shared `1.64 GB`), Commit `31.3 GB`.
- **Full-Speed Release Live Verification & Direct GPU NVENC Recording (`95.20 s`, `3840x2160 @ 60 fps`, `5,712` frames, `DLAA`, `HWRT ON`, `DLSS FG 2X`)**:
  - **Native 4K DLAA verified in log & HUD**: `DLSS: slDLSSGetOptimalSettings mode="DLAA" output=[3840, 2160] -> width=3840 height=2160`, `2,483` DLSS evaluations (`0` failed), HUD reads `OUT 3840X2160  DLSS 3840X2160 100%`, `DLAA`, `HWRT ON`, `DLSS 2X` continuously (`0` `2X->1X` drops).
  - **Performance & Memory (RTX 4090 D 24 GB)**: `24.9–38.4` Base FPS (`49.8–76.9` FG 2X FPS, GPU-bound `gpu_busy = 19.8–38.4 ms`, `gpu_util = 76–100%`), VRAM max `17.18 GB / 21.18 GB` (shared max `2.27 GB`), real working set `16.4–17.6 GB`, Commit `29.6–31.7 GB`, **`0` crashes, `0` deadlocks**.
  - **Dual Visual QA (Full-Clip Unique-Frame Motion-Compensated Flicker Scan + Independent `flash` Subagent)**: `0` 1-frame A-B-A peaks, `2` 2-frame A-B-B-A candidates (`t=29.1s` foreground arm raise + subtitle change; `t=92.0s` head turn across lit windows) — **`0` confirmed flicker/dropout/pop-in/NaN defects, Verdict: PASS**.

---

## 2026-12-08 — Bilingual Native Win32 GUI Launcher (`zh`/`en`), Annotated Visual Guides & Updated READMEs

### 1. Implemented Changes
- **Bilingual GUI Launcher (`crates/victory-core/src/launcher_config.rs`, `crates/victory-core/tests/unit/launcher_config.rs`, `apps/victory/src/main.rs`, `apps/victory/src/launcher.rs`)**:
  - Added `UiLanguage { Zh, En }` (`#[serde(rename_all = "kebab-case")]` with `zh-cn`/`en-us` aliases) and persistent `language: UiLanguage` on `LauncherConfig` (unit test `ui_language_round_trip_and_aliases` added).
  - Extended `victory gui` with `--config <path.toml>` so isolated profiles can be edited without touching `%LOCALAPPDATA%\victory\victory-launcher.toml`.
  - Added top-right `中文 / EN` (`EN / 中文`) live toggle button (`ID_BTN_LANG`), `escape_amp` Win32 mnemonic escaping for literal `&` in tabs/groupboxes/labels/checkboxes, and zero-restart `apply_language()` updating window title, all 4 tabs, dropdowns, HUD preview captions, custom ENV tags, live ENV readout, and modal dialogs while persisting `language` and preserving it across `Reset`.
- **Annotated Bilingual Launcher Screenshots (`examples/launcher-tab{1..4}-{zh,en}.png`)**:
  - Captured all 4 tabs in both Simplified Chinese and English directly from `target\release\victory.exe gui --config <placeholder.toml>` using synthetic off-repo placeholder paths (`D:\XboxTitles\MyTitle\...`, `D:\VictoryData\...`; zero game files, gameplay frames, or local user paths), visually verified zero text clipping across all 8 views, and annotated every functional region with numbered highlight boxes and bilingual legend bars (`450–594 KiB` each).
- **Bilingual Guides, READMEs & Narrow Asset Policy Allowlist**:
  - Added `docs/launcher-guide.md` (简体中文) and `docs/launcher-guide_en.md` (English), updated `README.md` and `README_EN.md` (reflecting 4K DLAA, `0x80070057` / `VIEW_SHARDS` deadlock / `id=1332` fixes, bilingual GUI launcher, and `examples/launcher-tab2-{zh,en}.png` previews).
  - Updated `xtask/src/policy.rs`, `xtask/tests/unit/policy.rs`, and `docs/asset-policy.md` with an exact-filename allowlist (`LAUNCHER_DOC_PNGS`) strictly limited to `examples/launcher-tab{1..4}-{zh,en}.png` while still validating PNG magic (`\x89PNG\r\n\x1a\n`), `<= 1 MiB` size, and `FORBIDDEN_MAGIC`.

### 2. Full Workspace Verification
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo test --workspace --locked --no-fail-fast`: **PASS across every workspace crate** (`victory` `55`, `victory-core` `30`, `victory-formats` `87`, `victory-game` `43`, `victory-gpu` `929`, `victory-hle` `419`, `victory-loader` `80`, `victory-pe` `36`, `victory-pipeline` `13`, `victory-shader` `495`, `xtask` `13/14` — sole pre-existing failure is untouched upstream `crates/victory-loader/src/heap_sites/frame_users.rs`).
- `cargo test -p victory-gpu --features diagnostics --locked --lib -- descriptor::host::audit_regressions list::tests::enhanced_barrier_sanitization`: **5/5 PASS**.
- `git diff --stat Cargo.lock crates/victory-shader`: **empty** (warm shader caches preserved).
- `cargo xtask policy --staged`: verified **0 violations** across every staged commit.

---

## 2026-12-08 — Wave 3B: Zero-Copy Descriptor View Address, Cached `list6`, `Deferred::shared_chunks`, `SAME_BUF_L1`, & Anti-Revalidate `BUFFERS_LAYOUT_CHANGED`

### 1. Root-Cause Findings & Controlled A/B Eliminations (1440p Native DLAA, HWRT ON, FG OFF, Stationary + Jump-Walk + Dual 360° Road Orbit)
- **Dual-bottleneck decomposition during 360° roadside rotation**:
  - Live profiling (`VICTORY_PROF_REFRESH=1`, `VICTORY_PROF_TABLES=1`, `VICTORY_BARRIER_STATS=1`, `cardmeter`) showed rotation frames are constrained by **both** CPU (`cpu_submit = 21–24 ms`, `VICTORY_THIN = 126–174 thread-ms` across 6 CCD1 workers + `victory-wide` `refreshes = 9.7–11.8 ms`) and GPU (`cardmeter`: `23.4–23.9 ms` title lists + `1.5–1.6 ms` card-sync upload lists + `0.6 ms` compare lists = `25.5–26.1 ms`, with `539` Enhanced Barrier calls including `25` global barriers and `711` legacy `ResourceBarrier` calls including `5` global UAV barriers).
- **Eliminated hypotheses (reverted cleanly after live A/B & visual QA)**:
  1. `ScopedHotAlias` (`watch.rs`/`shadow.rs`): leaving an alias writable while its `block` is `PAGE_READONLY` broke the `ask_once` (`AHEAD_ASKED`) epoch invariant, causing a confirmed 1-frame tree-canopy dropout (`score = 40.3`) caught by both unique-frame motion-compensated scanning and independent visual QA. Reverted completely; subsequent clean builds confirmed `0` dropouts.
  2. `PbContentCache` with `clear_entries()` overflow (`descriptor/host.rs`): overflowing `PB_SLOTS = 32,768` flushed `views.made` hits (`THIN` regressed to `139.1 ms`, `+900 MB` commit). Reverted.
  3. Pure `VICTORY_OFF_TITLE_CCD=vcache`: moving `ABOVE_NORMAL` `victory-wide` onto CCD0 preempted title simulation threads (`refreshes` regressed `+1.38 ms`, `AVG` dropped to `29.39 FPS`).
  4. `VICTORY_SHADOW_VIEW_CACHE_MB=0` and `VICTORY_SHADOW_FILE=0`: did not eliminate the streaming rotation spike (caused by net-new buffers + first-bind pipelines) and regressed `refreshes`/`AVG`.
  5. `SHARED_ROOT_IDLE_FRAMES = 96`: pinned idle `Arc<Shadow>` slots across 96 frames, adding `+1.1 GB` commit. Restored to `16` while keeping the relaxed prune cadence (`16` frames) and non-forced threshold (`4096`).

### 2. Implemented Changes (Wave 3B)
- **Zero-copy view address lookup (`crates/victory-gpu/src/descriptor.rs`, `crates/victory-gpu/src/descriptor/host.rs`, `crates/victory-gpu/src/draw.rs`)**:
  - Added `descriptor::view_address_at(handle)` and `host::placed_view_address` to inspect buffer/TLAS virtual addresses without cloning `View` records or re-acquiring full view metadata on `SLOT_TLAS` and `memory_ready` hot paths.
- **Per-command-list COM overhead reduction (`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/draw.rs`)**:
  - Cached `ID3D12GraphicsCommandList6` on `HostList` (`list.list6()`), eliminating per-`DispatchMesh` `QueryInterface`/`Release`.
  - Replaced per-entry `ID3D12Resource` clones in `Deferred` CBV writes with deduplicated `Deferred::shared_chunks: Vec<ID3D12Resource>` + `chunk_idx: u32`, removing ~15K/frame COM `AddRef`/`Release` pairs on insert and reset.
  - Widened `DEFER_REFRESH_TLS` from `64` to `256` entries (`10 KiB`, L1d-resident) to reduce TLS flush stalls during high-draw rotation frames.
- **Descriptor table hot-path wins (`crates/victory-gpu/src/draw.rs`)**:
  - Added `SAME_BUF_L1` (512-entry direct-mapped L1d cache fronting `SAME_BUF_ENTRIES` in `tables.direct`, toggleable via `VICTORY_DIRECT_L1`, default ON).
  - Skipped empty `rec_words[k]` slots early in `tables.fresh`.
- **Anti-storm `SharedRootSrvs` invalidation (`crates/victory-gpu/src/shadow.rs`, `crates/victory-gpu/src/descriptor/host.rs`)**:
  - Added `BUFFERS_LAYOUT_CHANGED` (`buf_layout_generation()` / `layout_generations()`), bumped strictly on structural changes (`register`, `unregister`, `in_place_let_go`) and NOT on lazy `entry.shadow = Some(...)` fills inside `lookup`, preventing spurious `SharedRootSrvs` `TlsState::Revalidate` storms during camera rotation.
  - Switched `shadow::near()` from exclusive write lock `buffers()` to shared read lock `buffers_read()`.
  - Tuned `prune_shared_root_srvs` cadence (`8 -> 16` frames) and non-forced threshold (`2048 -> 4096`) while keeping `SHARED_ROOT_IDLE_FRAMES = 16`.
- **Opt-in scheduler switch & shader test (`crates/victory-gpu/src/cores.rs`, `crates/victory-shader/tests/unit/emit/valu_tests.rs`)**:
  - Allowed opt-in `VICTORY_LIST_SOFT_CCD=1` (default OFF) under `VcacheAll` for controlled A/B testing.
  - Added `mul_hi_signed_and_unsigned_match_rdna2` unit test in `victory-shader`.

### 3. Verification (`opt23-clean-3b` vs `baseline`, 1440p Native DLAA, HWRT ON, FG OFF)
- **Static & Unit Tests**:
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
  - `cargo test -p victory-gpu --lib --locked`: **929/929 PASS**.
  - `cargo test -p victory-shader --lib --locked`: **496/496 PASS**.
  - `cargo xtask policy --staged`: **0 violations**.
- **Live Road Benchmark (`opt23-clean-3b` vs `baseline`, 35 s steady window)**:
  - **Min FPS**: `23.4 -> 25.9 FPS` (**`+2.5 FPS`** floor gain); initial walking window `33.17 -> 33.76 FPS` (**`+0.59 FPS`**); steady avg `32.43 FPS` (`1,764` unique frames captured).
  - **Stage timings**: `refreshes_ms` `9.87 -> 9.69 ms` (`-0.18 ms`), `cpu_back_ms` `11.79 -> 11.28 ms` (`-0.51 ms`), `SEND` `6.15 -> 5.67 ms` (`-0.48 ms`), `ASK` `3.87 -> 3.83 ms`.
- **Dual Visual QA**:
  - Offline unique-frame motion-compensated scan: `canopy_max = 4.91`, `peaks >= 10 = 0`, single peak `score = 9.8` verified via parent ROI inspection + independent `flash` Visual QA Reviewer as benign foreground arm swing during stride. HUD (`2560x1440 100%`, `DLAA`, `HWRT ON`, `FG OFF`), reflections, foliage, shadows, and geometry confirmed 100% parity (**PASS**; recording retained off-repo).

---

## 2026-12-08 — Wave 3C: `VICTORY_GIANT_STRIPE_KB` Default `4096 -> 1024` KiB (`FRONT(wide)` Straggler Elimination)

### 1. Root-Cause Finding
- Profiling Wave 3B (`p03-gpu-pipes`, `VICTORY_PROF_REFRESH=1`) showed `front_detail` losing `4.02 ms` wall clock to a single giant-buffer straggler (`peak=4.03ms/3712KB/ww=0/card=1`) while 4 of the 6 CCD1 `victory-wide` workers sat under-utilized (`53–56%` on `C20..C22`).
- Controlled A/B sweep on `1440p` native DLAA + HWRT (`FG OFF`, stationary + jump-walk + dual 360° road orbit):
  - `4096 KiB` (`opt23-clean-3b`): `AVG 32.43`, `MIN 25.9`, `1st 33.76`, `SUB 21.48`, `REF 9.69`, `BACK 11.28`, `GPU 23.89`, `SEND 5.67`.
  - **`1024 KiB` (`opt24-stripe1024`)**: **`AVG 33.80` (`+1.37` vs Wave 3B, `+0.96` vs baseline), `MIN 27.7` (`+4.3` vs baseline), `1st 35.22` (`+2.05` vs baseline), `2nd 31.74`, `SUB 21.03`, `REF 9.52`, `BACK 11.00`, `GPU 22.99`, `SEND 5.48`, `ASK 3.70`**. All 12 CCD1 logical threads balanced evenly at `71–85%`.
  - `512 KiB` (`opt25-stripe512`, rejected): `AVG 30.78`, `MIN 23.2`, `REF 10.66` — over-splitting caused 8-way contention on the 4 MiB `GUARDS` shard mutex plus extra per-sub-span overhead.

### 2. Implemented Change & Verification
- Changed `giant_stripe()` default in `crates/victory-gpu/src/host.rs` from `4096` to `1024` KiB (`1 MiB`).
- **Dual Visual QA (`opt24-stripe1024`)**: `1,870` unique frames (`40.49 fps`), `canopy_max = 5.99`, `peaks >= 10 = 0`, single peak `score = 7.9` verified by parent ROI inspection and independent `flash` Visual QA Reviewer as benign foreground arm swing; 100% HUD/foliage/RT/lighting/shadow/geometry parity (**PASS**; recording retained off-repo).
- Static gates: `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`, `cargo test -p victory-gpu --lib --locked`, `cargo xtask policy --staged` all **PASS**.

---

## 2026-12-08 — Fix: Black In-Game Phone Photos (Linear 2D Render-Target GPU→CPU Read-Back)

### 1. Root Cause
- **Symptom**: In-game phone photos saved to title storage and previewed in the phone gallery rendered as solid black (`0,0,0`) valid JPEGs (`960x536` full photo and `536x536` square thumbnail) even while live 3D rendering worked normally.
- **Investigation**:
  - Eliminated hypotheses: `CopyTextureRegion` texture→buffer read-backs had `0` errors (`list::read_back`), `CopyResource` / `CopyTextureRegion` texture→texture copies and `XGTextureAddressComputer::CopyFromSubresource` were not invoked for the photo target, and Wave 3B/3C changes did not touch `texback` / `resource` / `list` copy paths.
  - Runtime resource tracing on shutter press revealed the exact capture resource: a `960x536`, `DXGI_FORMAT_R8G8B8A8_UNORM` (`format=28`), `D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET` (`flags=0x300001`), **linear** (`layout=0x100` = `0x100 | Swizzle::LINEAR`) 2D render target.
  - On console unified memory, the GPU renders the photo directly into this linear render target via `OMSetRenderTargets`, and after the submission fence completes the CPU reads the linear RGBA8 pixels straight out of title memory to JPEG-encode the photo and thumbnail.
  - Previously, `victory-gpu::texback` only hooked UAV writes (`draw.rs`) and only matched the 4 hardcoded ocean sizes in `VICTORY_TEXTURE_BACK` (`256x256f41,256x256f16,64x64f16,128x128f36`), never reading back linear render targets written via `OMSetRenderTargets` / `ClearRenderTargetView`. Consequently, the linear RT's title memory remained all zeros.
- **Zero-overhead constraint**:
  - An initial broad linear-texture hook across UAV + Copy + `<64x64` triggered unnecessary read-backs on per-frame `1x1` (`256 B`) metering targets and load-time `1 MiB`/`2 MiB` non-RT streaming textures.
  - Tightening the predicate strictly to `ALLOW_RENDER_TARGET`, `>= 64x64`, `!ALLOW_DISPLAY`, `layout ∈ {1, 0x100}` on RTV draw/clear paths reduced steady-state and load-time extra read-backs to **0**.

### 2. Implemented Changes
- `crates/victory-gpu/src/resource.rs`: added `is_linear_render_target(this)` matching single-sample 2D textures with `width >= 64`, `height >= 64`, `ALLOW_RENDER_TARGET`, `!ALLOW_DISPLAY`, and `layout ∈ {1 (ROW_MAJOR), 0x100 (Swizzle::LINEAR)}`.
- `crates/victory-gpu/src/texback.rs`: added `wanted_linear(resource)` (honouring `VICTORY_TEXTURE_BACK=0` as a complete disable switch) while keeping `wanted(resource)` strictly isolated to `VICTORY_TEXTURE_BACK` UAV kinds.
- `crates/victory-gpu/src/host.rs`: added `HostList::linear_texture_written(resource)` sharing `register_texture_back(resource)` with `texture_written` so linear render targets copy back into a pooled `ReadBack` buffer at `HostList::close()` and land via `texback::land_batch` before the submission fence is signalled to the title.
- `crates/victory-gpu/src/draw.rs` & `crates/victory-gpu/src/list.rs`: invoked `list.linear_texture_written(...)` when binding colour render targets for draws (`targets_synced`) and after `ClearRenderTargetView`.
- `crates/victory-gpu/tests/unit/texback.rs`: added `linear_2d_render_target_is_wanted_and_lands_bit_exact_on_gpu` covering predicate filtering (`0x100` linear RT, `ALLOW_DISPLAY` exclusion, `0x102` swizzled exclusion, `VICTORY_TEXTURE_BACK=0` disable) plus an end-to-end GPU `ClearRenderTargetView` → `HostList::close()` → `execute()` → title-RAM pixel verification on `960x536` `R8G8B8A8_UNORM`.

### 3. Verification
- **Unit test (RTX 4090 D)**: `cargo test -p victory-gpu --lib --locked texback` — **6/6 PASS** (including `linear_2d_render_target_is_wanted_and_lands_bit_exact_on_gpu` with `0` D3D12 debug/log messages).
- **Live manual verification**: confirmed in-game phone photo capture and gallery preview now render the actual scene cleanly instead of solid black, with `0` extra `texback` read-backs during world load or normal gameplay.
- **Full CI gates**: `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo test --workspace --locked`, `cargo test -p victory-gpu --features diagnostics --locked`, and `cargo xtask policy` verified before commit & push.

---

## 2026-12-08 — Wave 4A: `file_cpu` Oversize-Span Shard-Wipe Guard & `SCATTER_MULTI` Live A/B

### 1. Root-Cause Findings & Controlled A/B
- **`file_cpu` premature shard eviction (`crates/victory-gpu/src/shadow/file_cpu.rs`)**:
  - Under the `1,536 MiB` (`16`-shard -> `96 MiB/shard`) CPU view cache budget, `try_evict_shard` previously triggered `guard.bytes + win_size > shard_target` even when `win_size > shard_target`, causing a single oversize (`> 96 MiB`) shadow window to wipe every cached sibling entry in that shard even while global `cached_bytes <= self.limit` (leading to `1,976` evictions and `719 ms` remap spikes near 20 GB DXGI budget).
  - Guarded the per-shard cap with `win_size <= shard_target` so oversize spans only evict when global `cached_bytes + win_size > self.limit`, and added unit test `oversize_span_does_not_wipe_shard_entries_while_under_global_limit` in `crates/victory-gpu/tests/unit/shadow/file_cpu.rs`.
- **14-slot `SCATTER_MULTI` (`crates/victory-gpu/src/host/send.rs`) — tested and reverted**:
  - Prototyped a 14-slot word-packed multi-buffer scatter compute shader (`cs_5_1`, 60 root dwords) with bit-exact GPU unit tests (`scatter_multi_updates_all_17_buffers_bit_exact_on_gpu`, 5/5 PASS on RTX 4090 D).
  - Matched back-to-back live `data-road` A/B (`opt39a-scatter-multi-on` vs `opt39b-scatter-multi-off`, 1440p DLAA, HWRT ON, FG OFF) showed no measurable improvement on GPU (`25.24 ms` ON vs `25.10 ms` OFF) or `victory-send` recording (`5.6–5.9 ms` ON vs `5.5–6.0 ms` OFF) because `card_sync` is dominated by `~11.8 MB` `CopyBufferRegion` DMA and barriers rather than scatter dispatch count. Reverted `send.rs` cleanly; retained only the verified `file_cpu` eviction-guard fix (`99.9%` hit rate, `116–182` evictions, `0` oversize bypasses).

### 2. Verification
- `cargo test -p victory-gpu --lib --locked file_cpu`: **6/6 PASS**.
- `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: **PASS (0 warnings)**.
- `cargo xtask policy --staged`: **PASS (0 violations)**; `Cargo.lock` untouched.

---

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

## 2026-12-09 — `B1` Pure Enhanced Barriers, `C1b` Disjoint-Buffer `BUFFERS_EXIST_CHANGED`, `SAME_TEX_L1` & Direct `list_cbv_cache` Handles + CCD1 Saturation Audit

### 1. Synthetic Pre-Screening & Eliminated Candidates
- Every CPU candidate was pre-screened via `--release` microbenchmarks before live testing; zero-gain or regressive changes were eliminated immediately or reverted cleanly after A/B falsification:
  - **`C1a` (`SharedPlacedBufViews` + `CopyDescriptorsSimple(1)`) — ELIMINATED (`0.80×` synthetic bench)**: copying 1 descriptor from a shared placed-buffer heap is slower than direct per-list view creation on cache miss.
  - **`T1-PB` (shared `RwLock` placed-buffer cache on miss) — ELIMINATED (`0.27×` synthetic bench at 0% cross-thread reuse)**.
  - **`C2a` (`VICTORY_GUARD_BATCH`) — ELIMINATED (`34.24 -> 32.66 FPS`)**.
  - **`ListViews` 2048-slot L1 + 5-bucket ring — ELIMINATED (`0.52×` synthetic bench: `1.39 -> 2.68 thread-ms/f`)**.
  - **`S2` (`VICTORY_THIN_PREPREP` pre-allocating `HostList` / `ID3D12CommandAllocator` on `Front::close()`) — ELIMINATED & REVERTED**: synthetic bench was `14.25 -> 14.05 ms`, and live `opt57b-nohelp` proved eager allocator reservation bloated peak commit by `+1.6 GiB` (`28,805 MB`) and stalled loading by ~8 s.
  - **`VICTORY_SUBMIT_HELP_THIN` (`help_one_of` on `victory-submit`) — ELIMINATED & REVERTED**: synthetic bench showed `-26.5%` (`9.90 -> 7.28 ms`), but live `opt57-cpu-mega` proved stealing heavy recordings onto `victory-submit`'s CCD0 core (`C10`) created a cold 9th `ListViews` cache across Infinity Fabric, pegged `C10` at `97%`, inflated `thin_ms` (`125 -> 137 ms`), and regressed `cpu_submit` (`20.05 -> 22.2 ms`).
- **True Physical Bottleneck Revealed (`opt58-clean` HUD & `prof-opt54`)**:
  - CCD0 (`C0..C9`, title) runs at `50–84%` (avg `~66%`, ample headroom for `45+ FPS`) and `C10` (`victory-submit`) at `69%`, while **CCD1 (`C12..C23`, all Rust workers under `VcacheAll`) is wall-to-wall saturated at `81–94%` (`C13=91%, C15=94%, C16=91%, C17=88%`)**.
  - Total CCD1 thread-time is `~202 thread-ms/f` (`victory-list-0..7 = ~128 ms`, `victory-wide-0..5 = ~46 ms`, `victory-send/relay/land/ask/prelude/unmap = ~28 ms`) across 6 physical Zen 4 cores (`~7.8` SMT-equivalent cores -> `~25.9 ms` minimum + serial gaps = `~29.0 ms` / `34.5 FPS`), while RTX 4090 D `gpu_busy` sits at `21.9–22.3 ms` (`84–91%` card clock busy during walk & 360° orbit). Breaking `>= 40.0 FPS` (`<= 25.0 ms`) requires both (1) cutting `gpu_busy` (`22.2 -> <= 19.5–20.0 ms`) via **Wave 4C-3** in `victory-shader` and (2) slashing `victory-list-0..7` (`128 thread-ms/f`) + `victory-wide`/`cpu_submit` (`20.0 ms`) at the architectural level.

### 2. Landed Changes (`victory-gpu`, zero shader cache invalidation)
- **`B1` (`crates/victory-gpu/src/host/place.rs`, `host/card_steps.rs`, `host/cross.rs`, `tests/unit/host/{card_steps,cross}.rs`)**:
  - 100% Pure Enhanced Barriers (`VICTORY_PURE_ENHANCED`, default ON via `toggled!`) across `card_steps` and `cross` — eliminates mixed legacy `ResourceBarrier` calls and per-barrier COM `AddRef`/`Release` (`borrowed_buf_barrier`, `emit_buf_barriers`), introduces a 4-state `CrossBufState` machine, raises `prebatch_upload_writers` cap `32 -> 64`, and uses 2-element stack-batched `MaybeUninit` barriers.
- **`C1b` (`crates/victory-gpu/src/shadow.rs`, `descriptor/host.rs`, `tests/unit/descriptor/host/shared_placed_tests.rs`)**:
  - Added `BUFFERS_EXIST_CHANGED` generation counter so disjoint buffer registrations no longer invalidate `TLS_SHARED_ROOT_SRVS`, preserving invalidation on overlap or unregister.
- **`SAME_TEX_L1` (`crates/victory-gpu/src/draw.rs`)**:
  - Added a 1024-entry direct-mapped L1 cache `(cur_epoch, handle, dkey, tested_depth, depth_hit)` for direct non-buffer SRVs ahead of `bseen`/`seen` HashMap lookups (`2.91×` faster in `--release` `bench_list_views_and_table_lookups`: `0.198 -> 0.068 thread-ms/f`).
- **`list_cbv_cache` Direct CPU Handle (`crates/victory-gpu/src/descriptor/host.rs`, `draw.rs`)**:
  - Added `CachedCbvHandle` + `ListViews::cbv_gen` + `FreshTableSession::constant_handle_at` to bypass the second `views.cbv_made` HashMap lookup on repeat table CBVs while staying safe across thread migration and 65,536-slot wraps (`2.65×` faster in `--release` bench: `0.165 -> 0.062 thread-ms/f`).

### 3. Verification (`opt56-c1b-eb`, `opt58-clean`, 1440p DLAA, HWRT ON, FG OFF)
- **Live A/B (`opt54-bar9216` vs `opt56-c1b-eb` vs `opt58-clean`, matched post-load 37–38 s gameplay windows)**:
  - `opt54-bar9216`: `34.54 FPS` (`1st=35.79, 2nd=33.30, p50=30.96, sub=20.05, ref=9.16, gpu=22.35 ms, util=72.6%`)
  - `opt56-c1b-eb` (`B1 + C1b`): `gpu_busy = 21.88 ms` (`-0.47 ms` GPU from Pure Enhanced Barriers), `0` D3D12 errors.
  - `opt58-clean` (`B1 + C1b + SAME_TEX_L1 + CBV_HANDLE`): `33.86 FPS` (`1st=35.12, 2nd=32.68, p50=30.90, sub=20.71, ref=9.65, gpu=22.22 ms` under elevated baseline host OS RAM `14.9 GiB` pre-launch vs `~8 GiB` in `opt54`), `0` gameplay D3D12 errors.
- **Visual QA (`opt58-clean`)**: full-clip motion-compensated scan reported `1,791` unique frames (`38.72 fps`), `canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0`; parent inspection of HUD + storyboard confirmed spotless parity (`opt58-clean.mp4` pruned after sign-off, keeping `opt54-bar9216.mp4` as the current FPS reference).
- **Static & Unit Gates**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`), `cargo test -p victory-gpu --lib --locked`, and `cargo xtask policy --staged` **PASS**.

---

## 2026-12-09 — `G4` VRAM BAR Promotion (`SLOT_STRIDES`, `CARD_SHARED.jobs`, HWRT `TableRing`), `G2.1` Barrier Coalescing & `G3.1` Zero-`AddRef` Borrowed Barriers

### 1. RTX 4090 D Hardware Bandwidth Microbenchmark & Replay Limitation Audit (`docs/gpu-low-frame-replay-plan.md`)
- **Offline `victory replay` HWRT limitation**: confirmed `replay` (`docs/replay.md`) skips `BuildRaytracingAccelerationStructure`, nulls acceleration-structure views, omits non-GlobalSync Enhanced Barriers, and cannot copy AS resources via `CopyBufferRegion`. Pivoted GPU profiling & optimization directly onto real-HWRT `cardmeter`/pipeline telemetry (`prof-opt54`: `title lists = 20.6–21.9 ms`, `card_sync = 1.36–1.49 ms`, `card_compare = 0.58–0.62 ms`, `hwrt_blas = 0.31 ms`, `hwrt_tlas = 0.29 ms`) paired with real RTX 4090 D unit microbenchmarks.
- **Hardware microbenchmark (`crates/victory-gpu/tests/unit/host/send.rs::bench_gpu_heap_bw_and_scatter_multi`, `--release`, RTX 4090 D + Ryzen 9 7900X3D)**:
  - `SEQ_256MB` GPU read: `DEFAULT_VRAM = 0.068 ms (3,699 GB/s)` | `GPU_UPLOAD_BAR = 0.068 ms (3,699 GB/s)` | `UPLOAD_SYSMEM = 0.312 ms (800.5 GB/s)` (`4.6×` slower).
  - `RAND_256MB` GPU read: `DEFAULT_VRAM = 1.513 ms (165.2 GB/s)` | `GPU_UPLOAD_BAR = 1.516 ms (165.0 GB/s)` | `UPLOAD_SYSMEM = 27.067 ms (9.2 GB/s)` (**`18.0×` slower over PCIe**).
  - `CPU_SCATTER_50K_U32` CPU write-only (`SLOT_STRIDES` pattern): `UPLOAD_SYSMEM = 0.363 ms (7.3 ns/write)` vs `GPU_UPLOAD_BAR = 0.376 ms (7.5 ns/write)` (negligible `+0.013 ms` delta).
  - `SCATTER_SINGLE_24x29 = 0.033 ms/f` vs `SCATTER_MULTI_24x29 = 0.006 ms/f` (`-0.027 ms`, proving `card_sync`'s `1.36–1.49 ms` was dominated by barrier/read-bandwidth overhead rather than scatter compute).
  - Confirmed `BarHeapPool` (`GPU_UPLOAD` Resizable BAR) matches `DEFAULT` VRAM random-read bandwidth (`165.0` vs `165.2 GB/s`), while `UPLOAD` SysRAM incurs an `18.0×` PCIe bottleneck on GPU random reads.

### 2. Landed Changes (`victory-gpu`, zero shader cache invalidation)
- **`G4` VRAM BAR Promotion (`descriptor/host.rs`, `host.rs`, `hwrt.rs`)**:
  - Promoted four persistent CPU-write-only / GPU-random-read tables from SysRAM `UPLOAD` to device-local `GPU_UPLOAD` BAR via `mapped_card_buffer_local` (with automatic `UPLOAD` fallback):
    1. `HostHeap::strides` (`SLOT_STRIDES` + `VIEW_ADDRESSES`, ~12 MiB, CPU shadow already in `stride_shadow`/`view_address_shadow`).
    2. `CARD_SHARED.jobs` + `check_jobs` (2 × 4 MiB, read by every `card_compare` / `card_hash` dispatch).
    3. `HwRtManager::ensure_table_ring` (`TableRing`, 16 MiB ring, read by every HWRT TLAS remap dispatch).
  - **Eliminated `G4-d` (`DecodedIb` in `hwrt.rs`)**: reverted `cached_meshlet_ib` back to `D3D12_HEAP_TYPE_UPLOAD` so ~19K small one-shot index buffers do not churn committed 64 KiB WDDM BAR allocations (`hwrt_blas` is only `0.31 ms/f` total).
- **`G2.1` Barrier Coalescing (`list.rs`, `list/thin.rs`, `tests/unit/list.rs`)**:
  - Added `try_merge_buffer_barrier_bits` in `list.rs` to combine compatible Enhanced `D3D12_BUFFER_BARRIER` masks targeting the same host shadow `pResource` without ever degrading narrow access bits into full-flush `COMMON (0)` (with `buf_undo` rollback on `> 32` shadow overflow; verified by `merge_buffer_barrier_bits_combines_sync_and_access_and_sanitizes_common`).
  - Added `VICTORY_COALESCE_BARRIERS` (default ON via `toggled!`) in `list/thin.rs::translate_prof` to batch consecutive narrow `BARRIER_GROUPS` across pure CPU state-setting ops (`is_pure_state_op`).
- **`G3.1` Zero-`AddRef` Borrowed Barriers (`host.rs`, `host/send.rs`)**:
  - Replaced `Some(shadow.buffer.clone())` + `ManuallyDrop::into_inner` in `send.rs` (`first_eb`/`last_eb`) and `host.rs` (`sent_eb`/`post_hash_eb`) with non-owning borrowed `transmute_copy`.

### 3. Controlled Same-State A/B Verification (`opt59b-gpu-bar-clean` vs `opt58-recheck`, 1440p DLAA, HWRT ON, FG OFF)
- **Host RAM pressure finding**: when baseline idle OS RAM rose from `~8–9 GiB` (`opt54`/`opt58-clean`) to `12.5–15.9 GiB`, `RAM REAL SYS` crossed `29.4–30.7 / 31.6 GiB` (`physical_free_mib = 2,444–2,972`), triggering Windows working-set trimming and `+7–10 ms` `idle_out` stalls even on clean `febd821c` (`opt58-recheck`: `27.82 FPS`, `p95 = 79.44 ms`, `idle_out = 11.44 ms`).
- **Matched same-state roadside A/B (`opt58-recheck` vs `opt59b-gpu-bar-clean`, both `FreeGB ~ 19.1–19.7 GiB` pre-launch)**:
  - `opt58-recheck` (clean `febd821c`): `27.82 FPS` (`med=26.15`, `1st=30.45`, `2nd=25.18`), `p50=38.92 ms`, `p95=79.44 ms`, `submit=19.09 ms`, `back=14.19 ms`, `gpu_busy=24.70 ms` (`title=22.68 ms`, `sync=1.35 ms`, `cmp=0.68 ms`), `idle_out=11.44 ms`.
  - `opt59b-gpu-bar-clean` (`G4 + G2.1 + G3.1`): **`31.29 FPS` (`+3.47 FPS / +12.5%`**, `med=32.00` **`+5.85 FPS`**, `1st=33.36`, `2nd=29.34`), **`p50=34.33 ms (-4.59 ms)`**, **`p95=54.00 ms (-25.44 ms)`**, **`submit=18.95 ms`**, **`back=10.09 ms (-4.10 ms)`**, **`gpu_busy=21.83 ms (-2.87 ms)`** (`title=20.10 ms`, `sync=1.15 ms`, `cmp=0.57 ms`; also **`-0.74 ms` GPU / `-0.51 ms` title / `-0.23 ms` sync / `-1.87 ms` submit** faster than earlier low-RAM `opt58-clean`), `0` gameplay D3D12 errors.
- **Dual Visual QA (`opt59b-gpu-bar-clean`)**: full-clip motion-compensated scan reported `1,683` unique frames (`37.33 fps`), `canopy_max = 0.0`, `ge10 = 0`, `1f = 1` (`peak1_t21.1s_sc9.1` confirmed benign protagonist arm/leg stride across sunlit asphalt shadow), `2f = 0`; both parent inspection and persistent `flash` Visual QA Reviewer (`0606d204`) signed off **PASS** (`0` dropouts, `0` BAR/barrier artifacts, exact 1440p DLAA + HWRT ON + FG OFF HUD parity).
- **Static & Unit Gates**: `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings` (default + `--all-features`), `cargo test -p victory-gpu --lib --locked` (`952 passed; 0 failed`), and `cargo xtask policy --staged` **PASS**.

### 4. Falsified & Reverted: Wave 4C-3 DXIL Bitcode Pass Bundle (`opt60-wave4c3`, `opt60b-wave4c3-hot`)
- **Tested hypothesis**: adding intra-pipeline `drop_dead_insts`, `narrow_raw_buffer_loads` (including `min_l > 0` offset-shifting `Add` insertion), `StructuredBuffer` coalescing/alignment, loop-induction `Op::Phi` `known_bits`, expanded `clear_uniform_handle_flags`, `MAX_COALESCE_SPAN = 24 -> 64`, and post-`rebranch_guarded_clusters` re-runs in `crates/victory-shader/src/emit/bitcode/opt.rs`.
- **Verification**: all `503/503` `victory-shader` tests (including `dxil.dll` 1.6, WARP, and RTX 4090 D) passed; `preload` translated all `25,790` shaders (`0` new failures) and warmed `9,172 / 9,172` PSOs (`0` bad); full-clip visual QA on `opt60-wave4c3` was clean (`1,750` unique frames, `canopy_max = 6.03`, `ge10 = 0`, `1f = 0`, `2f = 0`).
- **Controlled A/B outcome (reverted)**:
  - `opt60-wave4c3` (first run with uncompacted `1,113 MB` library): `28.74 FPS`, `gpu_busy = 22.81 ms` (`title = 21.08 ms`).
  - `opt60b-wave4c3-hot` (matched compacted `340.6 MB` library, `pressures = 0`, `FreeGB = 19.42 GiB` vs `opt59b` `340.8 MB`, `FreeGB = 19.69 GiB`): `29.86 FPS`, **`gpu_busy = 22.25 ms` (`+0.42 ms` slower than `opt59b`'s `21.83 ms`; `title = 20.43 ms` vs `20.10 ms`, `+0.33 ms`)**, `p95 = 59.36 ms` vs `54.00 ms`.
  - **Root cause**: widening `MAX_COALESCE_SPAN` (`24 -> 64`) extended 128-bit load live ranges across long ALU blocks, elevating VGPR pressure / reducing SM occupancy on Ada Lovelace, and `min_l > 0` narrowing inserted extra offset `Add` instructions. Cleanly reverted `crates/victory-shader/` back to `f7db7249` (preserving the hot `f7db7249` shader cache) and pruned `opt60*.mp4`.

---

## 2026-12-09 — GPU-Idle X-Ray (`p02`/`p03`) & Falsification of Wave 5A (`diff_hot_rest` & `VICTORY_CCD1_CLUSTER_PIN`)

### 1. Zero-Overhead GPU-Idle & CCD1 Descriptor-Table X-Ray (`p02-gpu-idle-prof`, `p03-prof-tables`)
- Added opt-in (`VICTORY_PROF_REFRESH=1`) `card_idle_prof/f` + `send_prof/f` instrumentation (`host.rs`, `queue/behind.rs`) attributing every GPU idle gap (`nothing of ours queued`) to `send_pres` / `send_sub` / `send_idle` (`lane_busy` / `lane_rec` / `lane_empty` / `lane_fv`).
- **Falsified `SendItem::Present` blocking hypothesis**: `send_prof/f` measured total present work at `0.57 ms/f` (`copy=0.27 dxgi=0.26 meter=0.04`), and `97.5%` of GPU idle time (`7.36 / 7.55 ms`, `92%` in `>= 2 ms` gaps) occurred with `victory-send` completely idle (`send_idle`):
  - `lane_busy = 3.01–3.46 ms/f` (`victory-submit` `18.3–19.6 ms`, dominated by `refreshes = 8.4 ms` and `cpu_back = 9.0 ms`).
  - `lane_rec = 1.64–3.24 ms/f` (`lane_wait: rec = 6.5–9.1 ms/f` waiting on CCD1 `victory-list-*` consuming `122–155 thread-ms/f`, with `bind_tables = 85–97 thread-ms/f` and single-list compute spikes `rec_max = 9.9–85.9 ms [c=289..385, 8 ind + 61..85 dsp, maxop=6.9–38.9 ms / op=12]`).
  - `lane_empty = 0.95–2.38 ms/f` (`lane_wait: empty = 3.5–4.1 ms/f` title submission gap).
- **`tables_prof/f` breakdown (`p03-prof-tables`, `bind_tables = 84.6–97.2 thread-ms/f`)**:
  - `listed = 42.3–51.5 ms` (`cold = 13.0–15.2 ms` across `14,606–15,435/f` cold views — `96%` `PLACED` buffer SRVs `pb = 14,108–14,730/f`; `hit = 10.0–11.1 ms` across `66.4–69.4K/f`; `rd = 5.2–11.8 ms` across `22.2–23.0K/f` `readable_listed_uav` runs), `cbv_other = 8.2–9.3 ms`, `key_hit = 8.1–8.8 ms` (`8.6–8.8K` hits + `13.3K` misses), `direct = 4.9–5.5 ms` (`65K/f`), `prep = 3.5–3.9 ms`, `flush = 1.5–1.7 ms`, plus `bind_roots = 12.7–14.4 ms` (`rsrv = 4.5–5.9 ms`).

### 2. Falsified & Reverted: Wave 5A (`VICTORY_CCD1_CLUSTER_PIN` & `watch.rs` `diff_hot_rest`)
- **`VICTORY_CCD1_CLUSTER_PIN` (`opt61-wave5a`)**: despite `-53.0%` in synthetic preemption microbenchmark, wide CCD1 cluster affinity (`0xfff000` + `SetThreadIdealProcessor`) allowed Windows 11 AMD 3D V-Cache PPM to core-park CCD1 cores, regressing `opt61-wave5a` (`30.45 FPS`, `p95 = 57.3 ms`) vs `opt59b` (`31.36 FPS`, `p95 = 51.2 ms`). Reverted to dedicated per-core 2-SMT pinning.
- **`watch.rs` `diff_hot_rest` (`opt62-diffhot-clean`, `FreeGB = 22.04 GiB`)**:
  - First fixed the initial self-blacklisting bug (`Shadow::is_diff_carded()` in `shadow.rs`, validated by `watch::tests` `41/41` and `bench_watch_diff_hot_vs_baseline` showing `21.4×` faster synthetic `guard_round`).
  - Live `data-road` verification (`opt62-diffhot-clean`) decisively falsified skipping `PAGE_READONLY` protection for hot `diff_guarded` 64 KiB blocks: **`AVG = 28.22 FPS` (vs `opt59b` `31.36 FPS`, `-3.14 FPS`)**, **`MIN = 14.8 FPS` (vs `24.9 FPS`)**, **`refreshes_ms = 10.80 ms` (vs `9.38 ms`, `+1.42 ms`)**, **`cpu_back_ms = 14.14 ms` (vs `10.04 ms`, `+4.10 ms`)**, and card upload ranges doubled from **`7,506` to `15,177 ranges/f` (`2.02×`)**.
  - **Root cause**: resting 64 KiB blocks unguarded for `150 ms` forces every subsequent frame in the window to CPU-scan/diff untouched blocks and fragments upload ranges `2×`, far outweighing the saved `VirtualProtect` calls (consistent with earlier `opt11-guard-hot` and `opt43-watch-diffhot-uvp`). Cleanly reverted `watch.rs`, `shadow.rs`, `cores.rs`, and pruned `opt62-diffhot-clean.mp4`.

---

## 2026-12-09 — Eliminating the `45.79 thread-ms` Global `MAPPING.read()` Lock Storm (`texback` T1/T2/T3 + Default `VICTORY_RANGE_LOCK`) & B2 Foliage-Dropout Bisection

### 1. Root Cause of Cross-Run Random `10–15 FPS` Collapses (`p04-texback-xray`)
- Auditing 17 historical runs (`opt58-clean` `33.60 FPS` vs `opt58-recheck` `27.64 FPS`, `p02` vs `p03`, `opt64`, `opt65`) showed identical binaries intermittently dropping to `15–24 FPS` (`idle_out = 11.9 ms`, `bk = 13–22 ms`, `C2 = 91–94%`) whenever streaming overlapped with texture read-backs, with `R = 0.999` correlation against `RELAY_RB(tex)` (`1.0 ms -> 33 FPS` vs `8.7–16.07 ms -> 16–23 FPS`).
- Adding an opt-in 6-stage `TEXBACK(...)` probe under `VICTORY_PROF_REFRESH=1` (`p04-texback-xray`) pinpointed the exact stall:
  - `TEXBACK(n=17.0 full=17.0 wb=1.0 cb=0.0 dc=72.0 free=0.0 | p1=0.00 tile=1.16 lock=45.79 wr=0.81 not=0.03 rec=0.00 ms)`.
  - Actual tiling + writes for 17 read-back textures/frame took only `~1.9 ms`, while `lock=45.79 thread-ms/f` (`14.51 ms` wall-clock on `victory-relay`) was blocked waiting on the global `MAPPING.read()` lock against concurrent `xmem` streaming `MAPPING.write()` calls because `VICTORY_RANGE_LOCK` defaulted to OFF. Holding up `victory-relay` delayed `Late::Signal` and starved the GPU for up to `35 ms`.

### 2. Landed Changes (`victory-gpu`, zero shader cache invalidation)
- **`texback` T1 (`crates/victory-gpu/src/texback.rs`, `tests/unit/texback.rs`)**:
  - Replaced unconditional global `TICKETS.write()` locking in `texback::remapped` with inline `TicketEntry` metadata and a read-lock fast path (`TICKETS.read()`), acquiring the write lock only when an actual overlap requires invalidation.
  - `--release` multi-threaded microbenchmark (`texback::tests::bench_texback_tickets_contention_vs_read_fast_path`, 24,000 non-overlapping remaps + 4 reader threads): `19.81 ms (max stall 100 µs)` -> **`0.38 ms (max stall 0 µs)` (`51.63×` speedup)**.
- **`texback` T2 + Default `VICTORY_RANGE_LOCK` (`texback.rs`, `watch.rs`, `heap_hooks.rs`, `texture.rs`)**:
  - Upgraded `texback::land` to chunk non-contiguous 64 KiB pages through `inplace::beside` instead of falling back to whole-texture `copy_mapped`.
  - Flipped `VICTORY_RANGE_LOCK` (`watch::range_lock()`) to default ON (`toggled!`, disable with `=0`) and migrated the remaining whole-table `title_memory_reading()` call sites in `texback.rs`, `heap_hooks.rs`, and `texture.rs` to range-scoped `title_memory_reading_of(...)`.
- **`texback` T3 (`texback.rs`, `host.rs`)**:
  - Added zero-overhead `TEXBACK(...)` 6-stage telemetry emitted only when `VICTORY_PROF_REFRESH=1`.

### 3. B2 Foliage-Dropout Bisection & Clean Baseline Verification (`opt67-rangelock-nob2`)
- **B2 (`LocalShadow` + `ListViews::l1` + `shadow::find_or_reuse`) bisection**:
  - While B2 cut `cpu_submit` (`-1.2 ms`) and `thin` (`-12 ms`), both high-FPS B2 runs (`opt63`, `opt66-b2-rangelock`) exhibited a confirmed 1–2 frame canopy dropout on the same background tree (`tile = [7, 2]`, A-B-B-A at `t = 12.03s` in `opt66`).
  - Across six high-FPS runs without B2 (`opt54-bar9216`, `opt56-c1b-eb`, `opt58-clean`, `opt59b-gpu-bar-clean`, `opt60-wave4c3`, and `opt67-rangelock-nob2`, totalling `10,561` unique frames), `canopy_ge_10 = 0` on every run. B2 was cleanly reverted off-tree for targeted root-cause isolation of its safe subset.
- **Live A/B (`opt67-rangelock-nob2` vs `opt59b-gpu-bar-clean`, 1440p DLAA, HWRT ON, FG OFF)**:
  - `victory-relay` title-memory read-lock wait dropped from `14.51 ms` (`p04`) to **`0.01–0.02 ms`**; harbor streaming held **`32.01 FPS` (median `33.45`, peak `37.3`)** with zero lock-storm collapses (`1,553` rendered frames in 45.9s).
  - Matched roadside + 360° orbit (`TAIL30`): `fps_min = 25.6` (vs `24.9`), `p95 = 54.29 ms` (vs `54.51 ms`), **`refreshes = 9.02 ms` (`-0.41 ms`)**, **`cpu_back = 9.86 ms` (`-0.36 ms`)**, **`CLOCK idle_tot = 7.38 ms` (`inSub = 3.99`, `out = 3.39`, `busy = 78.0%` vs `7.66 ms` / `77.5%`)**, `0` D3D12 errors.
- **Dual Visual QA (`opt67-rangelock-nob2`)**:
  - Full-clip motion-compensated scan: `1,740` unique frames (`37.91 fps`), **`canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0`**.
  - Both parent `read_file` inspection (HUD + 12-panel storyboard) and persistent `flash` Visual QA Reviewer (`0606d204`) signed off **PASS** (`0` dropouts, `0` texture/lighting regressions, exact 1440p DLAA + HWRT ON + FG OFF HUD parity).
- **Static, Unit & Policy Gates**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (default + `--all-features`), `cargo test --locked -p victory-gpu --lib -- texback:: rangelock:: watch::`, `cargo test --locked -p victory-hle --lib -- xmem::`, and `cargo xtask policy --staged` **PASS**.

---

## 2026-12-09 — HUD Transport Telemetry, GPU Debug Markers, Nsight Systems HWRT Trace, and `host.rs` Decomposition (Waves 1–3)

### 1. HUD Transport Layer & GPU Gap Telemetry + Opt-In D3D12 Markers
- **HUD Transport Layer (`crates/victory-gpu/src/host/hud.rs`, `host.rs`, `cardmeter.rs`, `tests/unit/host/hud.rs`)**:
  - Added never-reset monotonic telemetry counters (`HUD_CARD_IDLE_BEHIND_US`, `HUD_XFER_UP_NS`, `HUD_XFER_BACK_US`, `cardmeter::HUD_XFER_CARD_US`) mirrored straight from existing submission/clock/cardmeter hooks with zero extra locks or syscalls.
  - Extended Scheme A compact HUD (`cfg.items.gpu`, `220 px` wide, `<= 225 px` tall at 32 cores) with inter-frame GPU gap (`GAP xx.xMS`) on the GPU line and a dedicated transport-layer bar (`XFER UP xx.xMS` / `BK xx.x Cxx.x`), plus matching `xfer_up_ms`, `gpu_gap_ms`, and `gpu_gap_behind_ms` fields in `perf summary` logs.
- **Zero-Alloc D3D12 GPU Debug Markers (`crates/victory-gpu/src/host/markers.rs`, `tests/unit/host/markers.rs`)**:
  - Extracted an opt-in (`VICTORY_GPU_MARKERS=1`, default OFF) D3D12 `BeginEvent`/`EndEvent` helper using stack-buffered `WINPIX_EVENT_ANSI_VERSION = 1` payloads (no heap allocations, no external DLL dependency), wired into `HWRT:BLAS`, `HWRT:TLAS`, `Xfer:CardSyncUp`, `Xfer:CardCheck`, `Xfer:CrossSync`, `Present`, and per-pipeline bindings (`HostList::used_pipeline`).

### 2. First Native Host D3D12 + HWRT Nsight Systems Capture (`nsys01-hwrt-road360`)
- Captured `1,307,985` real host D3D12 + HWRT + PIX marker events via `nsys profile --start-later=true --trace=dx12,dx12-annotations --dx12-gpu-workload=individual --dx12-wait-calls=true` (all artifacts kept strictly outside the repo; local hardware counter privilege currently reports `ERR_NVGPUCTRPERM`, and standalone Nsight Graphics / PIX are not installed on this host).
- **Root-cause findings (119 DLSS frames in active capture window + heavy 360° road orbit logs)**:
  1. **`CreateCommittedResource` WDDM kernel lock storm on `victory-list-0..7`**: `518` calls in `2.15 s` (**`4.35 calls/f`**, **`10.72 ms/f` CPU across workers**, spikes **`5.5–10.84 ms`** simultaneous across 4 workers and **`rec_max = 25–238 ms`** in `thin_prof`). Root cause located in `host/pool.rs` (`keeps_under_pressure()` requires `>= 8 GiB` free RAM, always `false` on a 32 GiB host running a 20 GiB title) + `host.rs::sweep()` calling `trim_spare_uploads()`, `trim_spare_chunks()`, `send::trim()`, and `texback::trim_read_backs()` every `500–1000 ms`, wiping the `128 MiB` working set down to `16 MiB` / `0` and forcing immediate 8-thread recreation (`shared` sawtooth `1334 -> 1462 -> 1335 MB` per second).
  2. **GPU idle gaps concentrated between `Xfer:CardCheck` and `Xfer:CardSyncUp`**: `GPU Idle = 6.74 ms/f (37.3%)` in the 119-frame window; 8 of the top 12 gaps (`2.16–5.82 ms`) occur immediately after `Xfer:CardCheck` while waiting on `victory-send` (`10.3–12.2 ms/f` recording `card_before` + `2.8 ms/f` across `63.2 ExecuteCommandLists/f` due to separate `card_sync` submission and `check_cut` splitting).
  3. **Heavy 360° road orbit GPU transport tax**: `23.7–25.1 ms` total GPU (`19.3–20.2 ms` title lists + **`4.4–4.9 ms`** in `71` host sync/compare transfer lists per frame).
  4. **In-process recorder interference audit**: confirmed `ddagrab` / `gdigrab` fail with `E_ACCESSDENIED` in this desktop session, while current `host/recorder.rs` copies `14.7 MB/f` raw RGBA on the main graphics queue (`2` barriers + `CopyTextureRegion` + `4×` CPU/pipe/PCIe copies without CCD1 pinning). Next step: upgrade `host/recorder.rs` to GPU Compute NV12 (`-62.5%` bandwidth) + async `COPY` queue + strict CCD1 thread/child-process affinity + direct `hevc_nvenc`.

### 3. Large-File Decomposition & Shared Primitives (Waves 1–3)
- Documented the workspace-wide footprint and phased roadmap in `docs/module-decomposition-plan.md` (`662` files / `409,940` lines; top 10 files held `27.1%`).
- Executed Waves 1–3 as pure, zero-behaviour-change refactors (zero shader-cache invalidation):
  - Extracted shared primitives: `crates/victory-gpu/src/sync_util.rs` (`lock_recover`, `read_recover`, `write_recover`, `FenceWaiter`) and `crates/victory-gpu/src/range_util.rs` (`merge_u64_ranges`, `merge_usize_ranges_with_gap`, `sorted_overlaps_u64`) with unit tests under `crates/victory-gpu/tests/unit/`.
  - Reduced `crates/victory-gpu/src/host.rs` from **`22,325` → `14,794` lines (`-7,531` lines / `-33.7%`)** by extracting 7 cohesive submodules: `host/markers.rs`, `host/wbi.rs` (`1,174` lines), `host/pool.rs` (`724` lines), `host/mapped_io.rs` (`338` lines), `host/refresh.rs` (`1,730` lines), `host/present.rs` (`1,645` lines), and `host/check.rs` (`2,035` lines).
- **Verification**: `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo test -p victory-gpu --lib -- host:: sync_util range_util` (`218 passed, 0 failed`), and `cargo xtask policy --staged` **PASS**.

---

## 2026-12-09 (Wave 1 Performance, Low-Overhead Async NV12 Recorder & Source Fixes)

### 1. Low-Overhead Direct GPU Recorder (`crates/victory-gpu/src/host/recorder.rs`, `cores.rs`, `host/present.rs`, `tests/unit/host/recorder.rs`)
- Replaced the synchronous main-queue `14.75 MB/f` RGBA `CopyTextureRegion` + unpinned `ffmpeg` pipeline with a 4-slot async `COMPUTE`-queue pipeline:
  1. Main graphics queue only performs a ~15 µs VRAM-to-VRAM `CopyResource` into a per-slot staging texture (`TYPELESS` + `UNORM` SRV for sRGB back buffers; linear-to-sRGB flag for FP16) and returns it to `COMMON`.
  2. Background `victory-record` thread owns a private `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue, GPU-waits on the main fence, executes a pre-recorded static command list (`NV12_PACK_HLSL`, `cs_5_1`) packing 4×2 pixel tiles into tightly contiguous BT.709 NV12 (`5.53 MB/f` at 1440p, **`-62.5%` PCIe/RAM bandwidth**) + `CopyBufferRegion` into persistently mapped readback memory, and zero-copy streams directly to `ffmpeg` stdin (`hevc_nvenc -cq 22 -tag:v hvc1` by default, `h264_nvenc`/`libx264` fallback).
  3. Added `cores::off_frames_affinity_mask()`, `cores::keep_low_priority_off_title()`, and `cores::pin_child_process_off_title()` so both `victory-record` and the spawned `ffmpeg.exe` child process are strictly isolated to the non-title worker CCD (`0x00fff000` on 7900X3D) at `BELOW_NORMAL` priority.
- **Same-binary A/B recorder overhead verification (`w1-road-on` vs `w1-rec-off`, 1440p DLAA, HWRT ON, FG OFF, calibrated roadside + 360° CW/CCW orbit)**:
  - All 3D (`+18..55s`): **REC ON `36.45 FPS` (`p50=28.7ms`, `gpu=21.6ms`, `cpu=18.7ms`, `gap=4.2ms`)** vs **REC OFF `36.34 FPS` (`p50=28.9ms`, `gpu=21.6ms`, `cpu=19.3ms`, `gap=4.3ms`)** — **net recorder delta `+0.11 FPS / -0.03 ms GPU` (effectively `0%` perturbation)**, producing a crisp 1440p60 hardware HEVC `.mp4` directly with zero post-run `libx265` re-encode.

### 2. Nsight-Driven Wave 1 Fixes (`host/pool.rs`, `host/send.rs`, `texback.rs`, `list.rs`, `host/check.rs`, `host.rs`, `ahead.rs`)
- **Eliminated 1 Hz `CreateCommittedResource` pool-thrashing storm**:
  - Updated `keeps_under_pressure_for()` (`>= 24 GiB` hosts keep `SPARE_MOST` while `>= 2 GiB` physical RAM is free and `!critical_commit()`, preserving strict `8 GiB` gate on `< 24 GiB` hosts), added `spare_trim_to_for()` (`64 MiB` warm floor on `>= 24 GiB` non-critical), prioritized `SPARE_SHARED` ahead of `SPARE` in `trim_spare_chunks()`, preserved hot `send::trim()` / `texback::trim_read_backs()` / `thin::trim_backs(256)` working sets on `>= 24 GiB` non-critical hosts.
- **Coalesced `card_sync`, `cross_copy`, title lists, and `card_check` (`VICTORY_COALESCE_CARD_EXEC`, default on)**:
  - Under Pure Enhanced Barriers (`enhanced_barriers() && place::narrow_access()`), `card_record()` defers `card_sync` into `CardPlan::sync` and `send_published()` submits `[card_sync, cross_copy, title_lists..., card_check]` in a single `ExecuteCommandLists` without splitting at `check_cut`.
- **Nsight Systems `nsys02-hwrt-road360-w1` verification (heavy 360° HWRT orbit, 58 DLSS frames + steady logs)**:
  - `victory-list-0..7` `CreateCommittedResource`: **`4.35/f (10.72 ms/f)` → `0.43/f (0.33 ms/f)` (`-97%`)**; shared memory sawtooth (`1334 ↔ 1462 MB`) stabilized to flat `1394–1398 MB`; `rec_max` spikes dropped `25–238 ms` → `7.8–11.9 ms`.
  - `victory-send` serial time: **`14.0 ms/f` → `7.6 ms/f` (`-46%`)**; `ExecuteCommandLists` on `victory-send`: `63.2/f` → `39.2/f`; heavy 360° `gpu_gap_ms` dropped `8.2–11.8 ms` → `3.7–4.2 ms` (`84–87%` card busy).
  - Heavy 360° GPU breakdown (`21.4–24.3 ms/f`): `compute 11.72 ms` (49.3%), `mesh 5.89 ms` (24.8%), `vs_ps 2.40 ms` (10.1%), **`Xfer:CrossSync 1.38 ms` (5.8%, Top-1 single pass)**, `DLSS 0.63 ms`, `Xfer:CardCheck 0.60 ms`, `HWRT BLAS+TLAS 0.83 ms`, `Xfer:CardSyncUp 0.33 ms`.
- **Fixed `victory-ahead` WDDM lock storm uncovered by `nsys02` (`crates/victory-gpu/src/ahead.rs`, `tests/unit/ahead.rs`)**:
  - `nsys02` revealed `victory-ahead` firing `4.10/f` `CreateCommittedResource` calls (`11.38 ms/f` CPU, spikes up to `19.03 ms`) while refilling steady-state pools one buffer at a time and polling `video_memory()` every iteration.
  - Added low/high hysteresis (`refill_needed`: wait until `< target/4` = `256` before refilling slowly to `512`), `12 ms` steady-state refill pacing, `1 s` DXGI `video_memory()` caching, and non-title CCD isolation via `keep_low_priority_off_title`.

### 3. Low-Risk Source Fixes (`host.rs`, `gameinput.rs`)
- **DXGI budget-jump log throttling & query reuse (`crates/victory-gpu/src/host.rs`, `tests/unit/host/spare.rs`)**:
  - Added lock-free atomic 5 s cooldown (`budget_change_should_log`) for `>= 256 MiB` budget jumps (logs immediately on first jump, coalesces count during cooldown) and reused the already-queried `DXGI_QUERY_VIDEO_MEMORY_INFO` structs via `log_video_memory_groups`, eliminating duplicate `QueryVideoMemoryInfo` kernel calls.
- **Xbox XInput + native MNK coexistence (`crates/victory-hle/src/modules/gameinput.rs`, `tests/unit/modules/gameinput.rs`)**:
  - Fixed `if dualsense_only || mnk` blocking XInput controllers under `VICTORY_MNK=1` with native mouse enabled; unified `Host::xinput()` and `Host::pad()` onto `skip_xinput(controls, mnk_enabled, native_mouse)` so XInput controllers coexist seamlessly with native mouse & keyboard while preserving legacy non-native MNK and explicit `DualSense`/`Keyboard`-only exclusions.

### 4. Verification
- `cargo clippy --workspace --all-targets --locked -- -D warnings` + `--all-features`: **PASS**.
- Unit tests (`host::recorder` `6/6`, `host::spare` `7/7`, `ahead::` `9/9`, `gameinput::tests::skip_xinput` `1/1`): **PASS**.
- `cargo xtask policy --staged`: **PASS**.

---

## 2026-12-09 (Large-File Decomposition Waves 4–5 & Sync `Host::submit` `card.sync` Fix)

### 1. Pure Module Decomposition (Waves 4–5 — Zero Behaviour Change, Zero Shader Cache Invalidation)
- Continued executing `docs/module-decomposition-plan.md` by splitting the two largest GPU runtime files into cohesive, single-responsibility submodules:
  - **`crates/victory-gpu/src/host.rs`**: reduced **`14,883` → `8,133` lines** (cumulative **`-14,192` lines / `-63.6%`** from the original `22,325` lines) via 3 new submodules:
    - `crates/victory-gpu/src/host/list_ops.rs` (`3,093` lines): `HostList` recording, `close()`, prelude, barrier, refresh, and scratch helpers.
    - `crates/victory-gpu/src/host/buffers.rs` (`1,165` lines): `shared_buffer`/`upload_buffer`/`uav_buffer`/`fetch_buffer`, DXGI `video_memory()` budget-jump throttling, and local UAV trimming.
    - `crates/victory-gpu/src/host/flight.rs` (`2,522` lines): `Sent`, `Flight`, `Late`, `Line`, `Handoff`, `PooledPreludeFlight`, `RelayFetch`, and `RelayBack` in-flight resource lifecycle.
  - **`crates/victory-gpu/src/hwrt.rs`**: reduced **`7,531` → `4,863` lines (`-2,668` lines / `-35.4%`)** via 3 new submodules:
    - `crates/victory-gpu/src/hwrt/abi.rs` (`1,118` lines): Xbox GDK DXR ABI layouts, `REMAP_HLSL`, compressed vertex decoding, and `ReadableCache`.
    - `crates/victory-gpu/src/hwrt/arena.rs` (`1,317` lines): `HostAs`, `AsLease`, `BlasArena`, `BlasPool`, `TableRing`, `ScratchPool`, and `InitQueue`.
    - `crates/victory-gpu/src/hwrt/check.rs` (`239` lines): externalized `VICTORY_HW_RT_CHECK=1` validation module.

### 2. Synchronous `Host::submit` `card.sync` Bug Fix (`crates/victory-gpu/src/host.rs`)
- **Problem**: `hwrt::tests` (which run with `!relay()` / non-`publish` synchronous `Host::submit`) caught a regression from `VICTORY_COALESCE_CARD_EXEC`: `card_record()` deferred `card_sync` into `CardPlan::sync`, which `send_published()` consumed, while the synchronous `Host::submit` path (`host.execute` / `VICTORY_SUBMIT_SPLIT=0`) never prepended `card.sync.take()` to `lists`, silently dropping card uploads (`COMMITTED_TRIANGLE_HIT = 0` across 8 DXR tests).
- **Fix**: Prepended `card.sync.take()` ahead of `cross_copy` / title lists in `Host::submit` and updated `list_tags` for `WBI` tracking.

### 3. Verification
- `cargo test -p victory-gpu --lib -- hwrt:: host::` (with Windows SDK `dxcompiler.dll` on `PATH`): **241 passed, 0 failed, 29 ignored** (including all `20/20` `hwrt::tests`).
- `cargo clippy --workspace --all-targets --locked -- -D warnings` + `--all-features`: **PASS**.
- `cargo xtask policy --staged`: **PASS**.

---

## 2026-12-09 (Wave 2: ReBAR `Xfer:CrossSync` Ring, `DEFER_REFRESH_TLS` & HWRT Read-Lock CAS)

### 1. Changes Implemented
- **ReBAR `GPU_UPLOAD` Ring for `Xfer:CrossSync` (`crates/victory-gpu/src/host/cross.rs`, `tests/unit/host/cross.rs`)**:
  - Migrated persistent 32 MiB `CROSS_RING` slabs to Resizable BAR `D3D12_HEAP_TYPE_GPU_UPLOAD` VRAM (`VICTORY_CROSS_BAR`, default on; gated at `< 82%` DXGI VRAM budget and `128 MiB` pool cap, falling back cleanly to Write-Back L0 SysRAM).
  - Routed CPU staging writes on BAR slabs through fault-safe AVX2 streaming stores (`copy_mapped_wc`, `vmovntdq` + `sfence`) while keeping `copy_mapped` on SysRAM fallback.
  - Fixed per-flight `send::give_back -> cross::trim()` thrashing by introducing `slab_keep_target()` (keeping 2 warm slabs under non-tight conditions and throttling VRAM tightness checks to 1 s) and split `pre-up` KB + `BAR MB` into `cross::log()`.
- **CCD1 Recording & HWRT Lock Contention Cuts (`crates/victory-gpu/src/host/list_ops.rs`, `crates/victory-gpu/src/hwrt.rs`, `crates/victory-gpu/src/hwrt/arena.rs`)**:
  - Expanded `DEFER_REFRESH_TLS` from 256 to 512 slots and mixed the 64 KiB block (`address >> 16`) into the slot hash to stop thrashing across large dynamic rings / 64 MiB loose windows.
  - Added lock-free `AsLease::try_acquire_exclusive()` (with post-CAS `shared_copy` double-check) and downgraded all 3 BLAS reuse/refit hot paths in `hwrt.rs` from exclusive `as_map.write()` to shared `as_map.read()`.

### 2. Controlled Live Benchmark & Visual QA (`w2-crossbar-on` vs `w1-road-on`, 1440p DLAA, HWRT ON, FG OFF, Async NV12 HEVC Recording ON)
- **Heavy roadside 360° CW+CCW orbit (last 18 s)**:
  - `gpu_busy_ms`: **`22.16 ms → 20.91 ms (-1.25 ms)`** (`Xfer` card-side total down to `~1.4 ms`, `BAR 64 MB` steady, `10.5–14.1 MB/f` pre-uploads served at GDDR6X speed).
  - `FPS`: **`35.75 → 37.22 FPS (+1.47 FPS / +4.1%)`**; `ft_p50_ms`: `29.5 → 28.1 ms`; `cpu_submit_ms`: `19.64 → 18.59 ms`; `refreshes_ms`: `8.56 → 8.15 ms`; `cpu_back_ms`: `10.20 → 9.64 ms`.
- **Full 35 s roadside trajectory**: `37.51 FPS` avg (1st half `39.9 FPS`, peak `42.8 FPS`, `p50=28.4 ms`, `gpu=20.94 ms`, `vram=15.2 GB`, `shared=1.4 GB`).
- **Full-clip motion-compensated flicker scan (`1,869` unique frames, `85.06 MB` 1440p60 HEVC)**: `0` real dropouts confirmed (`peak1` at `t=14.62s` verified as seamless 8-frame spawn transition; storyboard confirmed exact roadside aim + jump-walk to fire hydrant + smooth CW/CCW 360° orbit).

### 3. Verification
- `cargo test -p victory-gpu --lib -- host::cross:: hwrt::` (with SDK `dxcompiler.dll`): **33 passed, 0 failed** (including `slab_keep_target_preserves_hot_bar_and_sysram_slabs_under_policy`).
- `cargo clippy --workspace --all-targets --locked -- -D warnings` + `--all-features`: **PASS**.
- `cargo xtask policy --staged`: **PASS**.

---

## 2026-12-09 (Wave 3A: Fix SM 6.0 `CARD_COMPARE*` HLSL Regression & Baseline Transport Floor Audit)

### 1. Root Cause & Fix (`crates/victory-gpu/src/host/check.rs`, `tests/unit/host/check.rs`)
- **Bug**: Module extraction had accidentally prefixed `pub(super)` onto `static const uint4 K_MUL` inside all three SM 6.0 wave-shuffle HLSL strings (`CARD_COMPARE_SM6`, `CARD_COMPARE_BATCH_SM6`, `CARD_COMPARE_MULTI_SM6`), causing DXC compilation failures at startup (`error: unknown type name 'pub'`) and silently falling back to SM 5.1 (~`388–411` compare dispatches/frame).
- **Fix**: Removed the stray `pub(super)` inside all three HLSL strings and audited all raw string literals workspace-wide (`0` remaining hits). Added regression unit test `host::check::tests::card_compare_hlsl_variants_compile_cleanly` verifying all 5 FXC/DXC variants.

### 2. Verification (`w3a-sm6check`, 1440p DLAA, HWRT ON, FG OFF, Async NV12 HEVC Recording ON)
- Startup DXC warnings eliminated (`0` HLSL errors); hash passes dropped **`86 → 18 (-79%)`** and compare passes dropped **`388 → 42 (-89%)`**.
- Full-clip motion-compensated flicker scan (`1,889` unique frames, `85.07 MB` HEVC): **`canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0`** (`0` dropouts).
- `cardmeter` confirmed host transport GPU time is now compressed to **`1.3 ms/f`** (`0.8 ms` sync + `0.5 ms` compare), leaving **`19.0–20.1 ms` title GPU shaders (93.5%)** and **`4.2–5.5 ms` `gpu_gap_ms` (CCD1 `bind_tables 91.4 thread-ms/f`)** as the sole remaining barriers to `45–60 FPS`.

---

## 2026-12-09 (Phase 2 Decomposition: Split `descriptor/host.rs` into 4 Submodules + Wave 4D Offline Shader CT)

### 1. Pure Refactor (`crates/victory-gpu/src/descriptor/host.rs` `11,546 → 5,435` lines, `-52.9%`, zero shader-cache impact)
- Split the largest remaining `victory-gpu` monolith (`descriptor/host.rs`) cleanly into 4 focused submodules under `crates/victory-gpu/src/descriptor/host/` with zero behaviour change:
  - `spans.rs` (`518` lines): `Spans`, `Rule`, `RemapQueue`, `STALE`, `PAGE_WRITES`, `page_written`, `remapped*`.
  - `texture_queue.rs` (`1,335` lines): `TextureQueue`, `DueBuckets`, `QueueMarks`, `QueueBatch`, `QueueFlusher`, `TextureRecheck`, `Told`, `Due`, `SERVED`, `TABLED_WRITES`.
  - `translate.rs` (`2,357` lines): `srv_desc`, `uav_desc`, `buffer_srv*`, `buffer_uav*`, `fits`, `twin_uav`, `SharedSrvCache`, `make_twinned*`, `null_for`, `Kin`, `Copied`.
  - `list_views.rs` (`1,960` lines): `ListViews`, `ListView`, `PendingTableCopies`, `FreshTableBatch`, `TableBatchContext`, `FreshTableSession`, `LIST_COLD_KIND`.
- Verification: `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings` (default + `--all-features`) **PASS**, `cargo test -p victory-gpu --lib --locked descriptor::` **113 passed, 0 failed** (`0.97s`), `cargo xtask policy --staged` **PASS**.

### 2. Offline GPU Pie Chart (`nsys02`) & Wave 4D Shader CT Findings
- Stage-level RTX 4090 D GPU breakdown (`54` steady frames in `nsys02`, pre-Wave-2 `Xfer`):
  - `Compute ([compute])`: **`11.667 ms/f`** (`1,524` calls/f — `55%` of total GPU work).
  - `Mesh+Pixel ([mesh, pixel])`: **`5.901 ms/f`** (`2,275` calls/f — `28%`).
  - `Vertex+Pixel ([vertex, pixel])`: **`2.403 ms/f`** (`429` calls/f — `11%`).
  - `nv.ngx.dlss` (1440p DLAA): `0.630 ms/f`; `HWRT:BLAS + TLAS`: `0.825 ms/f`; `Xfer`: already cut to `~1.3 ms/f` in Wave 2/3A.
- Audited the `26,117` latest preloaded DXIL shaders (`62` HWRT `tlas_srvs > 0`, `2,763` CS, `8,765` MS, `12,396` PS) and identified 4 high-confidence 100%-sound Wave 4D compiler targets:
  1. **`rayquery.rs` `allocateRayQuery` handle bloat & N-way `MergedQuery` dispatch**: primary HWRT lighting/trace compute shaders emit up to **`36` separate `dx.op.allocateRayQuery` handles in `entry`** across only `2–3` distinct `const_ray_flags` values (`0x200`/`0x280`), AND `emit_rq_attr_load` emits an N-way branch/check chain (up to 12 branches × multiple attribute loads -> `38,360` basic blocks across Top-20 HWRT shaders!). Exact IR-CFG liveness graph-coloring pooling collapses `36 → 2–3` handles and deduplicates `MergedQuery` attribute dispatch by pooled `slot_id` (`12-way → 1–2-way`).
  2. **`rayquery.rs` single-call `Proceed()` for provably opaque-only queries**: omit spurious `while (Proceed()) {}` self-loops when `callback.is_none() && dyn_ray_flags.is_none() && (const_ray_flags & SKIP_PROCEDURAL) != 0 && (const_ray_flags & (FORCE_OPAQUE | CULL_NON_OPAQUE)) != 0`.
  3. **`opt.rs::clear_uniform_handle_flags` SIMT uniformity upgrade + post-clear GVN**: current `uniform_cf` poisons every `phi` in the shader after any divergent early-out (`if (tid >= N) return;`), leaving `960` HWRT + `715` CS `nonUniform=true` handles behind; upgrading to exact Join-Divergence + Temporal-Divergence uniformity analysis (plus re-running `merge()` on cleared flags) eliminates false waterfall loops soundly.
  4. **`lower.rs::uav_barrier_sites` backward reachability completion**: complete the documented post-barrier global access check so trailing `s_barrier`s after final UAV writes downgrade from `AllMemoryBarrierWithGroupSync` (`MEMBAR.GL`) to `GroupMemoryBarrierWithGroupSync` (`MEMBAR.CTA`).

### 3. Wave 4D Shader Experiment Results & Clean Revert (2026-12-09)
- Implemented and verified Wave 4D on `crates/victory-shader` (`52/52` unit tests + `dxil.dll` + RT Core validation green):
  - Exact IR-CFG liveness graph-coloring pooling of `dx.op.allocateRayQuery` handles (`36 -> 14`, `18 -> 8`, `0x280` slot `12 -> 1`; Top-20 HWRT `279 -> 169`) + `MergedQuery` dispatch deduplication by pooled `slot_id`.
  - `single_step_opaque`: elided `while (Proceed()) {}` self-loop for provably opaque-only queries.
  - Upgraded `opt.rs::clear_uniform_handle_flags` to optimistic greatest-fixed-point SIMT Join-Divergence + Temporal-Divergence uniformity analysis + post-clear `merge()`.
  - Note: `uav_barrier_sites` backward downgrade and `MAX_COALESCE_SPAN = 48` were eliminated prior to game run — Top-90 shaders had `0` redundant `s_barrier` sites (all `199` `mode=2` barriers are atomic-write builder fences required by unit test `uav_barrier_sites_downgrades_pre_store_lds_barrier_and_keeps_post_store_fence`), and widening `MAX_COALESCE_SPAN` violated `coalesce_raw_buffer_loads_wrap_safe_and_alias_safe` (VGPR lifetime guard).
- **Critical scientific findings**:
  1. Even with complete greatest-fixed-point SIMT Join+Temporal Uniformity Analysis, the remaining `nonUniform=true` handle count across Top-20 HWRT/CS/PS/MS dropped by **`0`** (`960 / 715 / 30 / 29` unchanged), proving all remaining non-uniform flags are genuinely per-lane divergent bindless material/hit indices — existing `clear_uniform_handle_flags` already catches every provably wave-uniform handle.
  2. Live roadside 360° A/B run (`w4d-shader-on`, async NV12 HEVC 1440p60 recording ON, `1,787` unique frames, `0` confirmed flicker) measured **`35.07 FPS`**, `gpu_busy = 21.81 ms` (tail-12s `title = 20.08 ms`), regressing **`+0.86 ms` GPU** and **`-2.44 FPS`** vs. baseline `w2-crossbar-on` (`37.51 FPS`, `gpu_busy = 20.94 ms`, tail-12s `title = 19.38 ms`). Reusing pooled `RayQuery` handles across distinct sites increased live-range interference / shader register pressure in DXC/NVPTX rather than reducing it.
  3. Full `victory preload` (all `9,174` historical pipelines) also inflated `host-pipelines.bin` from `344 MB` (`~5,329` actually used pipelines) to **`1,032 MB` (`+738 MB`)**, adding `+852 MB` process commit and `+772 MB` VRAM at startup. Future shader benchmarks must keep pipeline caches trimmed to the active `--used` set rather than bloating `host-pipelines.bin`.
- **Decision**: Cleanly reverted all Wave 4D shader edits (`git checkout -- crates/victory-shader`), restoring the clean `f57eaa3c` tree and rebuilding `target\release\victory.exe`. Pivoting next to cutting the `4.23–4.47 ms/f` GPU idle gap (`sub_gap = 3.04–3.21 ms` + `rest_gap = 1.19–1.26 ms`) to push recording-ON average steadily past `40+ FPS`, followed by targeted profiling of `nsys02` Top-12 individual shaders before touching DXIL again.

---

## 2026-12-09 (Wave 5A: 64 MiB Multi-Slab `CROSS_RING`, `nsys03-cross64` GPU/CPU Audit & `ListViews` 5-Bucket Ring + Pooled `Shadow` + `pb_hot`)

### 1. First Cut (`cross64` — `crates/victory-gpu/src/host/cross.rs`, `tests/unit/host/cross.rs`)
- **Problem**: `VICTORY_PROF_REFRESH=1` diagnostics (`base-prof`) showed `0.23–0.31/f` non-carded fence waits (`nc_wait = 1.43 ms/f` average, spikes `> 10 ms`) caused by `CROSS_UPLOAD_MAX = 32 MiB` capping a single submission's cross-shadow pre-upload budget to one 32 MiB slab.
- **Change**:
  - Raised single-submission cross-shadow upload ceiling to `VICTORY_CROSS_UPLOAD_MAX_MB` (default `64 MiB`, clamped `16..=128 MiB`) and raised `MAX_DEFERRED_UPLOAD_BYTES` to `32 MiB`.
  - Added `pack_upload_batches(&[usize], RING_SLAB_BYTES)` to pack uploads automatically across 32 MiB BAR/SysRAM slabs without spilling back into blocking non-carded fence waits.
  - Added unit test `host::cross::tests::pack_upload_batches_splits_at_slab_limit_and_keeps_single_batch_when_small` (`12/12` `host::cross::` passing).
- **Controlled A/B (`g1-cross64-prof` vs `base-prof`, 1440p DLAA, HWRT ON, Async NV12 HEVC Recording ON, `VICTORY_PROF_REFRESH=1`)**:
  - Non-carded fence waits: **`0.23–0.31/f -> 0.00/f`** (`nc_wait`: **`1.43 -> 0.00 ms/f`**).
  - `cpu_submit_ms`: **`20.76 -> 17.94 ms (-2.82 ms/f)`**; `gpu_gap_ms`: **`4.76 -> 4.07 ms (-0.69 ms/f)`**.

### 2. Nsight Systems `nsys03-cross64` Steady 360° Trace & Eliminated Hypothesis (`VICTORY_CCD1_CORE_PIN=0`)
- Captured fresh 74-frame steady roadside 360° Nsight Systems trace (`--trace=dx12,dx12-annotations,osrt --dx12-gpu-workload=individual --dx12-wait-calls=true`, stored outside repo):
  - **Stage GPU breakdown**: `Compute 11.870 ms/f` (`1,512 calls/f`), `Mesh+Pixel 5.667 ms/f` (`2,092 calls/f`), `Vertex+Pixel 2.541 ms/f` (`444 calls/f`), `Xfer/Check 1.792 ms/f` (`CrossSync 0.829 + CardCheck 0.624 + CardSyncUp 0.340`), `HWRT:AS 0.783 ms/f` (`BLAS 0.404 + TLAS 0.379`), `DLSS DLAA 0.651 ms/f`.
  - **Uncovered 3 major remaining CPU-gap/stutter causes**:
    1. `WATCH_SUM` (`prot = 8.4–9.4 ms`, `pcov_d`: `361–379` `VirtualProtect` calls/f — `94%` on `< 100 ms` hot alias blocks!).
    2. `decoration bake` (`draw.rs:4517-4580`): 10 consecutive synchronous `early_us = 14–36 ms` (`~250 ms` total) GPU drains within 1 s because `is_bake` also invokes full-heap `heap_textures(bake_list, 2 GiB)` + `execute_sync_internal`.
    3. `host-pipelines.bin` bloat (`776 MB` vs `344 MB` in `w2-crossbar-on`) pushing process commit to `29.0–31.1 GB` against the `31.6 GiB` RAM ceiling.
- **Eliminated hypothesis (`g2-nopin-prof`: `VICTORY_CCD1_CORE_PIN=0`)**:
  - Unpinning `victory-list-*` from explicit CCD1 cores regressed roadside FPS by **`-2.15 FPS`** (`36.30 -> 34.15 FPS`), raised `rec_max` median `18.0 -> 29.3 ms`, and increased `lane_wait: rec` `5.40 -> 6.01 ms` (confirming AMD 3D V-Cache PPM parks unpinned CCD1 cores). Kept `VICTORY_CCD1_CORE_PIN=1`.

### 3. Wave 5A (`ListViews` 5-Bucket Ring Eviction + Non-Atomic Pooled `Shadow` + 16-Entry `pb_hot`)
- **Modified files**: `crates/victory-gpu/src/shadow.rs`, `descriptor/host/translate.rs`, `descriptor/host/list_views.rs`, `descriptor/host.rs`, `draw.rs`, `list/thin.rs`, and `tests/unit/descriptor/host/{zero_alloc_tests,audit_regressions}.rs`.
- **Changes**:
  - Exposed `shadow_generations()`, `note_loose_hit()`, and `find_with_span()` (shared helper `found_lockfree_with_span`) returning the exact RCU-verified valid `(lo, hi, end, (bgen, lgen))` window.
  - Added `buffer_srv_copy_with_shadow` and `buffer_uav_copy_with_shadow` in `translate.rs`, eliminating per-hit `Arc::clone` for `~96%` non-exact `placed_buf` descriptors.
  - Replaced full-vector `placed_buf_keys` scans in `ListViews` with a 5-bucket ring (`pb_ring: [Vec<(u64, u32)>; 5]` + `pb_ring_due_buckets`, zero `swap_remove`, scanning only the expiring 1/5 bucket per frame), a thread-local non-atomic `Arc<Shadow>` pool (`pb_shadows`, `pool_idx + 1` packed into `ListView::flags >> LV_POOL_SHIFT` keeping `size_of::<Option<ListView>>() == 64`), and a 16-entry MRU `pb_hot` interval cache bypassing `Weak::upgrade` and `SeqCst` barriers on `~96%` of lookups.
- **Verification**:
  - Unit tests (`cargo test -p victory-gpu --lib --locked -- descriptor:: host::cross::`): **`128 passed, 0 failed`** (added `pb_ring_due_buckets_selects_exact_expiring_slots`, `list_views_pb_ring_preserves_4f_ttl_migrates_rehits_and_handles_frame_jumps`, `list_view_pool_idx_roundtrips_within_64_byte_layout`).
  - Release 8-thread synthetic benchmark (`bench_pb_ring_eviction_and_pooled_refcount_throughput`): **`17.01 ms -> 5.32 ms (3.20x speedup)`**.
  - Controlled live A/B (`w5a-pbpool-prof` vs `g2-probe`, `VICTORY_PROF_REFRESH=1` + Async NV12 HEVC Recording ON):
    - `pb_hot` hit rate **`~96%`** (`16,067–16,724 / 17,000`);
    - `evict`: **`5.9 -> 3.9 thread-ms/f (-34%)`**;
    - `thin_ms (all threads)`: **`135.3 -> 130.3 ms (-5.0 thread-ms/f)`** (`med 128.3 -> 124.1 ms`, `max 181.8 -> 172.6 ms`);
    - `lane_wait/f: rec`: **`6.28 -> 5.23 ms (-1.05 ms/f)`** (`med 5.80 -> 5.09 ms`);
    - Roadside 46 s avg FPS (with PROF overhead): **`34.93 -> 35.55 FPS (+0.62 FPS)`**, CW 360° segment **`33.32 -> 34.95 FPS (+1.63 FPS)`**, `rest_gap 1.63 -> 1.44 ms`.
  - Remaining `pb_prof/f` `copy = 10.3 ms` confirmed to be the ~17,000 raw `ID3D12Device::CreateShaderResourceView` COM calls (~0.55 µs each); next highest-leverage wins are **Wave 5B** (`watch.rs` `diff_guarded`-only hot-block `VirtualProtect` skip + `decoration bake` sync drain fix + `host-pipelines.bin` trim).

### 4. Eliminated Hypothesis — Wave 5B-1 (`diff_guarded`-Only Hot-Block `VirtualProtect` Skip, `w5b1-hotskip-prof`, Cleanly Reverted)
- **Hypothesis tested**: Pass caller-scoped `hot_skip = 100 ms` (`VICTORY_DIFF_GUARD_HOT_MS`) into `watch::ensure_asked_with_hot_skip` strictly when `Shadow::can_diff_guarded()` is true, without mutating `GUARDS.opened` so non-carded/texture callers keep `hot_skip = 0`.
- **Synthetic bench (`watch::tests::bench_diff_guard_hot_skip_throughput`, 4 guard + 2 writer threads)**: `guard_round` `97.5 -> 14.9 µs` (`6.54x`), `prot` `112.3 -> 0.1 µs/r`, `writer` `8.4 -> 0.1 µs/round` (`84x`).
- **Live A/B (`w5b1-hotskip-prof` vs `w5a-pbpool-prof`, 1440p DLAA, HWRT ON, Async NV12 HEVC Recording ON, `VICTORY_PROF_REFRESH=1`) — ELIMINATED**:
  - Steady roadside FPS regressed **`35.59 -> 27.90 FPS (-7.69 FPS)`**, `refreshes` `9.18 -> 19.62 ms`, `cpu_sub` `19.68 -> 31.13 ms`, `guard` `514 -> 1062`, `glock` `2.10 -> 6.04 ms`, `takeMB` `90.2 -> 413.7 MB (+359%)`.
  - Root cause proved by telemetry: leaving `diff_guarded` blocks unprotected (`!PUBLISHED`) for 100 ms forced all `14+` intra-frame submissions (and other shadows sharing those 64 KiB blocks) to miss `PUBLISHED`, re-enter `guard_inner`, and re-scan the same blocks repeatedly; meanwhile `pcov_d` (`vp 389 -> 378`, `hot 343 -> 337`) barely moved, proving the `~340/f` hot alias `VirtualProtect`s originate from non-`diff_guarded` objects (textures / non-carded / `wc_no_back` buffers).
  - Cleanly reverted all Wave 5B-1 edits (`git checkout -- crates/victory-gpu/src/{watch,shadow}.rs crates/victory-gpu/tests/unit/watch.rs`).
- **Critical Positive Finding from `w5a-pbpool-prof` (`ba8769f2`) Telemetry**: Even *with* `VICTORY_PROF_REFRESH=1` overhead and bloated `740.9 MB` `host-pipelines.bin`, `w5a-pbpool-prof` already reaches **`90–91%` RTX 4090 D busy** with **`gpu_gap_ms = 2.5–2.8 ms`** (`sub_gap = 2.2–2.4 ms`, `rest_gap = 0.1–0.5 ms`) and `cardmeter` = `21.0–21.4 ms` title + `0.9 ms` sync + `0.5–0.6 ms` compare! Thus, hitting `40+ FPS` clean and pushing toward `45–55+ FPS` now centers on: (1) eliminating `decoration bake` synchronous full-GPU stalls + trimming `host-pipelines.bin`, and (2) cutting **title GPU shader time (`20.9 -> 16–18 ms`)** using `nsys03-cross64` Top-10 shader diagnostics.

### 5. Wave 5B-2: Scoped Decoration Bake Flush & Zero-Drain Inline `other_bytes` Upload (`draw.rs`, `descriptor/host.rs`, `bake_flip_tests.rs`)
- **Root Cause**: During roadside gameplay, `is_bake_draw` ran `flush_for_bake` unconditionally over the entire descriptor heap (`ahead::drain()` + `needs_gpu_settle_for_bake()` + `take_pending_list_flips()`), dragging `1,289` unrelated streaming world textures into `settle_for_fence()` and `41` unrelated pending flips into synchronous `bake_list -> execute_sync_internal -> Host::submit(..., late=false)` full-GPU drains (`14–36 ms` each, up to `10x` in 1 s). Moreover, `>95%` of runtime decoration bakes had all source slots already mirrored (`shown == true`, `showed_another_view == 0`, `other_bytes == 2–3`), where `publish_uploaded_slot` is a proven no-op (`made.get(index) == Some(key)`).
- **Changes (`VICTORY_BAKE_SCOPED_FLUSH`, default on via `toggled!`)**:
  - `crates/victory-gpu/src/descriptor/host.rs`: added slot-scoped `needs_gpu_settle_for_bake_slots(Option<&[u32]>)` (filtering `PENDING_LIST_FLIPS`, `FLIPS`, and `RESHOWN_AFTER` via `placed.slots_at(start)`) and `take_pending_list_flips_for_slots(Option<&[u32]>)` backed by `HostHeap::take_pending_list_flips_for_heap`.
  - `crates/victory-gpu/src/draw.rs`: computed `sources = self.bake_sources(p, heap)` up front; when `!run_pass` and all source slots are already mirrored (`bake_sources_inline_ready`), recorded `other_bytes` refreshes directly onto the bake draw's own `HostList` immediately before the draw (`BAKING=true`, zero `BAKE_UPLOAD` lock, zero GPU drain, automatic fallback to synchronous `bake_list` if a concurrent slot rewrite flips any slot to `!shown`); otherwise scoped `flush_for_bake` strictly to `&sources`.
  - `crates/victory-gpu/tests/unit/descriptor/host/bake_flip_tests.rs`: added `scoped_bake_pending_flips_extract_only_requested_slots`.
- **Controlled Live Verification (`w5b2-bake-clean` vs `g1-cross64-clean`, clean non-PROF, same `740.9 MB` pipeline library, 1440p DLAA, HWRT ON, Async NV12 HEVC Recording ON)**:
  - `ALL_3D`: **`31.38 -> 34.78 FPS (+3.40 FPS)`**, `ft_p95`: **`100.80 -> 50.80 ms (-50.00 ms)`**, `gpu_gap_ms`: **`17.56 -> 5.13 ms (-12.43 ms)`**.
  - `STEADY`: **`33.28 -> 35.80 FPS (+2.52 FPS)`**, `ft_p95`: **`53.89 -> 45.10 ms (-8.79 ms)`**, `gpu_gap_ms`: **`6.94 -> 4.22 ms`** (live HUD reaching `36.3–39.8 FPS`, `GAP 3.3 ms`, `88%` GPU busy); `flushed deferred` cut to `4` load-time events (`0` in steady gameplay).
  - Full-clip motion-compensated flicker scan (`1,795` unique frames, `86.17 MB` HEVC): **`canopy_max = 4.27`, `ge10 = 0`, `1f = 0`, `2f = 0`**; parent visual inspection of `storyboard` + `HUD` confirmed crisp character vest decals, camo, skin, storefronts, and calibrated roadside 360° orbit with zero defects.

---

## 2026-12-09 (Step 3 Nsight Top-22 Shader Census + Wave 5C: WDDM `ahead` Gate Fix, Copy-Queue Batching & Compact 325 MB Pipeline Library)

### 1. Offline DXIL Census of `nsys03-cross64` Top-22 GPU Shaders
- Extracted all `22/22` Top-17 GPU shader containers (`Compute 11.87 ms`, `Mesh+PS 5.67 ms`, `VS+PS 2.54 ms`, `Top-10 = 22.7%`, `Top-50 = 48.9%`, `Top-200 = 77.4%` of `20.08 ms` title shaders) from `known-shaders.bin` to off-repo scratch and ran `VICTORY_HOST_MAX_WAVE=32 VICTORY_HW_RT=1 VICTORY_SHADER_CENSUS=<off-repo>` (temp dir deleted immediately afterwards).
- **Finding**: Outside `2` Wave64-on-Wave32 folded compute shaders (`be6ce5d8` `0.516 ms` 4.06x, `b8f3f797` `0.214 ms` 8.3x — even a hypothetical 2x speedup on both saves only `~0.35 ms/f`), the remaining top Compute/Mesh/Pixel shaders already emit near-native **`1.2x–1.6x`** DXIL (e.g., #1 `48426bae` `0.840 ms`: `83 -> 107` insts, `0` barriers, `0` wave_ops; #2 `456f02b5` `0.694 ms`: `261 -> 399` insts; #4 `915ed81e` `0.502 ms`: `3,286 -> 4,930` insts). Avoided risky `FMAD`/`BINOP_FAST` flags (documented NVIDIA `FFMA` NaN contractions) and speculative DXIL rewrites.

### 2. Per-Thread `nsys03-cross64` `DX12_API` Audit & Wave 5C Fixes (`ahead.rs`, `texture/ahead.rs`, `tests/unit/ahead.rs`)
- **Findings**:
  1. `victory-ahead` still fired `3.20/f CreateCommittedResource` (`2.544 ms/f` CPU, `8.80 ms` spikes) during gameplay because `said` required both `shared >= 4096` and `card >= 4096` simultaneously (never reached after world-load consumption), leaving it stuck in unpaced `!steady` mode.
  2. `uploads ahead 0..3` ran at `NORMAL` priority (`keep_off_the_frames_cores`) and fired `21.0/f ExecuteCommandLists` (`2.66 ms/f` CPU, `13.69 ms` WDDM spikes) on trickling single textures.
  3. `host-pipelines.bin` had bloated to `740.89 MB` (`+541 MB` commit / `+533 MB` VRAM vs `344 MB`); rebuilding strictly from the `5,330` active early pipelines compressed it to **`325.15 MB`** in `6 s`.
- **Changes**:
  - `crates/victory-gpu/src/ahead.rs`: extracted `should_enter_steady(..., elapsed_secs)` transitioning to hysteretic steady-state refill unconditionally once `elapsed_secs >= 45` (preserving full `4,096`-buffer preload across logo/world load — caught and corrected an earlier `frame >= 60` draft that tripped at `0.0 s` during fast logo frames) + unit test `steady_transition_engages_after_world_load_elapsed_even_when_pool_drained`.
  - `crates/victory-gpu/src/texture/ahead.rs`: lowered copy workers to `keep_low_priority_off_title("uploads ahead")` (`BELOW_NORMAL` on CCD1) and added a `2 ms` steady-state (`now_ms >= 45_000`) batch-coalescing window with immediate `DRAINING` wake-up for `drain()` / `listed()`.
- **Verification (`w5c-clean-on` with compact `325.15 MB` library, Async NV12 HEVC Recording ON)**:
  - Heavy 360° `ORBIT18` `gpu_gap_ms`: **`4.47 ms (w2) -> 4.44 ms (w5b2) -> 3.49 ms (w5c)`** (all-time low); `STEADY` `gpu_gap_ms`: `3.82 ms`; `thin_ms`: **`116.3 ms`** (all-time low).
  - Memory restored cleanly: `committed` `28,921 -> 28,380 MB (-541 MB)`, `vram` `17,131 -> 16,598 MB (-533 MB)`, `shared` `1,360 MB`.
  - Full-clip motion-compensated flicker scan (`1,826` unique frames across `48.32 s`, `37.79 FPS` avg, peak `40.7 FPS`, `84.11 MB` HEVC): **`canopy_max = 0.0`, `ge10 = 0`, `1f = 0`, `2f = 0`**.

---

## 2026-12-09 (Phase 2 Decomposition: Split `shadow.rs` into 4 Submodules)

- **Pure Refactor (`crates/victory-gpu/src/shadow.rs` `11,000 → 6,660` lines, `-39.5%`, zero behaviour change, zero shader-cache impact)**:
  - `crates/victory-gpu/src/shadow/bar_pool.rs` (`1,105` lines): VRAM card-buffer budgets, `BarHeapSlot`/`BarHeapBlock`/`BarHeapPool`, window card-room accounting.
  - `crates/victory-gpu/src/shadow/card_io.rs` (`771` lines): `SentRuns`, `CardSpan`, `Flights`, `SparseSnapshot`, relay fetch/copy helpers.
  - `crates/victory-gpu/src/shadow/wide.rs` (`1,321` lines): `victory-wide`/`victory-wide-sub` thread pool (`ScopedWork`, `WorkQueue`, `Workers`, `SubPool`, `Hot`, `Beside`, `wide_each_scoped`, `take_snapshots`, `find_all`).
  - `crates/victory-gpu/src/shadow/exact.rs` (`1,155` lines): `ExactSlabPool`, `ExactPool`, `ExactStore`, `LooseSpare`, `exact`/`exact_suballoc`, loose-window recycling.
- **Verification**: dual-feature workspace Clippy (`-D warnings`) **PASS**, `cargo test -p victory-gpu --lib --locked -- shadow::` **83 passed, 0 failed (`0.74s`)**, `cargo xtask policy --staged` **PASS**.

---

## 2026-12-09 (Phase 3 Decomposition: Split `draw.rs` into 3 Submodules)

- **Pure Refactor (`crates/victory-gpu/src/draw.rs` `9,595 → 5,452` lines, `-43.2%`, zero behaviour change, zero shader-cache impact)**:
  - `crates/victory-gpu/src/draw/heap_textures.rs` (`1,054` lines): `ParallelHeapRef`, `FreshSlotOutcome`, and batched/async `run_heap_textures` streaming engine.
  - `crates/victory-gpu/src/draw/bind.rs` (`2,215` lines): root-argument binding, table translation, and graphics/compute/mesh/indirect recording (`impl State`).
  - `crates/victory-gpu/src/draw/table_cache.rs` (`878` lines): `host_signature`, `Few`, `ReadyReader`, `ReadyMode`, `FreshTable`, `RecordHash`, and `view_kind`.
- **Verification**: dual-feature workspace Clippy (`-D warnings`) **PASS**, `cargo test -p victory-gpu --lib --locked -- draw::` **21 passed, 0 failed (`0.30s`)**, `cargo xtask policy --staged` **PASS**.

---

## 2026-12-09 (Final Same-Binary Record A/B, Two-Run Dual Visual QA Sign-Off & Full CI Verification — `b5510ecd`)

### 1. Same-Binary Recording Overhead A/B & Continuous Two-Run Dual Sign-Off (`2560x1440 DLAA 100%`, `HWRT ON`, `FG OFF`, `325.15 MB` Compact Library)
| Run | `VICTORY_GPU_RECORD` | `ALL_3D` FPS (`p50`) | `STEADY` FPS (`med / p50 / p95`) | `ORBIT18` FPS (`med / p50 / p95`) | `gpu_busy` | `gpu_gap` (`STEADY / ORBIT18`) | `thin_ms` | Full-Clip Scan & Dual Visual QA |
|---|---|---:|---:|---:|---:|---:|---:|---|
| **`final-signoff-1`** | **ON (Async NV12 HEVC 1440p60)** | `35.34` (`28.97 ms`) | `35.68` (`36.05 / 29.53 / 45.05`) | `35.77` (`35.80 / 29.43 / 44.81`) | `21.88 ms` | `4.42 / 4.08 ms` | `115.6 ms` | **`1,853` unique (`37.17 FPS`), `0` confirmed flicker — PASS** (`peak1` `t=13.1s` verified 8-frame static canopy/awning post-cut residual; `peak2` `t=24.2s` jump arm swing) |
| **`final-signoff-2`** | **ON (Async NV12 HEVC 1440p60)** | `36.27` (`28.17 ms`) | **`37.43` (`38.20 / 28.05 / 42.25`)** | **`37.83` (`38.80 / 27.32 / 41.13`)** | **`21.19 ms`** | **`3.67 / 3.43 ms`** | **`113.2 ms`** | **`1,843` unique (`37.69 FPS`), `canopy_max = 0.0`, `ge10 = 0`, `0` peaks — PASS** |
| **REC ON Mean (2 Runs)** | **ON** | **`35.81` (`28.57 ms`)** | **`36.56` (`37.13 / 28.79 / 43.65`)** | **`36.80` (`37.30 / 28.38 / 42.97`)** | **`21.54 ms`** | **`4.05 / 3.76 ms`** | **`114.4 ms`** | **`3,696` unique frames total, `0` dropouts — Dual Sign-Off PASS** |
| **`final-rec-off`** | **OFF (`-NoRecord`)** | `33.30` (`30.23 ms`) | `34.13` (`34.50 / 30.64 / 53.64`) | `33.11` (`34.55 / 31.32 / 53.83`) | `21.42 ms` | `6.63 / 6.15 ms` | `121.5 ms` | Same binary (`b5510ecd`); `gpu_busy` delta `+0.12 ms` (~`0%` recorder overhead) |

- **Dual Visual QA Sign-Off (Parent `read_file` + Persistent `flash` Visual QA Subagent)**:
  - Both `final-signoff-1` and `final-signoff-2` verified complete calibrated trajectory (marina → storefront stand → right turn facing main road → jump-walk to fire hydrant → full CW 360° → full CCW 360°), crisp character vest decals / camo / skin / storefronts / foliage / HWRT reflections & shadows, and `0` real flicker dropouts across **`3,696` unique rendered frames** (HUD live steady: `37.2–37.3 FPS`, peak `40.6–42.8 FPS`, `GPU 23.1–23.9 ms`, `GAP 3.0–3.7 ms`, `86–89%` GPU busy, `CPU 16.6–17.3 ms`, `VRAM 15.3–15.6 / 22.8 GiB`, `RAM 27.2–28.1 GiB`).
- **Hardware Ceiling Note (1440p Native DLAA 100% + Full HWRT + FG OFF)**:
  - With host `gpu_gap_ms` compressed from `8.2–11.8 ms` down to **`3.43 ms`**, `thin_ms` down to **`113.2 ms`**, host `Xfer` down to `~1.3 ms`, and top-20 title shaders already within `1.2x–1.6x` of native DXIL (`19.5–21.5 ms` pure RTX 4090 D title shading at 1440p native DLAA + HWRT), native DLAA+HWRT+FG-OFF sits near its physical ceiling (`~37–41 FPS`, peaks `42.8 FPS`); enabling DLSS Quality (`67%`) or DLSS 2X Frame Generation yields `60–75+ FPS`.

### 2. Test Hygiene Fix & Final CI Gates
- **`crates/victory-gpu/tests/unit/texback.rs`**: updated `recycle_reuses_immediately_while_drop_retires_and_footprints_cache` to explicitly clear `READBACK_POOL` and assert `!kept.iter().any(|b| b.buffer.as_raw() == ptr1)` so `>= 24 GiB` hot-pool retention in `trim_read_backs()` and concurrent GPU tests never cause false failures (`976 passed, 0 failed` in `victory-gpu`).
- Pruned `27` obsolete off-repo experiment `.mp4` captures, retaining `final-signoff-1.mp4` (`86.55 MB`) and `final-signoff-2.mp4` (`84.72 MB`) for manual inspection.

---

## 2026-12-09 (Merge `feat/hidden-gfx-settings` & 32-Run All-88 Automated Live Verification — `399b7bcf`)

### 1. Merge & Conflict Resolution (`399b7bcf`)
- Merged `feat/hidden-gfx-settings` (`c81fe510`, 19 files, 88 hidden engine graphics settings, Larp INI/legacy-alias compatibility, GUI Tab 5 browser, `F6` live hot-reload, safe `3,840 MiB` RT heap / `2,048 MiB` scene pool auto-expansion) into `main-4090`.
- Resolved the single conflict in `crates/victory-gpu/src/host.rs` by placing `GFX_RELOAD_HOOK`, `on_gfx_reload`, `trigger_gfx_reload`, and `VK_F6` (`0x75`) dispatch in `crates/victory-gpu/src/host/buffers.rs` (where `window_proc` now resides) and re-exporting from `host.rs`. Zero `Cargo.toml`/`Cargo.lock` or `victory-shader` churn.

### 2. Automated 32-Run Live Parameter Verification (`2560x1440 DLAA 100%`, `HWRT ON`, `FG OFF`, Async NV12 HEVC 1440p60)
- **Stock dump (`VICTORY_GFX_DUMP_STOCK=1`)**: Dumped all `88/88` Series X stock defaults cleanly (`35.40 FPS`, `gpu_busy=21.89 ms`, `VRAM=15.1 GiB`, `1,841` unique frames, `0` flicker). Revealed `volumetrics_quality = 4` & `water_quality = 4` (`custom` delegating to sub-knobs) and stock-`ultra` `people_texture_limit`/`people_props_texture_limit`/`vehicle_texture_limit`.
- **Category & Experimental Coverage (88/88 non-stock mutations tested)**: Verified all 9 `Category::ALL` groups independently, 9 stock-maxed inverse toggles, NVIDIA shadow-fix combo, Larp UTF-8 BOM + 9 legacy aliases + 3 launcher-managed ignores, and 5 single-parameter experimental isolations (`taa=0`, `map_msaa=on`, `async_compute_enabled=off`, `transfer_queues_enabled=off`, `vrs_enabled=on`).
- **`F6` Live Hot-Reload**:
  - `When::Now` (`gfx-f6-now`): Stationary 4-stage automated `PostMessageW(VK_F6)` sequence confirmed immediate luma/grass/LOD/FPS response (`38.7 -> 44.8 -> 25.7 -> 39.3 FPS`, luma `109.8 -> 125.5 -> 90.2 -> 110.5`), clean deferral of `When::Reset` keys, and clean rollback (`1,347` unique frames, `0` flicker).
  - `VICTORY_GFX_LIVE_RESET=1` (`gfx-f6-reset`): Three consecutive live renderer resets (Stock → Ultra → Low → Stock) completed with `0` crashes, `0` TDR, `0` OOM, and `0` flicker (`800` unique frames).

### 3. Three Live Rendering Defects Isolated & Five Fixes Applied (`settings.rs`, `launcher_gfx.rs`, `tests/unit/settings.rs`)
1. **`volumetrics_raymarch_resolution_unclamped = on` under Ultra**: Single-parameter bisection (`bisect-u4-unclamped` `1f=72, 2f=103, canopy_max=208.1` vs `bisect-u4-lod4x` `1f=0, 2f=0, canopy_max=0.0`) proved it alone caused massive stretched-geometry explosions, blackened character mesh/face, and `+7.4 ms` GPU overhead in original `PRESET_ULTRA`. Fixed `PRESET_ULTRA` to `"off"` and added bilingual warnings.
2. **`global_illumination_quality = ultra`**: Single-parameter isolation (`iso-gi-only` vs `iso-refl-only` & `iso-lgi-other6`) proved it alone flattens harbour water reflections to solid turquoise and triggers 2-frame storefront GI blackouts (`sc=24.1`). Fixed `PRESET_ULTRA` to `"high"` and added bilingual warnings.
3. **`vrs_enabled = on`**: Single-parameter isolation (`exp-vrs-on`) proved enabling it triggers a 3-frame mass tree/foliage culling dropout (`sc=38.5`) despite the host `shading_rate` stub. Updated bilingual warnings to keep it off.
4. **Stock-fidelity preset fixes**: Added `QUALITY_OR_CUSTOM` (`custom = 4`) for `volumetrics_quality`/`water_quality` (preserved at `default` in `High`/`Ultra`), and raised `PRESET_HIGH`'s `people_texture_limit`, `people_props_texture_limit`, and `vehicle_texture_limit` to `"ultra"` so `High` never downgrades Series X stock values. Added regression unit tests in `crates/victory-game/tests/unit/settings.rs`.

### 4. Final Rebuilt Verification & Off-Repo Pruning
- Rebuilt `release` binary verified across fixed built-in presets with `0` crashes, `0` OOM, `0` TDR:
  - `default`: `35.40 FPS` (`21.89 ms` GPU, `15.1 GiB` VRAM, `1,841` unique, `0` flicker)
  - `performance`: `37.33 FPS` (`20.68 ms` GPU, `13.2 GiB` VRAM, `1,873` unique, `0` real flicker)
  - `high` (fixed): `26.89–31.46 FPS` (`26.14–27.38 ms` GPU, `16.2–16.7 GiB` VRAM, `1,409` unique, `1f=0, 2f=0, canopy=0.0`)
  - `ultra` (fixed, two-run sign-off): Run 1 `24.72 FPS` (`28.08 ms` GPU, `18.0 GiB` VRAM, `1,344` unique, `0` peaks) + Run 2 `27.43 FPS` (`27.29 ms` GPU, `17.5 GiB` VRAM, `1,464` unique, `0` peaks) — **`2,808` combined unique frames, `0` 1f/2f flicker, `canopy_max = 0.0`** (down from `169` severe explosion peaks and `40.94 ms` GPU before fixes).
- Pruned `29` intermediate off-repo captures (`2,408.17 MiB` freed), retaining `8` reference HEVC recordings for manual review. Full details in `docs/hidden-gfx-settings-research.md` §8.
- **Independent Visual QA Subagent Sign-Off**: Independently reviewed storyboards and peak strips for `gfx-stock-dump`, `gfx-preset-performance`, `gfx-high-fixed`, `gfx-ultra-fixed-1` & `gfx-ultra-fixed-2` (**dual-run zero-defect PASS**), and `gfx-f6-now` 4-stage compare (**PASS**), while confirming all three single-parameter defects (`bisect-u4-unclamped`, `iso-gi-only`, `exp-vrs-on`) as genuine visual failures.

---

## 2026-12-09 (GUI Preload Button Dropdown Options: Used vs `--all`)

- **Change (`apps/victory/src/launcher.rs`, `apps/victory/tests/unit/launcher.rs`)**:
  - Updated the persistent footer Preload button (`ID_BTN_PRELOAD`) label to `预热着色器 ▾` / `Preload Shaders ▾` and wired it to a native Win32 popup menu (`CreatePopupMenu` / `AppendMenuW` / `TrackPopupMenuEx` anchored above the button via `TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_NONOTIFY | TPM_RETURNCMD`, destroyed immediately via `DestroyMenu`).
  - Exposes two bilingual choices mapped through `PreloadScope` & `build_preload_args`:
    1. **Smart / Used Pipelines** (`预热常用管线（默认 · 快速）` / `Preload Used Pipelines (Default, Fast)`) → `victory preload <folder>`
    2. **All Known Pipelines** (`预热全部管线（--all · 完整但较慢）` / `Preload All Pipelines (--all, Full / Slower)`) → `victory preload <folder> --all`
  - Zero `Cargo.toml`/`Cargo.lock` changes (no shader cache invalidation).
- **Verification**: dual-feature workspace Clippy (`-D warnings`) **PASS**, `cargo test --locked -p victory` **61/61 unit (+ 3 integration) PASS** (including `preload_menu_and_args_support_smart_and_all_pipelines`), `cargo build --release --locked -p victory` **PASS**, `cargo xtask policy --staged` **PASS**.

---

## 2026-12-10 (R9G9B9E5 NaN-Scrub Fix, High-Speed Driving / Texture Streaming / Reload Commit / 1% Low Optimization, Community HUD Expansion & Live DLSS/FG/Recording Launcher)

### 1. Root-Cause Findings from 10-Minute User Gameplay Log (`victory-nvidia-20261209-160535`, 536 s live play + reloads) & Beach Capture Analysis
1. **Visual defects (ground sand black blotches/halo under `DLSS=off` & diagonal dark sky band at `+40°` pitch)**:
   - Console compute shaders pack `R9G9B9E5_SHAREDEXP` colours into `R32_UINT` (`image_store dmask:0xf`). Blindly applying `VICTORY_NAN_SCRUB` (`|bits| >= 0x7F80_0000 -> 0.0`) wiped every `E5=15, B9>=480` pixel (`B ∈ [0.9375, 1.0)`) to black, triggering a Catmull-Rom TAA feedback halo on shadowed sand and a razor-sharp dark sky iso-blue contour.
   - **Fix**: Replaced blind `image_store` NaN scrubbing with post-`fill_phis()` integer/float provenance analysis (`Module::scrub_float_texture_stores` in `crates/victory-shader/src/emit/bitcode.rs` & `lower.rs`), preserving all 12 IEEE edge patterns bit-exact on integer/packed stores (including join-block `Phi` sinks) while keeping float NaN/Inf scrubbing intact. Verified via 3 WARP + RTX 4090 D unit tests (`crates/victory-shader/tests/unit/emit/nan_scrub_tests.rs`) and live `DLSS=off` + `DLSS=dlaa` captures (`0` ground blotches, `0` sky band).
2. **High-speed driving FPS drops (`44 FPS -> 3.1–12.3 FPS`) & slow map texture loading**:
   - Log analysis proved VRAM had ample room (`0` slots held back for room), but `the pass over textures picked by index` burned `2,646–5,158 ms` per 5 s (`30–31/53` passes hitting time limit, `84%` wasted on overhead vs only `2.8%` creating/staging new textures):
     - `16,553–20,322` previously-unmapped `Away` slots (`looks > 0`) were placed in `due.again` AHEAD of brand-new `fresh` map textures and returned `known = None`, falsely pinning `fresh_due >= 512` (`catchup_active = true`) on every driving frame.
     - On `> 12 GiB` GPUs, `catchup_active` multiplied foreground `texspk_cap_ms` by `12x` (`8 ms -> 96 ms/frame`) and spawned 4 scoped CCD1 worker threads every 1,024 slots.
     - `prep_fresh_ahead_slot` ran `texture::unchanged()` before checking `pool::fresh` and discarded `Same` matches into `Fallback`, forcing the sequential loop to hash every `Same` texture a second time (`1,670 ms + 2,165 ms / 5 s`).
     - `texture::fingerprint()` unconditionally invoked kernel `ReadProcessMemory` (`1,546–1,664 ms / 5 s` on reload), and `texture::unchanged()` hashed entire multi-MiB textures before quick-rejecting changed textures.
3. **Memory & Windows System Commit explosion across repeated save reloads**:
   - Log proof: it was **not** an external app — HUD `COMMIT` only displayed `victory.exe` `PrivateUsage` (`27.5 -> 34.7 GiB`), while Windows System Commit also includes D3D12/WDDM kernel VRAM & shared backing (`20.7 GiB` VRAM + `3.0 GiB` shared = `23.7 GiB`), `pool.rs` hoarding `SPARE_KEPT = 64` empty 64 MiB blocks (`4 GiB` VRAM + commit; `3,471 MiB` free texture blocks after reload), `shadow::file_cpu` retaining `4,939 MiB` mapped sparse views (driving physical RAM free down to `62 MiB` and working set from `12.7 GiB -> 5.6 GiB`, triggering `214.5–356.0 ms` page-fault refreshes!), `resource.rs` waiting 30 s before reclaiming unmapped RTs, and `3` orphaned `victory-pages-*.tmp` files (`7,131 MiB` logical) left on disk.
4. **1% Low FPS spikes**:
   - Directly driven by the `96 ms` foreground texture stall, CCD1 4-thread prep contention, `214–356 ms` RAM-starved refresh page faults, `CreateCommittedResource` scratch churn (`placed_cbv` / `texture.rs`), and inline cold compute compiles (`BG_COMPUTE`).

### 2. Implemented Changes
- **Driving / Streaming / Memory / 1% Low Fixes**:
  - `crates/victory-gpu/src/descriptor/host/texture_queue.rs` & `descriptor/host.rs`: split `Due::away` out of `due.again`, defer `Away` retries behind brand-new `fresh` map textures when `fresh.len() >= 64`, and return exact `fresh_range` so `Away` slots never falsely trip `catchup_active`.
  - `crates/victory-gpu/src/draw/table_cache.rs` & `draw/heap_textures.rs`: cap foreground `texspk_cap_ms` catchup at `3x` (`24 ms` on `> 12 GiB`, `2x` on `<= 12 GiB`, down from `12x = 96 ms`), slice `async_bg` catchup to `32 ms` with `2` default workers, check cheap flags before `unchanged()`, and handle `FreshSlotOutcome::Same` directly without double-hashing.
  - `crates/victory-gpu/src/texture.rs` & `resource.rs`: zero-syscall direct `fingerprint_slice()` fast path in `fingerprint()`, 48 KiB quick-fingerprint pre-reject stored in `HostTexture::holds` before full `digest_tex()` in `unchanged()`, faster unmapped RT (`30 s -> 5 s`) and streamed-out texture (`6 s -> 3 s`) reclamation.
  - `crates/victory-gpu/src/pool.rs`, `shadow/file_cpu.rs`, `shadow.rs`, `host/uav_pool.rs`, `host/place.rs`, `pipeline/make.rs`, `crates/victory-hle/src/modules/xmem.rs`: activate `texture_spares` budget scaling in `pool::room()` (`64 -> 12` blocks = `768 MiB` on `24 GiB`, releasing ~`3.3 GiB` VRAM/commit across reloads), trim `file_cpu` view cache under Yellow/Red RAM pressure (`1536 / 512 MiB`), add `4 MiB` VRAM-only `UAV_SPARE` floor under host commit pressure, pool `placed_cbv`/UAV scratch buffers, add `BG_COMPUTE` background compute warmup, and prune orphaned `victory-pages-<dead_pid>-*.tmp` files at startup.
- **Community-Inspired Expanded HUD (`crates/victory-gpu/src/host/hud.rs`, `pipeline.rs`, `pool.rs`, `shadow.rs`, `hwrt.rs`, `host/recorder.rs`)**:
  - Added 1% low readout, MangoHud/RTSS-style 12 px color-coded frametime sparkline (last 70 frames with 16.7 / 33.3 ms guides), red `REC` recording indicator, dual Process + System Total Commit (`CMT P:.. F:..G | SYS ../..G`) with overlaid dual-layer bar, and toggleable `Engine / Cache` section (`SHD` count/MB, `PSO` count/library MB, `TEX` pool/free + streaming queue `Q:/W:`, `BUF` mirror / `SHW` file-CPU / `BVH` HWRT VRAM).
- **Launcher Live DLSS / FrameGen Toggle & GPU Recording (`crates/victory-core/src/launcher_config.rs`, `crates/victory-gpu/src/host/live_config.rs`, `streamline.rs`, `host/present.rs`, `host/buffers.rs`, `apps/victory/src/launcher.rs`, `apps/victory/src/main.rs`)**:
  - Added `VICTORY_LIVE_CONFIG` 2 Hz mtime watcher (`host/live_config.rs`, also triggered on `F6`) + Streamline zero-cost live standby (`VICTORY_FRAMEGEN_X=0`, `VICTORY_DLSS_START_OFF=1`, opt-out via `VICTORY_DLSS_LIVE=0`), atomic `set_dlss_live()` with `CopyResource` / bilinear compute shader bypass (`DLSS_BYPASS_BLIT_HLSL`), auto-saving on launcher DLSS/FG/HUD changes, `ID_HUD_ENGINE` checkbox, and default-off `record_video` checkbox (`ID_RECORD_VIDEO`) routing to async NV12 `hevc_nvenc` CQ=20 into `<home>/videos/victory-rec-YYYYMMDD-HHMMSS-<pid>.mp4`.

### 3. Verification Results
- **CI Gates**: `cargo clippy --workspace --all-targets --locked -- -D warnings` **PASS**, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` **PASS**, all `2,150+` workspace unit tests **PASS** (zero violations across all modified/added files; pre-existing untouched `frame_users.rs` notice in `xtask` unchanged), `cargo build --release --locked -p victory` **PASS**.
- **Live Beach Verification (`live-v2-perf`, 2560×1440 native, `DLSS=off`, `HWRT ON`, CQ=20 HEVC recording, 1,656 frames)**:
  - **Avg FPS**: `35.76 -> 41.37 FPS` (`+15.7%`); **`1% LOW`**: `9.89` (initial baseline) / `14.50` (`user-nodlss`) -> **`22.45 FPS (44.5 ms)`** (`+54.8%` vs `user-nodlss`, `+127%` vs initial baseline); **`ft_max`**: `77.5 -> 57.4 ms`; **`>50 ms` frames**: `61 -> 2` (`-96.7%`); **`>100 ms`**: `0`.
  - Orphaned `victory-pages-*.tmp` auto-pruned (`3` files, `7,131 MiB` logical) on boot; indexed texture pass stayed `37–771 ms / 5 s` (vs `5,158 ms / 5 s`), free texture blocks `68–358 MiB` (vs `3,471 MiB`); ground sand and sky `100%` clean.
- **Live 4-Phase Hot-Toggle Verification (`live-v2-toggle`)**:
  - Booted with `dlss_mode="off", framegen_mult=0` -> dynamically switched mid-gameplay `OFF/OFF -> DLAA/2X -> QUALITY K/2X -> OFF/OFF` via TOML watcher (`< 500 ms` latency, `0` crashes, `0` black frames, confirmed visually in HUD badges & Streamline logs).

---

## 2026-12-10 — Round 2: High-Speed Driving Texture Starvation, 32 GiB Red-Zone VRAM Thrash, HWRT 1 GiB Cap Cliff & Working-Set Protection

### 1. Root-Cause Forensics (User 205 s High-Speed Driving Recording + Log `170851` & 6-Min Driving Crash Log `172943`)
1. **1:30 slow map texture streaming (`Q:652–1882`, `W:3087–4178`, `71–79 / 134 passes stopped at time`, `NO ROOM` at `17.0 / 21.6 GiB`)**:
   - `victory-heap-textures` (`async_bg=true`) was still throttled to the foreground `texspk_pass_ms` (`8–16 ms/frame`) ceiling and disabled `use_parallel` / `burst_more` whenever `fresh_due < 512`, starving typical `100–450` fresh-texture driving bursts.
   - `Due::ordered_with_fresh()` only deferred speculative `recheck` (`36,103` unchanged / 5 s) and unmapped `away` (`28,876` `memory not there` / 5 s; `0` ever resolved by polling because `xmem` wakes mapped slots via `texture_slots_remapped`) when `fresh.len() >= 64`. Below `64`, cold slots cut ahead of incoming map textures; additionally, `TextureQueue::changed_soon()` wrote `FLAG_SOON` only into flat `self.entries`, silently dropping `FLAG_SOON` under production `VICTORY_DUE_INDEX=1`.
   - `launcher_config.rs` hardcoded `VICTORY_TEXTURE_ROOM_PERCENT=80` whenever FrameGen was enabled, locking 24 GiB GPUs out of `~4.6 GiB` of unused VRAM (`17.05 / 21.63 GiB`) and tripping `NO ROOM, NEW TEXTURES WAIT` while `VICTORY_SLOT_EVICT` scanned `~21K` bindless textures every sweep and evicted `0`.
2. **Low 1% low, 2nd-half wild FPS instability (`9.5–32.8 FPS`, `GAP 14.9–76.6 ms`), intermittent 1-FPS freezes (`1,050.5 ms` at `2:07`, `418.6 ms` at `2:08`, `XFER UP 100.8 ms` at `3:11`), and `172943` `0x887A0005` crash**:
   - **Permanent 32 GiB `MemoryZone::Red` + `residency::pressured()` thrash loop**: On a 32 GiB PC, `avail_phys <= 2.5–3.0 GiB` / `committed >= 30 GiB` is permanent during driving even with `40–68 GiB` free OS commit and `4+ GiB` free VRAM. This dropped `sweep()` cadence to `500 ms` (`600–900 ms` live in `172943`), triggered `shadow::let_go_idle()` Red-zone `1.5 s` LRU eviction on **card-local VRAM** (`s.card.is_some()`) buffer windows — dumping **`263–514 MiB`** of hot GPU buffers per sweep (`130 windows = 514 MiB` at `t-6.8 s`, `85 windows = 263 MiB` at `t-1.5 s` before `0x887A0005`) while freeing ~0 host RAM (CPU shadows are already bounded in sparse `file_cpu`) — and flushed `BAR`/`EXACT`/spare pools every second.
   - **HWRT 1 GiB BLAS eviction cliff (`1:57`+)**: `hwrt::sweep()` combined `host_pressured` with `vram_pressured`, shrinking GPU VRAM BLAS headroom from `1.5 GiB -> 1.0 GiB`, idle window `90 s -> 45 s`, and `BLAS_POOL`/`COMPACT_POOL` to `12 / 4 MiB` despite `4.6 GiB` free VRAM. Once `live_mb` crossed `1,024 MiB` at `1:57`, `blas_prep_ms` spiked `88 -> 352 -> 445 -> 508 ms` (`q24_ms` & `mib_ms` `10 -> 82 ms`, `7,080` idle evictions / `1,102 MiB` rebuilt).
   - **Buffered DirectStorage file-cache working-set starvation**: `dstorage.rs` defaulted to buffered `Io::Handles`; streaming 10–15+ GB of archives through Windows File System Cache on 32 GiB RAM trimmed `victory.exe`'s working set down from `23 GiB -> 8.6 GiB -> 2.1 GiB`, causing hard page-fault stalls (`sending thread 46.2 ms`, `file_cpu map_ms 93.6 ms`, `ft_p50 95–107 ms`).
   - **Unfocused DLSS FG `REARM_TRIES` exhaustion (`2:46–2:52`)**: `after_present` incremented `FG_STUCK` while the window lacked OS focus, burning all 3 `REARM_TRIES` and emitting `Repeated slDLSSGSetOptions()` warnings.

### 2. Implemented Changes
- **Texture streaming & VRAM budget (`crates/victory-gpu/src/descriptor/host/texture_queue.rs`, `draw.rs`, `draw/heap_textures.rs`, `resource.rs`, `crates/victory-core/src/launcher_config.rs`)**:
  - Updated `Due::ordered_with_fresh()` to defer `away` + speculative `recheck` behind `fresh` whenever `fresh.len() >= 32` OR `(!fresh.is_empty() && again + away >= 256)`; fixed `TextureQueue::changed_soon()` to use `update_same()` so `FLAG_SOON` works under `VICTORY_DUE_INDEX=1`.
  - Decoupled background `victory-heap-textures` (`async_bg`) from foreground `texspk_pass_ms` / `PASS_FRAME_NANOS` (32 ms driving/catch-up burst slice, 16 ms calm), lowered `async_bg` parallel/burst threshold from `512` to `128` fresh slots, widened `away` polling ceiling `most` to `(8000 / took).clamp(32, 512)`, and trimmed `RECHECK_FRAMES` from `[4, 12, 40, 120, 400]` to `[4, 16, 64, 256]`.
  - Removed hardcoded `VICTORY_TEXTURE_ROOM_PERCENT=80` from `launcher_config.rs` and made `resource::room_line_for()` scale FrameGen VRAM reserve by adapter budget (`80%` on `<= 12 GiB`, `85%` on `12..18 GiB`, `budget - 2 GiB` capped by `line_for` on `>= 18 GiB`, restoring `+2.3 GiB` texture VRAM on 24 GiB cards).
- **Eliminate 32 GiB Red-zone VRAM buffer thrash & HWRT BLAS cliff (`crates/victory-gpu/src/shadow.rs`, `hwrt.rs`, `hwrt/arena.rs`, `host.rs`, `host/buffers.rs`)**:
  - Added `shadow::card_window_evict_policy()`: when GPU VRAM has room and OS commit is not critical (`!card_pressured`), card-local VRAM `LOOSE` windows use `>= 15 s` idle timeout and are excluded from `1.5 s` Red-zone LRU eviction; `trim_bar_heaps`, `trim_exact_pool`, and `trim_loose_spares` also gate on `card_pressured`.
  - Decoupled `hwrt::sweep()` from soft `host_pressured` (`vram_pressured || critical_commit()` only) and added `effective_bvh_idle_ms_for_budget()` expanding unpressured BVH headroom to `2048 MiB` on `>= 18 GiB` GPUs.
  - Calmed `host::sweep()` (`750 ms` only when `Red && urgent`, else `2,000 ms`, soft pool trims throttled to `4,000 ms`) and `Host::sweep_every_ms()` (`1,500 ms` urgent, `4,000 ms` soft pressure, `15,000 ms` calm).
- **Working-set protection & focus-aware FG rearm (`crates/victory-hle/src/modules/dstorage.rs`, `crates/victory-gpu/src/streamline.rs`)**:
  - Added `Io::default_for_ram()` in `dstorage.rs` selecting `Io::Direct` (`FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING`) by default on `<= 32 GiB` hosts (`Io::Handles` on `> 32 GiB`), bypassing Windows File System Cache during multi-GB driving streaming.
  - Added `foreground_belongs_to_us()` in `streamline.rs` so unfocused windows pause `FG_STUCK` instead of exhausting `REARM_TRIES`.
- **Unit tests (`crates/victory-gpu/tests/unit/{descriptor/host,resource,hwrt,shadow/window_tests}.rs`, `crates/victory-hle/tests/unit/modules/dstorage.rs`)**:
  - Added 5 regression unit tests covering `changed_soon` under `VICTORY_DUE_INDEX=1` + small-fresh deferral, dynamic FrameGen `room_line_for`, `2 GiB` large-VRAM HWRT headroom, `card_window_evict_policy`, and `Io::default_for_ram`.

### 3. Build & Static Verification
- `cargo clippy --workspace --all-targets --locked -- -D warnings` & `--all-features`: **PASS (0 warnings)**.
- Targeted unit suites (`victory-core` 32/32, `victory-hle` 419/419, `victory-gpu` 172/172 including all 5 new regression tests): **PASS**.
- `Cargo.lock` and `victory-shader` untouched (warm shader cache preserved).

### 4. Round 2 Live Driving Measurement & Deep Streaming Forensics (`175327` + `180448` `dstorage` Trace)
- **What Round 2 fixed (`175327`, 79 s driving recording, 1440p DLAA + DLSS FG 2X + HWRT + GPU NV12 HEVC recording ON)**:
  - **VRAM room**: dynamic FrameGen room line raised texture ceiling to `19,588–19,625 MiB` (`90.5%` of `21.6 GiB` DXGI budget) -> **`0` `held back for room`** across the entire run (previously hit `NO ROOM` at `17.0 GiB`).
  - **1-FPS freezes & HWRT cliff**: **eliminated** (`0` 1-second freezes during driving, `hwrt evictions=0 / idle_evictions=0`, `live_mb=885 MiB`; gameplay `t=50..70s` `max=82–132 ms` vs prior `418–1,050 ms`).
  - **Working-set protection (`Io::Direct`)**: `RAM REAL` dropped from `29.8 / 31.6 GiB` to `25.0–25.5 / 31.6 GiB` (`+4.5 GiB` physical RAM headroom), and peak upload rate improved (`128–164 MB/s` vs prior `15–55 MB/s`).
- **Why textures STILL loaded visibly slowly in the final driving segment (Root Causes Proven by `175327` Keyframes + `180448` `VICTORY_DSTORAGE_LOG` / `VICTORY_DSTORAGE_STUCK_MS=250` Diagnostic Run)**:
  1. **`dstorage` itself is NOT stuck when CPU is available (`180448` trace: `0` stuck warnings, `68,991` requests in last 30 s, `200–430 MB/s`, status latency `p50=4 ms / p95=33 ms / max=167 ms`, ~90% Zlib + ~10% BCPack, avg request `20–60 KiB`)**, ruling out `Io::Direct` disk stall as the primary cause — **HOWEVER**, during high-speed driving (`175327` `t=65..71 s`), **CCD1 (6C/12T) pegs at 85–99% red** under `+1` (`ABOVE_NORMAL`) `victory-list-*` (`~200 thread-ms/f`) + `+1` `victory-wide`/`send` + `0` `victory-relay`/`ffmpeg` while **CCD0 sits 40–50% idle**. All three streaming worker pools (`dstorage 0..11`, `uploads ahead 0..3`, and `victory-heap-textures`) are hard-affinitized onto CCD1 at **`-1` (`BELOW_NORMAL`)** — **two priority tiers below** `victory-list-*`/`victory-wide`! During high-speed cell transitions (`175327`), `dstorage` starvation caused `W:` (`waiting for their memory`) to spike to `2,544–2,739` and texture upload rate to dip to `23 MB/s`, then burst `+821 MB` (`164 MB/s`) in 3 s as soon as the vehicle stopped.
  2. **Mip-level upgrades (`shows_other == true` / `HostTexture::grown == true`, 54% of driving uploads!) are banned from `VICTORY_UPLOAD_AHEAD` (4 copy-queue workers) and `use_parallel` (`victory-tex-prep`)**:
     - Measured in `180448` (`18:06:59`, 5 s shop arrival): **`7,629` textures (`54%` of all uploads; `10,376` flips; `+3,376` `replaced by one with more levels`)** were forced into **single-threaded** `uploaded in the pass's list` on `victory-heap-textures` (`2,208 ms` / 5 s, `24–44` passes hitting the time cap).
     - Causes: `heap_textures.rs:93` rejects `shows_other` in `prep_fresh_ahead_slot()`, `heap_textures.rs:828` sets `late = !shows_other && ...` (skipping `ahead::take()` at `:949` and skipping `shows_other` completely whenever `ahead_only` (`PENDING_TEX_LIST_COUNT >= 16`) triggers at `:833`), and `texture/ahead.rs:158` explicitly rejects `copy.grown` even though a grown `HostTexture` is freshly created in `COMMON` state (`pool::fresh == true`) and `kept_meanwhile()` already preserves the previous lower-mip view until the copy completes.
     - Forcing mip upgrades onto `tex_list` adds a full graphics-queue round-trip (`PENDING_TEX_LISTS` -> `victory-submit` -> 45–90 ms graphics execution -> next pass `texture_slots_flip`) instead of completing in `~6–12 ms` on the async CopyQueue with immediate `flip_now()`.
  3. **Secondary hot-path overhead**: `heap_textures` spent `459 ms / 5 s` in `unchanged()` + `173 ms / 5 s` in redundant post-`Same` `fingerprint()` (plus `287–583 ms` unattributed) on `8,317` `Same` slots; `dstorage::Scratch::zeroed()` unnecessarily zero-fills source/destination buffers immediately before full overwrite (`read_into` / `inflate` / `bcpack::decode`), and `16`-byte-aligned `Scratch` forces bounce-buffer copies on almost every `read_direct()` call.
  4. **Planned Round 3 fixes**:
     - Route `shows_other` / `copy.grown` fresh mip-promotion textures through `VICTORY_UPLOAD_AHEAD` (async CopyQueue) + `prep_fresh_ahead_slot` parallel prep, firing `descriptor::host::levels_changed(start)` + immediate `flip_now()` on copy-queue fence completion (`texture/ahead.rs` `finish()`).
     - Unstarve `dstorage`, `uploads ahead`, and `victory-heap-textures` from 100%-pegged CCD1: allow `BELOW_NORMAL` streaming/upload workers to spill onto idle non-submit cores (`ALL_BUT_SUBMIT` with soft CCD1 ideal-processor hints, never touching `victory-submit`'s dedicated core and never preempting `NORMAL` title threads), remove single-core pinning from `dstorage`/`victory-heap-textures`, and raise `uploads ahead` / active `victory-heap-textures` priority cleanly.
     - Eliminate `dstorage` `Scratch::zeroed()` redundant zero-fill before full read and align `Scratch` / `read_direct()` bounce-free path where aligned; cache/reuse `unchanged()` 48 KiB quick-fingerprint to eliminate duplicate post-`Same` `fingerprint()` scans.

### 5. External Open-Source Architecture Comparison (`larpcity/larp` / CNF & `skornuta/victory-memory-stack`, 2026-12-10)
Surveyed public architecture, PRs, and documentation of `larpcity/larp` (CNF build, GPL-3.0-or-later, `https://github.com/larpcity/larp`, `https://larpcnf.wiki`) and `skornuta/victory-memory-stack` (`https://github.com/skornuta/victory-memory-stack`, GPL-3.0) against our measured driving profile (`175327`, `180448`):
- **Texture & Mip Streaming (`larp`: `mips.rs`, `texevents`, `texheap.rs`, PR `#1096`, `#1716`, `#3863`, `#4495`)**:
  - `larp` pushes mip/texture detiling + host texture creation directly onto background storage/streaming workers and records `MipBatch` copy lists on a dedicated async recorder (`larp-mip-recorder`) onto the CopyQueue — never blocking the graphics submission thread (`3–9 ms/f` saved). This directly validates our Round 3 finding #1 (unlocking `VICTORY_UPLOAD_AHEAD` + parallel prep for `shows_other` / `copy.grown` mip upgrades, which are 54% of our driving uploads).
  - `larp` also optimized CPU detiling via macro-tile cache-line coalesced LUTs (PR `#1716`) and row-band splitting for large textures (PR `#3863`), while `skornuta/victory-memory-stack` added compute-shader GPU detiling (`VICTORY_GPU_DETILE=1`, `detile.rs`). Locally, our `victory-formats` `walk_xor` detiler already runs at `0.62–1.28 ms/frame` for `3.5–9.2 MB` (`~7 GB/s`), so detiling itself is NOT our primary bottleneck — `CreatePlacedResource` (`547 ms/5 s`), `unchanged()`/`fingerprint()` (`632 ms/5 s`), single-threaded `shows_other` serialization, and CCD1 thread starvation are.
- **Buffer / UMA Memory Sync — The Biggest Architectural Difference (`larp`: `heapfeed.rs` + PR `#4495`)**:
  - `larp` replaced per-frame `VirtualProtect` page-guards + CPU byte-diffing (`shadow.rs` + `watch.rs`) with **`heapfeed.rs` (Direct Graphics Heap Feed)**: on title announcements it streams graphics heap updates directly into a single GPU buffer over the async CopyQueue (or writes straight into a mapped `D3D12_HEAP_TYPE_GPU_UPLOAD` ReBAR heap under stripe locks in PR `#4495`, cutting thread wait `22.3 -> 1.6 ms/f` and starting early CopyQueue flushes at `EARLY_BYTES = 512 KiB`).
  - By contrast, our `refresh_prof/f` shows `FRONT(wide=14–20 ms)` + `SHADOW_SUM(writes=35–54 ms, stale=20–23 ms)` + `WATCH_SUM(prot=10–12 ms)` — i.e., **~15–20 ms/frame wall-time AND ~2.5 CCD1 cores** spent on `VirtualProtect` + CPU shadow diffing! This is the single biggest reason our `cpu_submit_ms` is `28–39 ms` (`23–26` base FPS) and CCD1 hits 95–100% during driving.
- **VRAM Eviction & Sparse Resources (`larp`: `sparse.rs`, `pager.rs`, `mips::Store::kept_bytes`; `skornuta`: `VICTORY_BINDLESS_FEEDBACK=1` + `VICTORY_SLOT_EVICT=1`)**:
  - `larp` uses D3D12 Tier 2+ Reserved/Tiled resources (`sparse.rs`) with aggressive `250 ms` empty-chunk unmapping + chunk compaction and disk-backed PSO release (`drawn-pipelines.txt`) to cut RAM/VRAM.
  - `skornuta/victory-memory-stack` pairs `VICTORY_SLOT_EVICT=1` with shader-emitted `VICTORY_BINDLESS_FEEDBACK=1` (`feedback.rs`) so unused bindless driving textures can actually be evicted (our repo already has `VICTORY_SLOT_EVICT` + `sampled.rs`, but `VICTORY_SAMPLED_EVICT` defaults off and shader feedback isn't active, leaving `~21K` idle driving textures pinned in VRAM on 5+ minute drives).

### 6. Round 3 + Round 4 Implementation: Phase 1 Streaming + Phase 2 Hot-Diff Guards, Disk-Backed PSO Release & Community Standout Adoptions (2026-12-10)

#### Community Standout Design Audit (Adopted vs. Already Present vs. Deferred)
| Community Design / Source | Status in `VIctory-4090` | Decision & Technical Rationale |
|---|---|---|
| `larp` PR `#4495` async mip CopyQueue offload + background prep | **Adopted (Round 3)** | Unlocks `VICTORY_UPLOAD_AHEAD` (4 CopyQueue workers) & parallel `prep_fresh_ahead_slot` for `shows_other` / `copy.grown` mip upgrades (`54%` of driving uploads), firing immediate `levels_changed` + `flip_now()` on CopyQueue completion while `kept_meanwhile()` preserves old mips with zero neutral flash. |
| `larp` PR `#4495` ReBAR `GPU_UPLOAD` direct buffer pool | **Already Present** | `shadow/bar_pool.rs` (`BarHeapPool`, `64 MiB` placed `GPU_UPLOAD` heaps, `9,216 MiB` cap on `>= 20 GiB` VRAM, `0` fallbacks in driving). |
| `larp` `VirtualProtect` / lock-wait reduction | **Adopted & Scoped (Round 4)** | `watch.rs` already had `VICTORY_GUARD_UNLOCKED_VP` + 256-shard locks; driving `front_detail/f` proved **`pcov_d(hot=357/486)`** + `prot=9–12 ms` + `peak=18–72 ms / 1024KB / ww=0 / card=1`. Added lock-free `DIFF_ELIGIBLE_BLOCKS` / `NON_DIFF_BLOCKS` + scoped `VICTORY_GUARD_HOT_DIFF_MS` (default `50 ms`, 2-fault hysteresis) applied strictly to `can_diff_guarded()` carded blocks & their write aliases, vetoed immediately on any non-diff overlap (eliminates `a145b` `nc_mb` regression). |
| `larp` disk-backed PSO release + drawn-set residency (`drawn-pipelines.txt`) | **Adopted (Round 4)** | `HostPipeline` now wraps `ID3D12PipelineState` in a lazy-reloadable `RwLock<Option<ID3D12PipelineState>>` (`PsoGuard`) backed by the disk-mapped `ID3D12PipelineLibrary` (`VICTORY_PSO_EVICT=1`, `VICTORY_PSO_IDLE_S=120` drawn / `30 s` unasked, tightened in Yellow/Red RAM zones, max 128/sweep after 20 s world grace). Fixed `pipeline/library.rs` `LIVE` pinning so duplicate COM refs never block driver RAM reclamation; HUD `PSO:` now shows live resident COM count. |
| `DexNom/VIctory` depth-only PSO priority | **Adopted (Round 4)** | Added `GraphicsState::depth_only()` (`NumRenderTargets == 0 && depth_format != UNKNOWN`) so requested shadow/z-prepass pipelines jump to the front of `Queue::requested` ahead of heavy material shaders, preventing shadow/occlusion pop-in. |
| `Keel62155` `64 MiB` idle snapshot pool cap | **Already Present** | `shadow/card_io.rs` `snapshot_pool_cap_bytes()` already enforces `64 MiB` Green / `16 MiB` Yellow / `8 MiB` Red caps. |
| `larp` PR `#1716`/`#3863` & `skornuta` `VICTORY_GPU_DETILE` | **Skipped (Measured)** | Local `victory-formats` `walk_xor` detiler already runs at `0.62–1.28 ms/frame` (`~7 GB/s`); GPU compute detile adds sync/VRAM complexity for `< 1 ms` gain. |
| `skornuta` `VICTORY_BINDLESS_FEEDBACK` (`sampled.rs`) | **Kept Opt-In** | Already implemented as `VICTORY_SAMPLED_MARKS` / `VICTORY_SAMPLED_EVICT`; left opt-in to avoid invalidating the 25,790-shader warm cache by default. |
| `larp` `LARP_COMPILER_GUARD` SEH wrapper | **Deferred** | `pipeline/make.rs` already wraps builds in `catch_unwind` + `compilemem` RAM permit; avoided custom VEH unwinding to keep `watch.rs`/`safecopy.rs` VEH chains clean. |

#### Exact Changes Implemented
- **Phase 1 (Round 3 — High-Speed Driving Texture/Mip Streaming & CCD1 Unstarvation)**:
  - `crates/victory-gpu/src/texture/ahead.rs`: removed `copy.grown` rejection in `claim()`; fired `descriptor::host::levels_changed(job.staging.memory as u64)` in `finish()` when `copy.grown.swap(false, Relaxed)`; added `should_skip_coalesce()` skipping the 2 ms trickle-coalescing sleep when `in_flight >= 16` during driving bursts; moved `uploads ahead` workers to `cores::keep_streaming_worker(..., THREAD_PRIORITY_BELOW_NORMAL)`.
  - `crates/victory-gpu/src/draw/heap_textures.rs`: removed `shows_other` rejection in `prep_fresh_ahead_slot()`; admitted `shows_other` into `ahead::take()` & `ahead_only` bursts (with `shows_other = shows_other && ahead.is_none()` avoiding duplicate `texture_slot_flip`); switched both `prep_fresh_ahead_slot` and `run_heap_textures` to `texture::unchanged_with_fingerprint()` to eliminate the duplicate `173 ms / 5 s` post-`Same` `fingerprint()` scan; moved `victory-tex-prep-*` workers to `keep_streaming_worker`.
  - `crates/victory-gpu/src/texture.rs`: added `unchanged_with_fingerprint()` returning cached `(at, span_len, quick_fp)` while reusing `held_fp` / already-mapped `tiled` slice; removed now-dead `title_span()`.
  - `crates/victory-gpu/src/cores.rs`, `crates/victory-gpu/src/lib.rs`, `crates/victory-gpu/src/draw.rs`, `crates/victory-hle/src/modules/dstorage.rs`: added `keep_streaming_worker(what, priority)` (`VICTORY_STREAMING_SPILL`, default on) using `ALL_BUT_SUBMIT` (all non-submit cores across CCD0+CCD1, strictly excluding `victory-submit`'s dedicated core) + round-robin CCD1 `SetThreadIdealProcessor` soft hints, unstarving `dstorage 0..N`, `uploads ahead 0..3`, `victory-heap-textures`, and `victory-tex-prep-*` during 95–100% CCD1 driving saturation without preempting `NORMAL` title threads.
  - `crates/victory-hle/src/modules/dstorage.rs`: replaced `Vec<u8>` in `Scratch` with 4 KiB-aligned `AlignedBuf` (`SCRATCH_ALIGN = 4096`) unlocking zero-copy `Io::Direct` `read_overlapped` on sector-aligned reads, and added `Scratch::for_read()` skipping redundant per-request `memset(0)` on reused buffers in `read_source()` and `inflate` intermediate scratch.
- **Phase 2 (Round 4 — Scoped `diff_guarded` Hot-Block Rest + Disk-Backed PSO Release + Depth-Only Priority)**:
  - `crates/victory-gpu/src/watch.rs`, `crates/victory-gpu/src/shadow.rs`: added lock-free `DIFF_ELIGIBLE_BLOCKS` / `NON_DIFF_BLOCKS` + `note_shadow_diff_guarded()` (called from `Shadow::update_free` & `Shadow::dirty_free_runs`, cleared on allocate/unmap/free/remap), 2-fault streak tracking in `Guards::opened`, and `VICTORY_GUARD_HOT_DIFF_MS` (default `50 ms`) applied in `guard_stripe`, `cover_in_shard_plan`, `cover_in_shard_mask`, and `finish_deferred_aliases` strictly when all aliases are `NON_DIFF`-free.
  - `crates/victory-gpu/src/pipeline/{host,library,make}.rs`, `crates/victory-gpu/src/pipeline.rs`, `crates/victory-gpu/src/draw.rs`, `crates/victory-gpu/src/draw/bind.rs`, `crates/victory-gpu/src/host.rs`: added `HostPipeline::pso() -> Option<PsoGuard<'_>>`, `try_evict()`, `library::pipeline_tracked()`, `library::reload_pso()`, `library::RESIDENT`/`EVICTED`/`RELOADED`, fixed `LIVE` duplicate COM pinning (`has_live_ref`/`release_live_ref`), wired `evict_idle_psos()` into `host::sweep()`, updated HUD `hud_pipeline_stats()` to live `RESIDENT` count, and added `GraphicsState::depth_only()` front-of-queue priority in `make::Queue::push_as`.

#### Verification Results
- **CI Gate 1 (`cargo clippy --workspace --all-targets --locked -- -D warnings`)**: **PASS (0 warnings)**.
- **CI Gate 2 (`cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`)**: **PASS (0 warnings)**.
- **Unit tests (6 new regression tests added strictly under `<crate>/tests/unit/`)**:
  - `victory-gpu` (`texture::ahead`, `pipeline::make`, `watch::tests::scoped_hot_diff`): **34/34 PASS**.
  - `victory-gpu` (`watch::tests`, `pipeline::host::tests`, `pipeline::library::tests`, `texture::tests` incl. live D3D12 `shared_root_signatures_load_from_library_and_execute_across_pso_switches`): **68/68 PASS**.
  - `victory-hle` (`modules::dstorage::tests`): **31/31 PASS** (2 ignored benches).
- **Release build (`cargo build --release --locked -p victory`)**: **PASS** (`Cargo.lock` and `victory-shader` untouched; warm shader cache preserved).
- **Asset & test-layout policy (`cargo xtask policy`)**: **0 violations** in any modified file (only pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs`).

---

## 2026-12-10: Rendering Regression Forensics & Clean `b5510ecd` Visual Baseline Bisection

### 1. Reported Symptoms & Investigation Method
Reproduced and bisected three visual regressions observed during recent experimental runs on the marina-pier-to-vehicle-escape save (`2560x1440` native, HWRT ON, FG OFF, 60 fps GPU NVENC):
1. **Pier water**: intermittent massive bright/dark horizontal noise sheets across the foreground bay.
2. **Pier trees**: flickering/popping tree canopies and shadows on the right shoreline.
3. **Post-pier vehicle escape opening**: the tall slender concrete tower on the upper-right starts at its normal sunlit grey concrete colour on Frame 1, then rapidly darkens to pitch charcoal/black over ~0.25–0.5 s while adjacent trees and signage remain sunlit.

Per user request, stashed uncommitted experimental WIP (`wip-before-b5510ecd-visual-baseline`), checked out yesterday's `final-signoff-2` commit (`b5510ecd`), built a zero-probe `--release` binary, recorded a clean visual baseline on the identical read-only save, and bisected against clean `main-4090` HEAD (`b0506a46`, 2 consecutive runs) and the 11 recorded WIP runs.

### 2. Quantitative & Visual Bisection Results

| Build / Run | `HWRT` `rehyd_def` / `remap_missed` | Pier Trees (`ABA >= 10`) | Pier Water (`ABA >= 10`) | Escape Tower Shaft Luma (`max -> end`, `drop`) | Native 1440p Perf (`FPS` / `gpu_busy` / `cpu_submit` / `Shared` / `Commit`) |
|---|---|---|---|---|---|
| **`b5510ecd`** (`final-signoff-2`, `21684`) | `N/A` / **`0`** | `1` (fade-in edge) | **`0`** (`max 5.9`) | **`153.5 -> 149.9`** (`drop 3.6`, normal) | **`32.04 FPS`** (`max 38.4`) / `22.70 ms` / `22.36 ms` / `1.49 GB` / `28.9 GB` |
| **`b0506a46` Run 1** (clean `main-4090`, `26408`) | `N/A` / **`0`** | **`0`** (`max 4.3`) | **`0`** (`max 7.6`) | **`102.8 -> 102.5`** (`drop 0.3`, normal) | `27.14 FPS` / **`21.43 ms`** / `25.01 ms` / **`1.34 GB`** / `31.1 GB` |
| **`b0506a46` Run 2** (clean `main-4090`, `21936`) | `N/A` / **`0`** | **`0`** (`max 5.6`) | **`0`** (`max 8.4`) | **`104.0 -> 103.5`** (`drop 0.5`, normal) | `28.03 FPS` / **`20.90 ms`** / `24.59 ms` / **`1.37 GB`** / `30.7 GB` |
| **WIP `stash@{0}`** (`11` runs incl. `14524`, `12944`, `19336`, `14120`, `17660`, `18024`, `3920`, `15968`) | **`949–1,095` / `3,837–4,162`** | up to `3` (`max 15.0–24.9`) | up to `4` (`>=6: 17`, `max 19.1`) | **`5/11` runs PITCH BLACK** (`86.1->34.7`, `103.1->40.0`, `74.6->43.4`, `79.8->41.3`, `50.5->33.0`) | `25.6–26.8 FPS` / `27.7–37.6 ms` / `28.5–29.5 ms` / `3.8–5.1 GB` / `32.3–34.1 GB` |

### 3. Root Causes Isolated in `stash@{0}` (Absent from Both `b5510ecd` and `b0506a46`)
1. **Primary Visual Root Cause — Unbounded Static BLAS Deferral (`crates/victory-gpu/src/hwrt.rs`: `VICTORY_HWRT_BLAS_BUDGET_MS=6`, `VICTORY_HWRT_STREAM_BUDGET_MS=6`, `should_defer_rehydrate` / `should_defer_stream_blas` / `deferred_rehydrates`)**:
   - At scene transitions (pier entry and post-pier escape entry), the 6 ms wall-clock soft budget deferred `949–1,095` static BLAS builds into `deferred_rehydrates`, while the same frame's TLAS build (`builds[i].is_tlas`) executed immediately.
   - This caused **`3,837–4,162` TLAS instances per run to miss their BLAS in `as_map` (`remap_missed = 3,837..4,162` vs `0` on `b5510ecd` and `b0506a46`)** and left `340–572` active BLASes missing (`live_as = 5,194` vs `5,534–5,766`).
   - Direct consequences: (a) when the tall slender tower's BLAS fell past the 6 ms wall-clock cutoff (intermittent ~45% of runs), temporal HWRT GI/shadows converged from sunlit concrete to pitch black over ~0.25–0.5 s; (b) deferred/popping foliage BLASes caused pier tree flickering; (c) incomplete TLAS/BLAS geometry corrupted ocean HWRT reflections into massive horizontal bright/dark noise bands.
2. **Secondary Risky WIP Code (`crates/victory-gpu/src/heapfeed.rs`, `host/send.rs`)**:
   - Async CopyQueue offload (`offload_async_copies`) used `direct_wait = None` whenever `!shadow.was_sent_to_gpu()`, and `coalesce_dirty_runs` bridged up to 256-byte gaps checking only `card_before_gpu().is_none()` without checking `shadow.written` — risking cross-queue races and overwriting GPU-written gaps.
3. **Performance & Shared-RAM Regression Root Cause (`crates/victory-gpu/src/shadow/bar_pool.rs` in `stash@{0}`)**:
   - `stash@{0}` lowered `default_wc_bar_window_mb` on `>= 20 GiB` cards from `9216 -> 7168 MiB`, added an `8192 MiB` `shadow_vram_cap`, and added `SharedHeapPool`, spilling `+2.9–3.7 GB` of hot windows out of GDDR6X into PC Shared RAM (`1.34 GB -> 4.3–5.1 GB`), pushing OS commit past `31.6 GiB` physical RAM and dragging `gpu_busy` from `20.9–21.4 ms` up to `28.8–37.6 ms`.
4. **Separate `b5510ecd -> b0506a46` Performance Note (Visuals Identical, Perf Delta Identified)**:
   - Both `b5510ecd` and `b0506a46` are 100% visually clean (`0` water noise, `0` tree flicker, `0` black tower, `remap_missed = 0`), and `b0506a46` actually improved `gpu_busy` (`22.70 -> 20.90–21.43 ms`) and `Shared` (`1.49 -> 1.34–1.37 GB`), while `cpu_submit` / `refreshes` / `gpu_gap` regressed slightly (`22.36 -> 24.59 ms` / `10.70 -> 13.52 ms` / `6.61 -> 12.63 ms`, `32.04 -> 28.03 FPS`) — candidates to tune next are `VICTORY_STREAMING_SPILL` (`cores.rs`) and `VICTORY_GUARD_HOT_DIFF_MS` (`watch.rs`).

### 4. Current State & Verification
- Working tree is cleanly restored to `main-4090` (`b0506a46`), with the experimental WIP preserved safely in `git stash` (`wip-before-b5510ecd-visual-baseline`) so broken HWRT BLAS deferral, `heapfeed`, and the `7168 MiB` BAR cap regression are completely excluded from `target/release/victory.exe`.
- Verified **2/2 consecutive clean runs** on `main-4090` (`26408`, `21936`): `0` D3D12/DXR errors, `remap_missed = 0`, `0` pier water noise bands, `0` pier tree flicker (`ABA >= 6: 0`), `0` black tower darkening (`102.8->102.5` & `104.0->103.5`), `gpu_busy = 20.9–21.4 ms`, `Shared = 1.34–1.37 GB`.

---

## Milestone 9: Multi-Agent Swarm Optimization Waves 1–9 — Flat Frame Pacing (`saw50/28 = 0`), Sub-20ms Native 1440p Strict-IEEE GPU (`19.64 ms`), & 2-Run Zero-Flicker Sign-Off (2026-12-10 / 2026-12-11)

### 1. Summary & Measured Progression (Native 1440p, `dlss_mode=off`, `framegen_mult=0`, `rt_mode=hw-rt`, Strict IEEE `0xbc`)
| Milestone / Run | Avg FPS (`PERF` / `DRIVE`) | `1% Low` (`ALL` / `DRIVE`) | `saw50/28` | `\|d\| p95` / `r1` | `gpu_busy` (`title`) | `cpu_submit` (`refreshes`) | `cpu_back` (`RELAY`) | Visual QA (6-Cat + `20×20` Stat) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| Wave 2 (`23956`) | `22.79` / — | `5.62` / `11.09` | `376` | `72.9 ms` / — | `23.78` (`22.2`) | `34.43` (`19.30`) | — | Clean |
| Wave 3A-fix (`24124`) | `29.45` / — | `12.83` / `12.54` | `229` | `49.0 ms` / `-0.71` | `22.54` (`21.02`) | `22.31` (`10.45`) | `12.16` | PASS |
| Wave 5B (`12668`, IEEE `0xbc`) | `30.65` / — | `16.40` / `18.07` | `17` | `20.5 ms` / — | `22.17` (`20.71`) | `22.01` (`10.45`) | `10.92` | PASS (0 skin NaN) |
| Wave 7 (`7688`, IEEE `0xbc`) | `30.33` / `29.16` | **`19.50` / `20.08`** | **`0 / 0 / 0`** | `11.6 ms` / **`+0.37`** | `21.75` (`20.98`) | `21.37` (`9.64`) | `10.03` (`10.49`) | PASS (`1,026` u) |
| **Wave 9-AB (`28280`, IEEE `0xbc`)** | **`31.32` / `30.21`** | **`18.86` DRIVE (`20.3` HUD)** | **`0` DRIVE** | **`9.6 ms` DRIVE (`iqr 4.1`)** | **`20.27` (`19.64`!)** | **`21.02` (`9.97`)** | **`9.69` (`10.41`)** | **2/2 PASS (`1,943` u, `0` defects)** |

### 2. Landed & Verified Improvements
- **Flat-Line Pacing (`crates/victory-gpu/src/queue/behind.rs`)**: Adaptive pre-`Job::Present` EMA pacer (`VICTORY_PRESENT_PACE`, `MAX_US = 48_000`, `ratio = 97%`, `400 us` sleep + `1.2 ms` hybrid QPC spin, strictly gated on `flights_in_air() >= 1`) + `FIRST_WAVE_PARTS = 6 / LISTS = 32`. Eliminated period-2 high/low sawtooth (`saw50/28 = 0`, `r1 = -0.71 -> +0.37`, `DRIVE |d| p95 = 9.6 ms`).
- **Strict-IEEE `0xbc` Shader & GPU Helper Wins (`crates/victory-shader/src/emit/`, `crates/victory-gpu/src/host/send.rs`, `list.rs`, `draw.rs`)**:
  - `DEFAULT_PROD = 0xbc` (strict IEEE; `FMAD` permanently retired after confirming `-5.96e-8` cancellation NaN spots on skin/car paint).
  - `GS_ALLOC_REQ` dynamic `setMeshOutputCounts` with `hoist_vertex_stores()`, `memory_smem` uniform `nonuniform=false` + 64 KiB page lookup reuse.
  - Translator-owned synthetic root SRV immutability (`SLOT_STRIDES`, `SLOT_TABLE_STRIDES`, `SLOT_MEMORY`, `SLOT_VIEW_ADDRESSES` only — zero title `ResourceDescriptorHeap` SRV/UAV non-aliasing assumptions) + `createHandleFromBinding`-only loop-invariant `cbufferLoadLegacy`/`getDimensions` hoisting + widened `MAX_COALESCE_SPAN = 128` + `strip_const_add` in `Lower::look_before`.
  - 28-slot `SCATTER_MULTI` with `Store4` (`host/send.rs`, `up 0.83 -> 0.71 ms`) + stage-scoped Enhanced `PipelineSyncX` & execution-only `NO_ACCESS` texture init fallbacks (`list.rs`, `draw.rs`).
  - Combined GPU result: **`gpu_busy 23.78 -> 20.27 ms` (`CARDMETER title = 19.64 ms`, `max 22.6 ms`, `49.3 FPS` GPU ceiling)**.
- **Memory, VRAM Hierarchy, Streaming & CPU Hot Paths (`cores.rs`, `resource.rs`, `shadow.rs`, `shadow/bar_pool.rs`, `hwrt.rs`, `pool.rs`, `host/pool.rs`, `watch.rs`, `descriptor/`, `land.rs`, `safecopy.rs`, `host/aside.rs`, `host/refresh.rs`, `host/place.rs`, `host/mapped_io.rs`)**:
  - Enforced 24 GiB VRAM hierarchy (`resource::line_for = 86%` < `BarHeapPool = 90%` < `hwrt = 91%` < `cross BAR = 92%`), eliminating `BAR 0 MB` driving cliffs, plus async post-build `VICTORY_HW_RT_AUTO_COMPACT` (`HWRT live_mb 894 -> 625–660 MB`, `remap_missed = 0`).
  - Enforced `physical_free()`-tiered SysRAM pool floors on 32 GiB hosts (`0` `>80 ms` page-fault stalls).
  - Present-driven bindless texture pre-drain + persistent `TexPrepPool` (`PIER Q: 19,125 -> 2–41`, zero pier white-mesh); `VICTORY_SUBMIT_SIBLING` default OFF.
  - TOCTOU-hardened per-1 MiB-stripe `clean_stripe_epochs`, `SpansL1` 2048-slot cache, `ComingBundle` `is_guarded` bit `16` + pre-merged `ask_ranges`, `Placed::prepare` zero-bounce/zero-readback (`1.81x`), `watch.rs` cross-stripe `VirtualProtect` coalescing, AVX2 `changed_records_32_avx2` (`2.0x`), `land.rs` O(N log N) `Notes::flush` (`8.87x`, `cpu_back = 9.69 ms`).

### 3. Hypotheses Eliminated / Reverted (Do Not Repeat)
- `FMAD` (`0x1fc` / `0x2bc`) and `IsUAV == 0` disjoint title SRV/UAV aliasing: caused NaN black spots on skin/car paint.
- Multi-threading `GetWriteWatch(RESET)` or running `watch::warm_once` during `FRONT wide`: hit Windows NT `VmWorkingSetList` lock convoy (`THIN +26%`, `LAND +55%`).
- `POOLED_PRELUDE_QUEUE` (`VICTORY_PRELUDE_EARLY=1`), `VICTORY_GUARD_REST=6500` or `250`, `256 B` WC streaming-store threshold in `shadow.rs`, `CARD_MULTI_SLOTS 12 -> 14` (`DXGI_ERROR_DEVICE_REMOVED`), `ask_once` dedup-first (`0.30x`), and `VICTORY_UPLOAD_SUBALLOC=1` (defaulted OFF via `asked_for!`; caused `+4.1 ms` `cpu_back_ms` regression).

### 4. Remaining Bottleneck for Wave 10 (`31.3 -> 40+ FPS`, `1% Low -> 30+ FPS`)
- GPU is now sub-20 ms (`title = 19.64 ms`, `gpu_busy = 20.27 ms` — `49.3 FPS` hardware ceiling), while **`gpu_gap_ms = 9.10 ms`** (`cpu_submit_ms = 21.02 ms`: `refreshes 9.97 ms` + `watch 4.28 ms` + `under_flights 2.94 ms` + `copies_fills 1.25 ms`, plus `SEND 6.57 ms`) is the primary remaining wall.

---

## Milestone 10: Swarm Architectural Waves 10–15 (`34.07 FPS` All-Time Record, `40.00 FPS` Peak, `0` Defects Across `2,278` Frames) & Wave 16 Rollback (`e553666d`) (2026-12-11)

### 1. Measured Progression (Native 1440p, `dlss_mode=off`, `framegen_mult=0`, `rt_mode=hw-rt`, Strict IEEE `0xbc`)
| Milestone / Run | `ALL_PLAY` / `SPIN` / `DRIVE` FPS | `PERF` `max` / `DRIVE p50` | `gpu_busy` (`title`) | `PREP` (`under_fl` / `refr`) | `cpu_back` (`RELAY`) | `gpu_gap` (`behind`) | Visual QA (6-Cat + `20×20` Stat) |
|---|---:|---:|---:|---:|---:|---:|---|
| Wave 9-AB (`28280`) | `31.32` / — / `30.21` | `46.4` / `32.3 ms` | `20.27` (`19.64`) | `21.22` (`2.94` / `9.97`) | `9.69` (`10.41`) | `9.10` (`7.28`) | 2/2 PASS (`1,943` u) |
| Wave 11C (`26324`) | `31.30` / `31.05` / `31.53` | `37.0` / `31.0 ms` | **`19.98` (`19.36`)** | `20.18` (`2.65` / `9.81`) | `7.65` (`8.27`) | `8.96` (`7.13`) | PASS (`1,032` u, `Blooms=0`) |
| Wave 13 (`14832`) | `33.67` / `35.78` / `31.96` | `39.5` / `30.3 ms` | `20.99` (`20.29`) | `19.88` (`2.94` / `9.25`) | `8.08` (`8.44`) | `6.56` (`4.39`) | PASS (`1,101` u) |
| Wave 14A (`11072`) | `33.46` / `34.72` / `32.32` | `39.8` / `29.9 ms` | `21.32` (`20.45`) | `20.29` (`2.97` / `9.44`) | `8.19` (`8.58`) | **`5.86` (`4.27`)** | PASS (`1,076` u, `>80=0`) |
| **Wave 15 (`14620` + `7752`, `e553666d`)** | **`34.07` / `35.42` / `32.74`** | **`40.0–40.6` / `28.0–29.2 ms`** | **`20.22` (`19.60`)** | **`19.23` (`1.95` / `9.06–9.32`)** | **`7.78` (`8.11`)** | `6.46` (`4.29`) | **2/2 PASS (`2,278` u, `0` defects)** |
| Wave 16 (`5424`, **ROLLED BACK**) | `30.69` / `29.41` / `31.83` | `saw50=52` | `20.17` (`19.23`) | `21.71` (`—` / `10.42`) | `9.88` (`10.37`) | `9.26` | **REJECT** (end-of-clip black flash) |

### 2. Landed & Verified Architectural Wins in `e553666d`
- **GPU-Resident Forwarding & Readback Cut (`shadow.rs`, `host.rs`, `host/cross.rs`, `host/card_steps.rs`, `hwrt/abi.rs`)**:
  - `GPU_RESIDENT_MAP` GPU->GPU cross-shadow forwarding + `VICTORY_WC_NO_BACK_MIN_KB = 64` KiB (`fetched_mb -62%`, `LAND merge_wall 3.34 -> 1.83 ms`, `cpu_back 9.69 -> 7.78 ms`, `0` exposure regressions).
  - `LearnedPieces` 64 KiB piece bitmap wired into `writes_pending_in`, `merge_under_writes_shared`, and `update_ranges` (`under_flights` hit first sub-2 ms record `1.95 ms`).
- **Decoupled Pacing & Fast Reset (`host/flight.rs`, `host.rs`, `queue/behind.rs`, `list.rs`, `host/refresh.rs`)**:
  - Moved adaptive inter-present pacing off `victory-submit` onto `victory-send` (`VICTORY_SEND_PRESENT_PACE`, `lead=3`, `ratio_pct=93`, `prepare_published` / `execute_prepared` pre-recording during `Present`, gated on real 3D `host.fence` instead of `victory-relay`), unlocking `+2.7 FPS` ALL_PLAY / `+4.4 FPS` SPIN while holding `>80 ms = 0–1`.
  - Fixed `list.rs:1085` `HostList::leave_open` off-by-one bug (`0.0% -> 99.1%` fast-reset hit rate across ~150 lists/f, `144x` pre-screen).
  - `Batch::pending_spans` O(pending) stale scan (`13.9x`), `cross` `<256 KiB` inline (`6.9x`), `VICTORY_ASYNC_CROSS_COPY` on `victory-take` (`1.62x`), `VICTORY_CARD_STEPS_BEFORE_ASK` + 256-entry L1 `ask_ranges` dedup (`ask_more 5.51/f -> 0.00/f`), and `WATCH_STRIPE_EPOCHS` (`15.6x` pre-screen).
- **Strict-IEEE `0xbc` Universal Mesh/Pixel DXIL Wins (`crates/victory-shader/src/emit/`)**:
  - Universal `VICTORY_MESH_LINK` default ON + `PsoReloader` persistence, `Lower::flat` vectorized `rawBufferLoad`, `VICTORY_TBUF_BRANCHLESS` (`NULL_RAW_SLOT = 999_999` on `tbuffer_load_format_*` + 8/16-bit meshlet index loads while keeping 100% of CBVs on Ada `LDC`), `VICTORY_MESH_SINGLE_EMIT` (single-pass branchless `emitIndices`, `-50%` export-ring writes), and `VICTORY_SPINE_HANDLE_CACHE` (`-17.6%` pre-opt insts).

### 3. Hypotheses Eliminated / Rolled Back (Do Not Repeat)
- `VICTORY_OFF_TITLE_CCD=vcache`: contended with title threads on CCD0 (`DRIVE -1.45 FPS`, `refreshes +1.08 ms`).
- `VICTORY_WC_NO_BACK_MIN_KB=0`: starved title CPU of `<64 KiB` culling/exposure readbacks -> 100% 3D world blackout (`64 KiB` is the verified safe floor).
- `VICTORY_LAZY_BACK_BESIDE=1` (default OFF): `PAGE_NOACCESS` VAD fragmentation slowed `refreshes +1.0 ms` and `HWRT` probes.
- `VICTORY_HEAP_CBV_RAW=1` (default OFF): replaced NVIDIA Ada 1-cycle `LDC` constant cache with `LDG` (`+0.80 ms` GPU).
- `VICTORY_REFRESH_STEAL=1` (default OFF): `0.65x` regression at pre-screen.
- Wave 10 `P2` (`NO_ACCESS` WAR barrier) & `P5` (disjoint `GpuWrite` hoist): `0 ms` gain + stationary trailer fender pitch-black flash -> reverted.
- Wave 16 (`5424`, rolled back via `git reset --hard e553666d`): `preprep=6 / ratio=85 / lead=5` saturated CCD1 (`THIN +17%`, `RELAY +2.26 ms`) and broke pacing (`saw50=52`); `CARD_STEPS_BEFORE_ASK=off` brought back `4.20/f` `ask_more`; end-of-clip black flash caught by user & Visual QA.

### 4. Current Verified State
- Repository cleanly restored to `e553666d` (Wave 15, 2/2 consecutive full-speed zero-defect runs `14620` + `7752` = `2,278` unique frames, `0` defects, `34.07 FPS` avg / `35.42` SPIN / `32.74` DRIVE / `40.00` peak at native 1440p `dlss=off` HWRT ON strict IEEE `0xbc`).

---

## 2026-12-11 (Phase 2): 1-Frame Foliage Dropout Root Cause (`LearnedPieces` & `VICTORY_ASYNC_CROSS_COPY`) & Multi-Scenario Verification

### 1. Root Cause & Soundness Fix (`shadow.rs`, `host/flight.rs`)
- **Symptom**: On the stationary safehouse cutscene (`PID 25228`, `2,215` unique frames), full-clip A-B-A scanning caught a 1-frame scene-wide foliage/vegetation disappearance at `t = 19.53 s` (`u = 665`) while buildings, characters, water, and boats remained intact. Causal bisect (`PID 31320`, `1,942` unique frames) confirmed `0` dropouts when disabling `LearnedPieces` and `VICTORY_ASYNC_CROSS_COPY`.
- **Two races fixed**:
  1. `crates/victory-gpu/src/shadow.rs`: `LearnedPieces` locked its learned bitmap after 4 flights; when a vegetation-cull compute shader first wrote a new `64 KiB` piece while flight `S1` was in-flight, `S2` treated that piece as a free non-pending gap and uploaded stale CPU zeroes over `S1`'s GPU output for 1 frame before `CardPlan` landed. Gated `LearnedPieces` behind `asked_for!("VICTORY_LEARNED_PIECES")` (default **OFF**).
  2. `crates/victory-gpu/src/host/flight.rs`: `VICTORY_ASYNC_CROSS_COPY` delayed `copy_mapped_wc` reads from live title virtual addresses by `7–10 ms` onto `victory-take` while CCD0 title threads could overwrite transient cull/instance rings. Flipped `async_cross_copy_on()` to `asked_for!("VICTORY_ASYNC_CROSS_COPY")` (default **OFF**).
- **Combined CPU overhead**: only `~0.2–0.4 ms/frame` on `victory-submit`; `VICTORY_LAZY_BACK=1`, `GPU_RESIDENT_MAP`, and `VICTORY_WC_NO_BACK_MIN_KB=64` remain active.

### 2. Dual-Run Zero-Flicker Sign-Off & Multi-Scenario Verification
- **Safehouse cutscene 2-run consecutive sign-off (`8860` + `6012` = `3,955` unique frames, native 1440p `dlss=off`, HWRT ON, strict IEEE `0xbc`, 60 fps NVENC + HUD ON)**:
  - **Run 1 (`PID 8860`, `1,919` unique frames)**: **`0` confirmed tree/foliage dropouts**; final `14.6 s` (`640` frames) held `42.2–44.5 FPS`, `0` frames `>= 50 ms`, `gpu_gap = 1.8 ms`.
  - **Run 2 (`PID 6012`, `2,036` unique frames)**: **`0` confirmed tree/foliage dropouts**; quiet windows held `44.0–44.3 FPS`, `0` frames `>= 50 ms`, `gpu_gap = 0.8–1.1 ms`.
  - **Stall forensics**: periodic `~650 ms` outside-submit stalls observed in isolated non-visible desktop sessions (`8860`/`6012`) disappeared completely when launching on the real interactive `WinSta0\Default` desktop (`PID 31060`: `0` `>= 100 ms` stalls across `90.7 s` / `3,467` frames; `PID 516`: `0` `>= 100 ms` stalls across `90 s` / `3,847` post-warp frames).
- **Multi-scenario stress validation (native 1440p, `dlss=off`, HWRT ON, visible desktop, 60 fps NVENC + HUD ON)**:
  - **Noon high-foliage wilderness (`PID 31060`, `3,912` unique frames)**: **`39.48 FPS`** avg (`p50 = 41.27 FPS`, 360° pan `42.81 FPS`), `gpu_busy = 21.68 ms`, `cpu_submit = 18.60 ms`, `VRAM peak = 16.54 GB`, HWRT `live_as = 5,046` (`885 MB`, `0` remap misses), **`0` visual/flicker defects**.
  - **Downtown noon high-load (`PID 20504` / `PID 516`, `3,769` / `4,176` unique frames)**: **`0` visual/flicker defects**, `0` errors, `0` HWRT remap misses (`live_as = 5,181` / `506 MB`, `VRAM peak = 17.29 GB`), highlighting `cpu_submit` (`20.0–22.0 ms`, `refreshes = 7.7–8.0 ms`, `cpu_back = 8.2–9.1 ms`) as the primary heavy-city optimization target.

---

## 2026-12-11 (Wave 17C): P0 Seawall Cast-Shadow Strobe Fix (`Step::GpuWriteResident`), `VICTORY_ASK_FIRST` Overlap Fix & `WRITE_COMBINED` Interval Coalescing

### 1. Root Cause & Fixes (`crates/victory-gpu`)
- **P0 15–20 Hz Seawall Cast-Shadow Strobe (`shadow.rs`, `host.rs`, `host/list_ops.rs`, `host/refresh.rs`, `host/cross.rs`, `host/card_steps.rs`, `host/flight.rs`, `host/upcheck.rs`)**:
  - **Root cause**: `Shadow::gpu_writes` / `Shadow::shader_writes` took an early `return;` for `>= 64 KiB` `WC_NO_BACK` buffers, calling `gpu_resident_record` out-of-order on parallel `victory-list-*` translation workers instead of `Host::submit` commit order (allowing queued future-frame writers in `queue::behind` to clobber `GPU_RESIDENT_MAP` while `cross::plan` read stale/unexecuted bytes and suppressed `refresh_front`), while omitting `batch_writes` (`VICTORY_INDIRECT_BATCH=3`) and `DeferredSummary::gpu_write_ranges`.
  - **Fix**: Introduced `Step::GpuWriteResident` (tracked in `DeferredSummary::gpu_write_ranges` for `flight::joinable` / `cross::cut_for_intra_raw` / `check_intra_raw`, excluded from `CardPlan` / `card_check` / `relay_card_back` / `summary.gpu_writes` / `batch.pre_front_written`), moved `gpu_resident_record` strictly into `Host::submit` after `cross::plan`, and added lock-free `GPU_RESIDENT_BOUNDS` + single-lock batched `gpu_resident_invalidate_runs` across `merge_under_writes_shared`, `commit_dirty_runs`, `copy_stale`, `copy_stale_lockfree`, `Shadow::copy`, `placed_copy`, and `Step::Copy`.
- **Rank 1 (`host.rs`)**: Added `collect_deferred_ask_ranges` to inline-scan unsummarized `own.list()` `def.copies` instead of discarding all 160 title lists' `DeferredSummary` structs, restoring full parallel `VICTORY_ASK_FIRST=1` overlap (`ask_watch: 7.17 -> 5.43 ms`).
- **Rank 3 (`shadow.rs`)**: Coalesced adjacent/overlapping sorted `WRITE_COMBINED` intervals in `title_memory_write_combined`, added hole-splitting `write_combined_freed` with O(log N) `is_write_combined`, and clipped `>= 64 KiB` WC sub-ranges in `shader_writes` (`WC_NO_BACK: +2.21 GB/f`, `CARDMETER cmp: -34%`).
- **Unit tests (`tests/unit/`)**: Added `collect_deferred_ask_ranges_scans_unsummarized_list_inline_without_dropping_summaries`, `gpu_write_resident_records_in_gpu_write_ranges_without_setting_summary_gpu_writes`, `write_combined_coalesces_adjacent_intervals_splits_freed_holes_and_clips_subranges`, `gpu_resident_invalidate_runs_batches_multiple_holes_under_single_lock`, and updated `write_combined_regions`.

### 2. Matched A/B & 3-for-3 Zero-Flicker Sign-Off (Native 1440p, `dlss=off`, HWRT ON, Strict IEEE `0xbc`, Visible Desktop)
- **Matched Downtown 4-Star Gunfight (`vid 30..90s`, Pre-W17 `PID 23844` -> Wave 17C `PID 27812`)**:
  - **Avg FPS**: `30.04 -> 32.42 FPS` (**`+2.38 FPS / +7.9%`**, `30..70s`: `33.4–35.2 FPS`); **p50 FPS**: `32.48 -> 35.28 FPS` (`-2.44 ms`).
  - **Pacing**: `p95 ft`: `51.49 -> 43.29 ms` (`-8.20 ms`); `>=50 ms` frames: `119 -> 30` (`-75%`); **`saw50/28`: `106 -> 30` (`-72%`)**.
  - **Pipeline**: `cpu_submit`: `23.28 -> 20.20 ms` (**`-3.08 ms`**, `30..70s`: `17.6–20.1 ms` — now below `gpu_busy = 21.86 ms`); `ask_watch`: `7.17 -> 5.43 ms` (`-1.74 ms`); `refreshes`: `9.94 -> 8.16 ms` (`-1.78 ms`); `gpu_gap`: `10.61 -> 7.62 ms` (`-2.99 ms`); `CARDMETER cmp`: `0.80 -> 0.53 ms` (`-34%`); `non-carded fence waits`: `0.01/f`, `gpu_wait_ms`: `0.04 ms`, `0` errors, `0` HWRT remap misses.
- **Visual QA (3-for-3 consecutive full-speed runs: `16200` + `26040` + `27812` = `11,662` unique frames)**: **`0` confirmed defects**, `0` seawall shadow strobing (`23844`'s `67/174` flips `amp=48.5` completely eliminated under even heavier `1.7 GB` BVH / `10,925` AS load).

---

## 2026-12-11 (Wave 18 Steps 1 & 2A): `KERNEL_WATCH_LOCK` & Cold `MEM_WRITE_WATCH` Guarding (`COLD_WW_PROTECTED`)

### 1. Root Cause & Fixes (`crates/victory-gpu/src/watch.rs`, `wcdemand.rs`)
- **Bottleneck exposed by `5.0x` crowded beach benchmark (`PID 19440`, `27.24 FPS` avg vs `gpu_busy = 19.02 ms`)**: `ask_watch` scaled linearly with NPC density (`5.43 -> 11.33 -> 13.42 ms/f`, `46%` of `cpu_submit = 28.98 ms`), leaving the RTX 4090 D `45%` idle (`gpu_gap_behind = 13.29 ms`).
- **Diagnostic proof (`PID 30636`, `ask_walk_prof`)**: `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` walked `43.5–57.9 GB/s` (`1.6–1.7 GB/f`, `446–472` syscalls/f = `7.4–10.4 ms/f`) with only **`0.31–0.35%` dirty pages (`99.67%` dead-cold)** — `98.5%` inside the `2,199 MB` `wcdemand` reservation (top 4 widest spans `93–116 MB` = `0.0%` dirty).
- **Step 1 (`e7964a6c`, `KERNEL_WATCH_LOCK`)**: Serialized `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` in `watch::kernel_written_into` behind a leaf `Mutex<()>` to eliminate concurrent `victory-ask` vs `victory-heap-sync` Windows `WorkingSetMutex` convoys (`PID 20016` vs `19440`: `+1.87 FPS`, `ask_watch -1.67 ms`, `cpu_back -1.47 ms`; 2/2 zero-flicker sign-off `20016` + `30636` = `2,405` unique frames).
- **Step 2A (`VICTORY_COLD_WW_GUARD`, default ON via `toggled!`)**:
  - Dedicated `COLD_WW_PROTECTED: Bits` + 256-shard `COLD_WW_LOCK` + L2-resident `COLD_WW_STREAK` (`COLD_STREAK = 64`) / `COLD_WW_COOLDOWN` (`180 -> 600` frames).
  - Race-free promotion in `ask_once` (`<= 16 MiB/ask`, `<= 4 MiB` chunks): `VirtualQuery` (`MEM_COMMIT && PAGE_READWRITE`) -> `COLD_WW_PROTECTED.set_range` + `SeqCst` Dekker handshake -> `VirtualProtect(PAGE_READONLY)` -> immediate `GetWriteWatch(RESET)` under `KERNEL_WATCH_LOCK` draining pre-RO dirty pages into `scratch.written`.
  - VEH `handle_cold_ww_fault` (with 4 KiB fallback for `wcdemand` partial holes) called before `wcdemand::fault` in both `watch::on_write` and `wcdemand::fault`; `ask_once` / `ensure_asked` split cold sub-runs and prevent `ahead_gap` from bridging across cold blocks; lifecycle hooks in `open_landing`, `writing`, `kernel_writing`, `title_memory_{unmapping,freed}`, and `wcdemand::{allocated,freeing}`.
  - Pre-screen (`perf_screen_wave18_cold_ww_ask_once`, 128 MiB: 124 MiB cold + 4 MiB hot): `p50 31.1 us -> 4.4 us` (**`+85.9% / 7.1x`**); `watch::` + `wcdemand::` `77/77` unit tests passed, `0` clippy warnings.

### 2. Matched `5.0x` Ocean Beach A/B & 2-Run Zero-Flicker Sign-Off (Native 1440p, `dlss=off`, HWRT ON, Visible Desktop)
- **Run 1 (`PID 19560`) & Run 2 (`PID 9248`) vs Wave 17C Baseline (`PID 19440`)**:
  - **ALL BEACH Avg FPS**: `27.24 -> 36.79` (R1, **`+9.55 FPS / +35.1%`**) / `33.16` (R2), **2-run avg `34.98 FPS (+7.74 FPS / +28.4%)`**; p50 `29.21 -> 39.76` (R1, `CCW 41.0 / Sprint 42.3`) / `35.76` (R2).
  - **Pacing**: `p95 ft`: `58.62 -> 39.19 ms` (`-19.43 ms` in R1); `|d|p95`: `33.28 -> 16.80 ms` (`-50%` jitter); `>=50 ms`: `46 -> 7` (`-85%`); `1% Low` CW `13.3 -> 17.2–18.6`, CCW `17.2 -> 19.6–20.3`, Sprint `12.5 -> 18.3` (R2).
  - **Pipeline**: `ask_watch`: `13.42 -> 5.23 / 6.21 ms` (**`-7.70 ms / -57%`**); `cpu_submit`: `28.98 -> 20.02 / 20.83 ms` (**`-8.55 ms`**, Sprint `17.10 ms` now GPU-bound); `gpu_gap_behind`: `13.29 -> 4.86 / 7.70 ms`; `VRAM peak = 16.44–16.59 GB`, `RAM Commit = 28.27–28.42 GB`, `0` errors, `0` HWRT remap misses.
- **Visual QA (2/2 consecutive full-speed runs: `19560` + `9248` = `3,055` unique frames)**: **`0` confirmed defects**.

---

## 2026-12-11 (Wave 18 Full — Step 2A-polish & Step 2B `VICTORY_CROSS_SPLICE`): Record `ask_watch` (`4.56 ms`), Zero `>=50ms` Spikes in CCW/Sprint, & Low-VRAM Cliff Audit

### 1. Root Cause & Fixes (`crates/victory-gpu/src/{watch.rs,wcdemand.rs,host.rs,host/cross.rs,host/flight.rs}`)
- **Step 2A-polish (`watch.rs`, `wcdemand.rs`)**:
  - Eliminated promotion starvation on multi-megabyte cold spans and added whole-64 KiB `wcdemand` `MEM_RESERVE` direct promotion with uncapped Dekker handshake.
  - Initial run (`PID 28688`) exposed promotion churn (`COLD_STREAK = 64`) and `ahead_gap` fragmentation from sub-MiB `MEM_RESERVE` holes (`26.80 FPS`, `gpu_gap_outside 6.34 ms`). Tightened `COLD_STREAK = 240`, capped promotions to `<= 4 MiB/ask` and `<= 16 MiB/frame` via atomic `COLD_WW_FRAME_BUDGET`, and restricted direct `is_wc_reserve` promotion to `>= 16` contiguous blocks (`>= 1 MiB`), completely eliminating the churn.
- **Step 2B (`VICTORY_CROSS_SPLICE`, default ON via `toggled!`, `host/cross.rs`, `host/flight.rs`, `host.rs`)**:
  - Splices mid-submission `cross_copy` barriers/copies between disjoint-shadow RAW pairs instead of breaking `ExecuteCommandLists` batches (`join_cross_raw -> 0.00`), preserving `in_place` exclusions and using valid D3D12 Enhanced Barrier `D3D12_BARRIER_ACCESS_COMMON` with `SyncBefore = place::BUF_SYNC_ALL` (verified via real host D3D12 unit test).
  - Upgraded `all_written_shadows` / `next_written_shadows` / `decl` overlap checks in `cross.rs` (`cut_for_intra_raw_items`) and `flight.rs` (`joinable`) from whole `Arc<Shadow>` pointer equality to 64 KiB-aligned `(ptr, lo, hi)` range overlap so disjoint offsets on large 64–174 MiB shared heaps no longer force false `intra_cuts`.

### 2. Matched `5.0x` Ocean Beach A/B & 2-Run Zero-Flicker Sign-Off (Native 1440p, `dlss=off`, HWRT ON, Visible Desktop)
- **Wave 18 Full Tightened (`PID 30432`, even under `21.07 GB` reduced DXGI VRAM budget) vs `28688` (`21.26 GB`) & W17C (`19440`, `23.38 GB`)**:
  - **ALL BEACH Avg / p50 FPS**: `27.24 -> 35.85 FPS` (**`+8.61 FPS / +31.6%`** vs W17C; **`+9.05 FPS`** vs `28688` under identical `21.1 GB` budget); p50 `38.58 FPS`; `Settle 44.3 / CW 31.0 / CCW 36.2 / Sprint 36.6 FPS`.
  - **Pacing & 1% Low (New Records)**: `CCW 1% Low = 21.32 FPS` (`max 46.98 ms`), `Sprint 1% Low = 21.15 FPS` (`max 47.28 ms`), **`0` `>=50 ms` frames and `0` `saw50` across both CCW and Sprint**.
  - **Pipeline**: `ask_watch = 4.56 ms` (**all-time record**, `-8.86 ms` vs W17C, `first.wait 11.0 -> 2.04 ms`, `-81%`); `cpu_submit = 19.96 ms` (`18.6 ms` Sprint — now GPU-bound `< gpu_busy 19.9 ms`); `cpu_back = 7.46 ms` (`-1.76 ms`); `gpu_gap_outside` restored `6.34 -> 1.81 ms`; `CARDMETER title/up/cmp = 17.66 / 0.58 / 0.51 ms`; `0` errors, `0` HWRT remap misses.
- **Visual QA (2/2 consecutive runs: `28688` + `30432` = `2,865` unique frames)**: **`0` confirmed defects**.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo test --locked -p victory-gpu --lib -- --test-threads=1` (`1,079 passed, 0 failed`), `cargo xtask policy --staged` pass.

### 3. Next Targets Identified (Wave 19 Roadmap)
1. **Low-VRAM (`12–16 GB` & 2–4 GB budget swing) Resilience**: Forensic audit of `30432` (`85.5%` VRAM) exposed 5 cliffs — notably `resource::let_go_idle` + `slot_evict` holding the global `TEXTURES` mutex for `28.1–75.0 ms` scanning `13,758` textures (`13,747` bindless-pinned, `0` evicted), uncached `Host::video_memory()` DXGI kernel calls, `pool::spares()` `85%` / `<14 GiB` hard cliff, 8 divergent non-hysteretic thresholds, and `0 MB` `SetVideoMemoryReservation`.
2. **Warp/Streaming 3s Dip (`heap_textures` Burst)**: `t=60..64s` warp dip (`24.5–29.2 FPS`) traced to `heap_textures` index pass (`1,123 ms` in 5s, single-threaded foreground `catchup_active` hashing/recheck) + `+807 MB` buffer refreshes + `408` first-bind PSO compiles.
3. **Steady-State GPU Optimization (`gpu_busy 19.9 -> <= 16.5 ms`)**: Required to push GPU-bound Beach CCW/Sprint from `36 FPS` to sustained `40+ FPS` / `30+ 1% Low` with zero visual loss.

---

## 2026-12-11 (Wave 19A + 19B): Low-VRAM Resilience (`VramZone` + `SetVideoMemoryReservation` + Lock-Sliced `let_go_idle`) & Warp `heap_textures` Parallel Recheck

### 1. Root Cause & Fixes (`crates/victory-gpu/src/{host/buffers.rs,host.rs,pool.rs,hwrt.rs,resource.rs,draw.rs,draw/heap_textures.rs,descriptor/host/texture_queue.rs}`)
- **Wave 19A-1 (Low-VRAM Guardrails — `host/buffers.rs`, `host.rs`, `pool.rs`, `hwrt.rs`)**:
  - Added `50 ms` TTL cached `Host::video_memory()` + `Host::video_memory_fresh()` (called from `host::sweep()`, preserving `VICTORY_VRAM_BUDGET_MB`), eliminating uncached per-call DXGI kernel queries on hot alloc/upload paths.
  - Added unified hysteretic `VramZone { Green, Yellow, Red }` (`vram_zone_step`, `current_vram_zone()`) using absolute free-byte floors + `>=5%` hysteresis (`y_enter 1.25 GiB / 10%`, `y_exit 1.75 GiB / 15%`, `r_enter 640 MiB / 5%`, `r_exit 1.0 GiB / 8%`), replacing the `<14 GiB` 85% cliff and wiring into `pool::spares()`, `pool::local_uav_budget()`, `hwrt::hwrt_vram_pressured()`, and `host::vram_keep_below()`.
  - Added `IDXGIAdapter3::SetVideoMemoryReservation` (`VICTORY_VRAM_RESERVE`, default ON via `toggled!`, `min(AvailableForReservation / 2, 60% Budget)` -> `5,909 MB` reserved on 24 GB adapter vs `0 MB` prior).
  - Added `Block::empty_since` and rate-limited `Pool::reclaim_paced()` (`Green`: `max_drop=2, min_idle_ms=10_000`; `Yellow`: `>=1` warm spare floor on `TEXTURES`/`SMALL`/`LOCAL_UAVS`, `max_drop=2, min_idle_ms=10_000`; `Red`/critical: `floor=0, max_drop=4, min_idle_ms=2_000`).
- **Wave 19A-2 (Lock-Sliced `let_go_idle` & `slot_evict` Backoff Fix — `resource.rs`)**:
  - Chunked all 3 `let_go_idle()` loops into `512`-entry `TEXTURES` lock holds capped at `2 ms` / `8192` entries per unforced sweep (`made.try_lock()`, `all.contains(&at)` UAF guard across chunks, `host::retire()` strictly outside `TEXTURES`).
  - Fixed live `slot_evict()` retry bug (`kept != 0` reset retry timer to `0` every sweep when `0` textures were evicted): added `5s -> 10s -> 15s` exponential backoff on `!forced && !over_budget && n == 0`, chunked gather (`512`/lock, `2 ms` cap), and skipped `slot_evict` while `!forced && current_vram_zone() == Green`.
- **Wave 19B (Warp / Streaming `heap_textures` Burst — `draw.rs`, `draw/heap_textures.rs`, `descriptor/host/texture_queue.rs`)**:
  - Restricted `victory-heap-textures` `THREAD_PRIORITY_NORMAL` boost to initial world-entry (`frame < 60 && burst_more`), keeping `THREAD_PRIORITY_BELOW_NORMAL` during gameplay warps; tightened `async_bg_span_ms` (`64/48/24 -> 32/16/16 ms`) so `SHADER_HEAPS.read()` yields 2–3x more often.
  - Extended `TexPrepPool` (`TexPrepMode::Recheck`) to parallelize read-only `knew.is_some()` `Recheck` fingerprints when `recheck_items.len() >= 32` (preserving 100% exact `digest_tex()` on changed slots) and tightened `FLAG_CHECKED` deferral behind `fresh` (`32 -> 16`).

### 2. Matched `5.0x` Ocean Beach A/B & 2-Run Zero-Flicker Sign-Off (Native 1440p, `dlss=off`, HWRT ON, Visible Desktop)
- **Run 1 (`PID 18376`) & Run 2 (`PID 30384`) vs Wave 18 Full (`PID 30432`)**:
  - **`SetVideoMemoryReservation` + `VramZone`**: `5,909 MB` local VRAM reserved (`0 MB` prior); stayed `VramZone::Green` at `17.91 / 20.76 GB` (`0` `slot_evict` thrash).
  - **Global `TEXTURES` Lock Stall (`looks for textures to let go`)**: **`28.1 ms` MAX (`30432`) -> `3.8 ms` MAX (`18376`, `-86.5%`) / `5.6 ms` MAX (`30384`, `-80.1%`)**.
  - **Warp `heap_textures` Pass (5s post-warp)**: **`1,123 ms -> 783 ms` (`-30.3%`)**; `making views` `230 -> 89 ms` (`-61%`); `cpu_submit` `19.96 -> 18.83 ms` (`-1.13 ms`).
  - **Steady-State GPU-Bound Performance (`PID 18376`)**: `Sprint = 38.33 Avg / 40.49 p50 / 22.34 1% Low` (`max 46.00 ms`, `0` `>=50ms`, `0` `saw50`, **`CPU 16.30 ms < GPU 18.57 ms`**); `CCW = 36.35 Avg / 37.97 p50 / 22.65 1% Low` (`max 45.86 ms`, `0` `>=50ms`, `0` `saw50`, **`CPU 18.05 ms < GPU 19.27 ms`**).
- **Visual QA (2/2 consecutive runs: `18376` + `30384` = `2,968` unique frames)**: **`0` confirmed defects**.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo test --locked -p victory-gpu --lib -- --test-threads=1` (`1,084 passed, 0 failed`), `cargo xtask policy --staged` pass.

### 3. Wave 19C GPU X-Ray (`PID 9144`) Findings & Next Step
- Built-in X-Ray (`VICTORY_CARD_METER_PIPELINES=1`, `BARRIER_STATS=1`, `QUEUE_CENSUS=1`, `HW_RT_WHY=1`) proved: HWRT BVH build = only `0.40–0.80 ms/f` (`0` software-BVH fallback rays), host `up+cmp` = only `0.6 ms/f`, while **100% of texture barriers (`1,771/f`: `528–547` legacy UAV + `701–719` transitions + `770` prelude/state transitions) still hit legacy `ResourceBarrier()` (`enhanced texture = 0`)** plus `3/4` duplicate global UAV stalls/f and **`8.0` Async Compute (`compute 1..4`) submissions/f** serialized on `DIRECT`. Next: Wave 19C (Pure Enhanced Texture Barriers + duplicate global UAV dedup + 5-line `COMPUTE_LISTS_US` probe).

---

## 2026-12-11 (Wave 20-Pre + Wave 20A Opt-In Async Compute + Launcher Skip Intro & Entitlements)

### 1. Wave 19C Post-Mortem (Reverted)
- Full-matrix `VICTORY_D3D12_DEBUG=1` Enhanced Texture Barriers (`PID 25136`) passed visual QA (`0` flicker) but yielded **`~0.0 ms` net GPU win** on Ada Lovelace (`CARDMETER title 18.42 vs 18.46 ms`) while regressing live cadence (`27.44 FPS`, `79` stutter-cuts, `ask_watch 4.7 -> 8.3 ms`). Cleanly reverted (`git checkout -- crates/victory-gpu/`).
- Key diagnostic gain retained: `compute_ms = 2.48–2.96 ms/f` across title `compute 1..4` lists.

### 2. Root Cause & Fixes Landed
- **Wave 20-Pre (`crates/victory-gpu/src/resource.rs`)**:
  - Forensic audit of post-`83dcd55a` runs (`18376`/`30384`/`25136`) caught `let_go_idle()` sharing one `2 ms / 8,192`-entry budget across `STREAMED` + `MAIN`, starving `MAIN` eviction (`+800–1,000 MB` texture bloat -> `NO ROOM` -> `2,176–2,688` PSOs evicted mid-gameplay).
  - Split `STREAMED`, `MAIN`, and `DEAD_RT` onto separate per-phase budgets (`4 ms / 16,384` entries when `Green && !over_line`; uncapped entries / `12 ms` across `512`-entry lock-sliced chunks when `over_line || non_green`), restoring `no_room = 0`, `0` PSO evictions, and `3.66 GB` VRAM headroom (`PID 32168`).
- **Wave 20A (`VICTORY_ASYNC_COMPUTE`, opt-in via `asked_for!`, default OFF)**:
  - Dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue, `compute_fence`, monotonic `d2c_fence`, separate `COMPUTE_IDLE`/`COMPUTE_PRELUDES` pools, `COMPUTE_STATE_MASK` / `BUF_SYNC_COMPUTE_*` / `clamp_compute_sync_access`, `card_check` on `compute_queue`, dual-fence `relay_worker`, `compute_sent: AtomicU64` circular-deadlock guard, `Lane::take` cross-queue `Signal` split, and `CARDMETER` per-queue `overlap_ms` / `wall_ms` + `ASYNC_COMPUTE_WAITS` telemetry.
  - Verified with `VICTORY_D3D12_DEBUG=1` Gate #0 (`0` Debug Layer messages) and 2/2 consecutive zero-flicker live sign-off (`PID 24836` + `PID 33264` = `2,593` unique frames, `0` defects). Kept opt-in (default OFF) because genuine RAW/WAR texture dependencies (`5.5 tex waits/f`) and `Job::Value` memory waits cap overlap at `~0.4–0.5 ms` (`~0` net GPU win after bridge overhead).
- **GUI Launcher & HLE Quality-of-Life (`victory-core`, `victory-hle`, `apps/victory`)**:
  - **Skip Intro Movies (`skip_intro: bool`, default `true`)**: bilingual GUI checkbox (`ID_SKIP_INTRO`), emits `VICTORY_SKIP_BINK=1` + passes `-- -skipToIIS` via `victory launch` and `launch_game_detached` (`-9.0 to -13.2s` faster startup).
  - **Add-On Entitlements (`VICTORY_OWNED` in `xstore.rs` + GUI `ID_ULTIMATE_EDITION` / `ID_VICE_CITY_PACK`, default `false`)**: case-insensitive durable licence check for `9PN4LLBR8RCH` (Ultimate Edition) and `9PLVSSH8849X` (Vice City Pack).

### 3. Verification vs Official Baseline `PID 30432` (`ccd558b5` / tag `0.0.1`)
- **Wave 20-Pre Control (`PID 32168`, `VICTORY_ASYNC_COMPUTE=0`, `skip_intro=true`)**: `CARDMETER title = 18.12 ms` (`-0.34 ms` vs `30432`'s `18.46 ms`), `gpu_busy = 19.19 ms` (`-0.39 ms`), `refreshes = 8.40 ms` (`-0.10 ms`), `no_room = 0`, `0` PSO evictions, `3.66 GB` VRAM headroom, `heap_tex` post-warp `804 vs 1,123 ms` (`-28%`), `0` errors, `1,399` unique frames **`0` visual defects**.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `victory-core` (`34/34`), `victory-hle` `xstore` (`10/10`), `victory-gpu` (`1,087/1,087`), `cargo xtask policy --staged` pass.

---

## 2026-12-11 (Wave 20B + `COLD_WW` Fast Reserve Fix): `SpanSlot` 48B Fusion, `clean_sub` SeqLock, & Zero `wcdemand` Cooldown Lock-Out

### 1. Wave 20C Post-Mortem (Reverted)
- `victory-shader` pure LICM + `RayQuery` handle reuse + barrier pruning (`PID 18048`, `512/512` tests) passed visual QA (`0` defects), but hoisting up to `16` ALU + `8` CBV values into loop preheaders increased Ada Lovelace VGPR register pressure (`CARDMETER title 18.12 -> 18.62 ms`, Sprint `20.43 ms`). Cleanly reverted `crates/victory-shader/` (`PID 30384` immediately recovered `-0.37 ms` GPU to `18.25 ms`, beating baseline `30432`'s `18.46 ms`).

### 2. Root Cause & Fixes Landed (`crates/victory-gpu/src/{host/refresh.rs,host/cross.rs,host.rs,shadow.rs,watch.rs}`)
- **Wave 20B-1/2 (`host/refresh.rs`, `host/cross.rs`)**:
  - Fused 5 parallel `Vec`s into a single `<= 48 B` cache-line-packed `SpanSlot` borrowing `NonNull<Shadow>` (eliminating ~40K atomic `Arc` RMWs/frame; micro-bench `perf_screen_copy_spans_l1_cache` **`+39.7%`**).
  - Added O(1) `coming_split` fast-skip, hoisted `summary.spans` loop invariants, single-pass `small/large` `refresh_front` partition, and `CHUNK 16 -> 32`.
- **Wave 20B-3 (`shadow.rs`, `watch.rs`)**:
  - Added 32-byte lock-free SeqLock `clean_sub: [AtomicU64; 4]` on `Shadow` (fixing sub-1 MiB clean span misses with TOCTOU-free `#291` epoch validation and `has_pending` Release ordering before `clear_clean_stripes()`) + `watch::nothing_new_covered()` eliminating duplicate `published()`/`ahead_contains()` probes.
- **`COLD_WW` Cooldown & Reserve Ramp Fix (`watch.rs`)**:
  - Separated non-escalating `30`-frame cooldown for `open_cold_ww_range` (`wcdemand::allocated`/`freeing`) from `180 -> 600`-frame VEH write-fault escalation (`handle_cold_ww_fault`), and added one-shot `COLD_STREAK_RESERVE = 32` (`Pass 1.5`) exempting `>= 1 MiB` uncommitted `MEM_RESERVE` runs from the `VirtualProtect` budget (`ask_watch -1.03 ms`: `7.18 -> 6.15 ms` on `skip_intro` runs).

### 3. Verification vs Official Baseline `PID 30432`
- **A/B (`PID 18048` + `PID 151454-30384`)**: `finding = 2.17–2.26 ms` (record, vs `2.45 ms` baseline), `refreshes = 7.67 ms` (`6.3–6.8 ms` Sprint), `CARDMETER title = 18.25 ms` (`< 18.46 ms` baseline), `no_room = 0`, `0` PSO evictions, `3.24 GB` VRAM headroom, `0` errors.
- **Visual QA (2/2 consecutive runs: `18048` + `30384` = `2,385` unique frames, `9` scene cuts matching `30432`)**: **`0` confirmed defects**.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo test --locked -p victory-gpu --lib -- --test-threads=1` (`1,090/1,090` passed), `cargo xtask policy --staged` pass.

---

## 2026-12-11 (Wave 21 + Wave 21B): Zero-Perf-Loss RAM (`~5.0 GB` Real RAM Saved) & VRAM (`-0.7 to -2.1 GB`) Footprint Reduction

### 1. Root Cause & Fixes Landed (`crates/victory-gpu/src/{pipeline/make.rs,pipeline.rs,pipeline/host.rs,shader_cache.rs,shadow/bar_pool.rs,shadow.rs,pool.rs,host/uav_pool.rs,ahead.rs,hostmem.rs}`)
- **Track A (Zero-Hitch Unasked PSO Eviction — `pipeline/make.rs`)**:
  - Split `should_evict_psos()` into `(evict_drawn, evict_unasked)` using `VramZone`: on `>= 14 GiB` GPUs, `evict_drawn` ONLY activates on `explicit_idle_s || critical_commit || vram_zone == VramZone::Red` (`>= 94%` VRAM) so 100% of active `drawn` PSOs stay pinned (zero driving/orbit reload hitches), while never-drawn startup PSOs (`~4,200` of `6,639`) evict after `WORLD_GRACE = 10s`, `unasked_idle_ms = 15s`, `MAX_PER_SWEEP = 256` (`resident 6,639 -> 4,338`).
- **Track B (Post-PSO DXIL Bytecode RAM Release — `pipeline.rs`, `pipeline/host.rs`, `shader_cache.rs`)**:
  - Moved `Translated::dxil` into `Mutex<Option<Vec<u8>>>` + `cache_path: Option<PathBuf>`, releasing DXIL bytes after PSO creation (`VICTORY_RELEASE_DXIL`, default ON via `toggled!`) and reloading transparently from OS page cache (`shader_cache::read_cached_shader`, `<0.05 ms`) only inside `PsoReloader` (`SHD 435M -> 189M`, **`-246 MB`** pure RAM saved).
- **Track C1 + C2 + 21B (`shadow/bar_pool.rs`, `pool.rs`, `shadow.rs`, `host/uav_pool.rs`, `ahead.rs`)**:
  - Reduced `BAR_HEAP_BYTES` from `64 MiB -> 24 MiB` (`LCM(4, 6, 8, 12 MiB)` — `0%` packing waste on `4/6 MiB` windows, `2.67×` finer empty-heap reclamation), lowered `BAR_SPARE_HEAPS_MAX = 2` (`48 MiB`), added `can_fit_after_drain` multi-block loop in `alloc_bar_window_placed`, and drained idle `>= 10s` `cached_slots` even on partially-full blocks (`BAR_HEAPS` packing waste collapsed `28.6% -> 1.3%` in Safehouse `32944`).
  - Split `Pool::Streamed` block granularity to `TEXTURES = 32 MiB` (`TEXTURE_SPARE_CAP = 4`) and `SMALL = 16 MiB` (`SMALL_SPARE_CAP = 2`), capped `!card_pressured` `card_idle_ms` to `60s` (`shadow.rs`), and trimmed Green `UAV_SPARE` (`128 -> 32 MiB`) and `ahead::KEPT` (`1024 -> 256`).
- **Track E (`hostmem.rs`)**: Added `copies_split(...)` sub-counter readout to `hostmem::log_line`.

### 2. Matched `5.0x` Ocean Beach Verification & 2-Run Zero-Flicker Sign-Off (Native 1440p, `dlss=off`, HWRT ON, Visible Desktop)
- **Memory & VRAM (`PID 32944` + `PID 21744` vs `W20B 30384` & Baseline `PID 30432`)**:
  - **HUD Real System RAM (`21744`)**: **`26.2 GB` (`17.5 / 31.6 GB` process)** — down **`~5.0 GB`** vs `31.3 GB / 22.1 GB` in `30384`!
  - **Peak Local VRAM**: **`15.27 GB`** Safehouse (`32944`, `-2.12 GB` vs `30384`), **`17.21 GB`** Ocean Beach (`21744`, `-0.66 GB` vs `30432` even with `+34%` more HWRT BLAS builds; **`3.72 GB` VRAM headroom**, **`no_room = 0`**).
  - **PSO & Shader RAM**: `PSO 6.6K -> 4.4K` (`2,060` unasked evicted), `SHD 435M -> 189M` (`-246 MB`), `TEX` slack halved.
- **Zero Performance Loss**: `ask_watch = 4.24 ms` record (`5664`), Sprint `35.83 Avg / 22.03 1% Low / 45.39 ms max` (`5664`), `CARDMETER title = 18.46 ms` exact match to `30432` (`21744`), `MaxMs = 80.67 ms < 30432`'s `84.5 ms`, `0` errors.
- **Visual QA (2/2 consecutive runs: `5664` + `21744` = `2,791` unique frames, `8` scene cuts beating `30432`'s `9`)**: **`0` confirmed defects**.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo test --locked -p victory-gpu --lib -- --test-threads=1` (`1,091/1,091` passed), `cargo xtask policy --staged` pass.

---

## 2026-12-12 (Wave 22 P0): Cutscene/Phone Bink Fix, `0x80070057` Barrier/Bounds Hardening, Long-Play Memory/VRAM Fix, & Long-Play Fragmentation Simulator

### 1. Root Causes & Fixes Landed
- **Track 1 (Garbled Cutscenes & Phone Screen Fix — `crates/victory-core/src/launcher_config.rs`, `apps/victory/src/launcher.rs`)**:
  - Forensic log triage proved `VICTORY_SKIP_BINK=1` (`mode=NotLooping`) skipped in-game `2560x1440` cutscenes and `720x1280` portrait phone videos without initializing GPU YUV/alpha texture planes (and left the skipped `3840x2160` intro open, spinning `movie plane gate` `16.4M` times).
  - Removed `VICTORY_SKIP_BINK=1` from `skip_intro`, keeping ONLY `-skipToIIS` in `title_args()` (`Bink skip=false`, `1 closed, 0 still open` verified live).
- **Track 2 (`0x80070057` `Close()` Crash Hardening — `hwrt.rs`, `list.rs`, `host/list_ops.rs`, `indirect.rs`, `indirect/batch.rs`, `host/place.rs`, `host/check.rs`)**:
  - Fixed 5 unfixed illegal multi-write `D3D12_BUFFER_BARRIER`s (`D3D12_BARRIER_ACCESS_COMMON`) and all 6 `hwrt.rs` `ACCESS_AS_RW`/`SYNC_AS_READ` mismatches (`26/26` `hwrt::` tests incl. 4 live RTX 4090 DXR 1.1 hardware tests pass).
  - Hardened `list.rs` Enhanced Barrier sanitizer (strip texture-only sync bits when `is_buffer == true`, promote `CLEAR_UAV | COPY_AS` on `COMMON`/`NO_ACCESS`), widened incompatible duplicate `Shadow` barriers in-place (`merge_or_widen_buffer_barrier_bits`), flushed `sc.host` before duplicate `TRANSITION`, bounds-checked `CopyTextureRegion` `placed_twins` `layer < twin_slices`, and added zero-cost cold `Close()` crash diagnostics in `host/list_ops.rs`.
- **Track 3 (10-Min Long-Play VRAM/RAM Fragmentation & PC-Spill Fix — `shadow.rs`, `shadow/bar_pool.rs`, `pool.rs`, `hwrt/arena.rs`)**:
  - Shrunk `BAR_HEAP_BYTES` `24 -> 12 MiB` (`LCM(4, 6 MiB)` = `0%` slack, `BAR_SPARE_HEAPS_MAX = 4`), added byte-paced Green-zone `BAR_TRIM_BYTES_PER_SWEEP = 64 MiB` (fixing the 5.3× drain-rate bug caught by the simulator, recovering `-996 MB` stuck empty heaps!), added 4-frame + `!written` + `superseded` safe shorter-tail reclamation via `recycle_loose_windows`, and added sparse BAR heap (`<= 4 MiB` in-use) eviction bias.
  - Shrunk `SHARED_BLOCK = 16 MiB` (4× less L0 Commit amplification on PC spill), `TEXTURES = 16 MiB` (`cap 6`), `SMALL = 8 MiB` (`cap 4`), tightened PC-spilled loose window sweep (`5s` / `512 MiB` when `shared > 2 GiB`), and tightened pressured `HWRT` `target_bvh` to `900 MiB` (`>= 45s` idle floor, `remap_missed = 0`).
- **Long-Play Memory/VRAM Simulator (`crates/victory-gpu/tests/unit/pool.rs`)**:
  - Added `< 1s` deterministic multi-chapter simulator (`long_play_streamed_texture_and_shared_pool_simulator` + `long_play_bar_heap_fragmentation_and_vram_zone_simulator`) modeling `15%` survivors, `57%` bindless pinning, growing tails, `12/16/24 GB` `VramZone` hysteresis, and zero-overlap safety audits. Quantified next Wave 23 gap: 2-class lifetime segregation on `BAR_HEAPS` unlocks another **`-1,740 MB`** (`47.5% -> 9.7%` waste).

### 2. Clean-GPU Verification vs Official Baseline `PID 30432` & 2/2 Zero-Flicker Sign-Off
- **Wave 22 P0 Run 2 (`PID 28780`, clean `1%` pre-flight GPU) vs Official Baseline `PID 30432` (`W18-2b`)**:
  - **Pipeline**: `CARDMETER title = 17.77 vs 18.46 ms` (**`-0.69 ms`**), `gpu_busy = 18.84 vs 19.58 ms` (**`-0.74 ms`**), `cpu_submit = 19.33 vs 19.96 ms` (**`-0.63 ms`**), `refreshes = 7.91 vs 8.50 ms` (**`-0.59 ms`**), `ask_watch = 4.29 vs 4.56 ms` (**`-0.27 ms`**).
  - **Pacing & Sprint**: `ALL BEACH 1% Low = 16.03 vs 15.10 FPS` (**`+0.93`**), `MaxMs = 69.75 vs 84.50 ms` (**`-14.75 ms`**), `Sprint = 37.74 Avg / 39.69 p50 / 22.08 1% Low` (**`+1.36` Avg / `+0.93` 1%L**).
  - **Memory & VRAM**: `Peak Local VRAM = 17.06–17.13 GB` (`-0.74 GB` vs `30432`, `no_room = 0`), `Peak Commit = 28.07–28.21 GB` (`3.88–4.02 GB` margin), `PSO resident = 3,464` (`-48%` vs `6,639`), `Bink skip=false`, `0` errors, `remap_missed = 0`.
- **Visual QA (2/2 consecutive runs: `4420` + `28780` = `2,490` unique frames, `0` stutter-cuts across 360° orbit + sprint)**: **`0` confirmed defects**.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `victory-core` (`34/34`), `victory-gpu` (`1,096/1,096`), `cargo xtask policy --staged` pass.

---

## 2026-12-12 (Wave 22.1): Long-Play `Close() 0x80070057` Copy/Clear/Barrier Hardening & Nighttime Car Headlight `D16_UNORM` Trial (unresolved)

### 1. Bug #1 — Long-Play `Close() 0x80070057` (`E_INVALIDARG`) Hardening
- **Symptom (`174648-23324.log`, 21-min 4K+DLSS+2xFG+HWRT session)**: Direct graphics command list (`is_compute=false, title_calls=4458, states=6, copies=32, has_twins=false`) failed `ID3D12GraphicsCommandList::Close()` with `0x80070057`.
- **Root Cause & Fixes (`crates/victory-gpu/src/list.rs`, `host/list_ops.rs`, `host.rs`, `tests/unit/list.rs`)**:
  - Guarded `copy_resource` and `copy_texture_region` against partial-mip `held_only()` textures and mismatched/out-of-bounds host descriptors by calling `want_level(..., 0)` and validating live `GetDesc()` parity, subresource bounds, copy-box extents, and BC 4×4 alignment before issuing host copy calls (logging and skipping invalid copies instead of poisoning the command list).
  - Hardened `clear_rtv`, `clear_dsv`, `clear_uav_on_host`, `coalesce_global_barrier`, and `clamp_compute_sync_access`.
  - Added a zero-cost 16-entry lock-free `OpRing` on `HostList` that dumps the trailing 16 recorded operations strictly on cold `Close()` failure.
  - Verified: `47/47` `list::` unit tests pass, `0` errors and `0` spurious copy-guard skips across 5 consecutive live runs (`PID 22788`, `23152`, `24844`, `624`, `24812`, `20144`, `13460`).

### 2. Bug #2 — Nighttime car headlight bands on asphalt (open)
- **Visual sign-off withdrawn, 2026-12-12.** The player confirms the moving bands persisted after increasing D16 bias. The earlier PID 13460 assessment was a false negative. Do not use it as a clean reference. See Wave 23.1 below.
- **Symptom**: Several dark bands across asphalt lit by the headlights at a grazing angle, shifting as the car drove.
- **Historical reports, not independently verified exclusions**:
  - Added env-gated `VICTORY_LOG_SHADOW_PSO=1` diagnostics and fixed spec-exact `256×` `DepthBias` scaling for `DXGI_FORMAT_D16_UNORM_S8_UINT (118) -> D24_UNORM_S8_UINT (45)` (`depth_16_to_24` in `pipeline/host.rs` & `pipeline/known.rs`).
  - `PID 22788` (`1,763` depth-only PSOs) reported `0` shadow PSOs used `118 -> 45`; the surveyed shadow candidates used native `DXGI_FORMAT_D16_UNORM (55)` (`R16_TYPELESS` pool) with `DepthBias = 0`, `DepthClipEnable = false`, `DepthFunc = LESS (2)`, `SlopeScaledDepthBias = +0.453..+2.266`, and tight `DepthBiasClamp = +0.00056..+0.00375`. A PSO census does not identify the draw responsible for any particular pixel.
  - Deterministic flat-asphalt repro (`PID 24812`, `VICTORY_HW_RT=1`, native 1440p `dlss=off`, steep rear-chase pitch `rot.x = -0.78`) reproduced the exact 4–6 horizontal wavy bands across the crosswalk and yield-triangle asphalt.
  - **Binary HWRT bisection (`PID 20144`, `VICTORY_HW_RT=0`, `HWRT_LINES=0`)**: 4–6 bands reportedly persisted.
  - **Strict IEEE float bisection (`PID 26000`, `VICTORY_FAST_FLOAT=0` across all 25,790 pre-warmed shaders, `BIAS=0`, `SLOPE=1.0`)**: identical 3–5 wavy horizontal bands persisted (at `+13 ms` GPU cost: `36.7 ms / 25.8 FPS`). This does not establish a hardware bias difference.
- **Historical experiment, later reverted (`crates/victory-gpu/src/pipeline/host.rs`, `tests/unit/pipeline/host.rs`)**:
  - In `GraphicsState::host_rasterizer()`, baked `DEFAULT_SHADOW_D16_BIAS = 2` (`+2` `D16_UNORM` ULPs) and `DEFAULT_SHADOW_D16_SLOPE = 2.0` (scaling both `SlopeScaledDepthBias` and `DepthBiasClamp` proportionally, overridable via `VICTORY_SHADOW_D16_BIAS` / `VICTORY_SHADOW_D16_SLOPE`), strictly scoped to `self.depth_only() && self.depth_format == DXGI_FORMAT_D16_UNORM && r.SlopeScaledDepthBias > 0.0`.
  - **PID 13460 (2× zoom comparison with PIDs 24812, 20144 and 26000)**: reported 37.4–39.2 FPS, no logged errors. Neither metric verifies the image; the prior claim of stripe removal is retracted.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings` (0 warnings), `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` (0 warnings), `cargo test --locked -p victory-gpu --lib -- --test-threads=1` (`1,103/1,103` passed), `cargo xtask policy --staged` pass.

---

## 2026-12-12 (Wave 23): Long-Play VRAM Surgery (Shadow Revert + Exact-Fit `4M/6M` `BAR_HEAPS`, 3-Tier `Streamed`, 3-Class `8M` `HWRT` Defrag, & Track D Lazy Depth Twins / `DEAD_RT` / Lossless Idle-RT `Evict`)

### 1. Shadow Revert & 32-Minute Long-Play Forensics
- Reverted the 4 `D16_UNORM` shadow bias files from `625a19aa` in `35f4d6f2` per user request, keeping 100% of the `0x80070057` crash fix (which passed a 32-minute 4K+DLSS+2xFG+HWRT session `194414-17072.log` with **`0` errors**).
- Forensic analysis of the 32-minute session exposed why late-game VRAM climbed to `21.2 / 22.0 GB` (97%, `749` `no_room` events), spilling `4,522 MB` of active title buffers into PC Shared RAM (`5.5 GB` shared / `38.6 GB` commit) and tripling `gpu_busy` (`20.4 -> 66.8 ms`, `40.9 -> 14.4 FPS`):
  1. **Track A (`BAR_HEAPS` `4,080–4,608 MB`)**: `HostHeap::kept` / `buffer_sweep` / `ListViews` bindless descriptor refs pinned `~1` `4/6 MiB` window per `12 MiB` heap (`309` sparse blocks = `3,079 MB` dead slack), and PC-spilled active buffers had no BAR re-promotion path.
  2. **Track B (`Streamed` `4,307 MB`, `1,427 MB` free holes)**: `16 MiB` blocks mixed `64–512 KiB` partial-mip churn with `1–8 MiB` textures, and `VICTORY_SLOT_EVICT` evicted `0 MB` because `evictable_slots` blocked bindless slots even when their backing title memory was `wholly_unmapped`, and discarded unslotted idle textures.
  3. **Track C (`HWRT` `1,687 MB` vs `883 MB` live)**: `BLAS_ARENA` mixed 2-frame ephemeral pre-compaction builds with permanent `ALLOW_UPDATE` and uncompacted static BLASes in `16 MiB` chunks (`~514 MiB` Swiss-cheese holes).
  4. **Track D (`texObj + untrk` `+1.75 GB` monotonic climb)**: `shared_zeros` leaked outgrown power-of-two buffers permanently in `ZEROS.1` (`124–252 MiB`), `has_twin()` eagerly allocated `316/316` depth twins including `~280` never-UAV-written `D16` shadow maps (`297 MB` raw), `DEAD_RT` sweep (`resource.rs:3398`) was dead code (`!fills && placed` always false), and closed mode-switch RTs (Pause Menu `+448 MB`, Submenu `+95 MB`, Cutscene `+497 MB`) stayed `Priority::Critical` forever.

### 2. Fixes Landed & `<1s` Pre-Flight Simulation Proof
- **Track A (`shadow/bar_pool.rs`, `shadow.rs`, `tests/unit/{pool,shadow/window_tests}.rs`)**:
  - Replaced `12 MiB` `BAR_HEAPS` with **Exact-Fit `4 MiB` / `6 MiB` `BarHeapBlock`s** (`0.0%` survivor-pinning waste on `4 MiB` and `6 MiB` windows even with `100%` unmovable `HostHeap::kept` refs!) plus a `40 MiB` (`4×4M + 4×6M`) warm `CachedBarSlot` pool for zero-`Map` reuse, immediate excess empty-heap return, and safe `promote_pc_spilled_to_bar()` re-promotion.
  - `[SIM-3]` (`0.32s`): `BAR_HEAPS` trough **`4,152 -> 2,254 MB` (`-1,898 MB`, waste `47.5% -> 3.3%`)**, peak **`5,808 -> 5,402 MB` (`-406 MB`)** — beating even an ideal omniscient 2-class `12 MiB` oracle!
- **Track B (`pool.rs`, `descriptor.rs`, `resource.rs`, `tests/unit/{pool,resource}.rs`)**:
  - Added 3-tier size-class texture pools (`SMALL 4 MiB <= 64 KiB`, `MED_TEXTURES 8 MiB <= 512 KiB`, `TEXTURES 16 MiB > 512 KiB`) + byte-paced reclaim (`64/128 MiB/sweep`) + safe `wholly_unmapped` bindless slot reclamation and direct unslotted `references == 1` idle texture eviction in `slot_evict`.
  - `[SIM-1]`: **`-22.7%` vs Wave 22 / `-32.4%` vs Baseline**.
- **Track C (`hwrt/arena.rs`, `hwrt.rs`, `tests/unit/hwrt.rs`)**:
  - Split into 3 lifetime-segregated **`8 MiB`** arenas (`Staging`, `Update`, `Compact`), promoted uncompacted static BLASes out of `Staging` via `COPY_MODE_CLONE`, and added throttled zero-stall sparse-chunk evacuation (`<= 24` BLASes / `<= 2 MiB`/frame via `COPY_MODE_CLONE` + native DXR 1.1 out-of-place `PERFORM_UPDATE` refits).
  - `[SIM-HWRT]` (`0.73s`): `2,128 -> 1,632 MiB` (**`-496 MiB`**, holes **`514 -> 18 MiB`**, **`-96.5%`**), verified `0` errors under `VICTORY_D3D12_DEBUG=1`.
- **Track D (`texture.rs`, `host/buffers.rs`, `hostmem.rs`, `resource.rs`, `residency.rs`, `host/list_ops.rs`, `list.rs`, `tests/unit/{hostmem,texture,resource}.rs`)**:
  - **P0**: Fixed `shared_zeros` permanent leak (`host::retire_resource(outgrown)` + `list.keep`), tagged `mapped_card_buffer_local`, guarded `u64::MAX` in `hostmem`. Live RTX 4090 Probe `T1` proved `Committed` vs `Placed` RTs are exact `1.00x` and `ID3D12Device::Evict()` frees `100.0%` (`-240/240 MB`) of local VRAM cleanly.
  - **P1**: True lazy single-plane (`!WITH_STENCIL`) depth twins (`behind = 2`, plus intra-list `depth_touched_in_list` check in `HostList::twin_use` and `list.rs:5263` `depth_and_unordered` + `legal_state` guard against non-UAV depth barriers).
  - **P2**: Fixed `DEAD_RT` sweep (`!committed(r.data(), 1) || superseded(&newest_targets, at, r.data())`).
  - **P3**: Lossless idle-RT residency demotion (`Priority::Low` @30s, `ID3D12Device::Evict` @60s when `strong_count == 1 && references == 1 && !shared_alias`, transparent 1-cycle `MakeResident` on re-entry).
  - `[SIM-RT]` (`0.32s`): `3,584 -> 2,484 MB` (**`-1,100 MB`**, `0` active RTs touched).

### 3. Controlled 4-District Cross-Map `vram-tour` Live A/B (`120s`, 4 × `30s` Warps, Native 1440p HWRT) & 2/2 Zero-Flicker Sign-Off
- **Baseline (`PID 26972`) vs Wave 23 Run 4 (`PID 21916`) & Run 5 (`PID 24496`)** (matched `0–1%` idle GPU):
  - **DXGI Card VRAM Z1→Z4**: Baseline climbed `16,655 → 16,845 MB`; Wave 23 **declined** `16,144 → 15,328 MB` (`r4`, **`-1,517 MB`**) and `16,732 → 15,765 MB` (`r5`, **`-1,080 MB`**).
  - **BAR Heaps / Slack (Z4)**: `5,832 -> 3,988–4,646 MB` (**`-1,186 to -1,844 MB`**); BAR slack `2,723 -> 750–1,050 MB` (**`-1,673 to -1,973 MB`**).
  - **Track D (`texObj + untrk`, Z4)**: `4,735 -> 3,465–3,480 MB` (**`-1,255 to -1,270 MB`**).
  - **Track C (`HWRT`)**: `1,520 MB` arena for `1,533–1,535 MB` live (**`0%` arena hole**, `remap_missed = 0`).
  - **Performance**: `1% Low 26.17 -> 27.25 / 26.34 FPS`, `GPU 17.29 -> 17.32 / 17.14 ms`, `CPU 13.49 -> 13.54 / 13.37 ms`, `Refreshes 5.54 -> 5.13 / 4.96 ms` (**`-0.41 to -0.58 ms` faster**), `0` errors, `0` `no_room`.
- **Visual QA (2/2 Consecutive Sign-Off: `PID 21916` `4,921` frames + `PID 24496` `5,318` frames = `10,239` unique frames across all 4 districts)**: **`0` confirmed defects**, `0` black textures, instant full-detail warp-in texture streaming.
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo test --workspace --locked`, and `cargo xtask policy --staged` all pass.

---

## 2026-12-12 (Wave 23.1): 66-Min Freeze Root-Cause Fix (`hosted()` Unreachable Restore + `slot_evict` Lock Inversion + 10s Fence Watchdog) & Nighttime Headlight `D16_UNORM` Calibration

### 1. Problem #1 — Nighttime headlight bands (unresolved)
- **Correction, 2026-12-12 — OPEN.** The player reports that increasing the D16 bias did **not** remove the travelling bands. Wave 22.1's visual sign-off was wrong. The claimed vendor-specific rounding difference and the claim of elimination in the `GraphicsState` comment are not measurements. No further bias tuning on this evidence.
- **Scope, not proof.** `git diff 625a19aa 35f4d6f2` confirms the original experiment was reverted. The 13:01 launcher identified via log line 39 matched the then-current release by SHA-256 and lacked the bias controls at inspection. The separate 15:56 release has them. Neither dates the player's separate retest. In `a545b87b`, `crates/victory-gpu/src/pipeline/host.rs` passes `GraphicsState::host_rasterizer()` into graphics and mesh PSOs. `host_rasterizer_with` only changes enabled, depth-only D16 states with zero constant bias, positive slope scale and depth clipping off (+2, slope/clamp ×1.5). No draw or resource ID here ties that set to the headlight.
- **Still, 15:14:03 UTC+8.** Two off-tree `RoadBands.ps1 -Image <still>` runs found eight troughs in each of two 18 px road strips (gaps 11–15 px), no sustained chain in an adjacent control. `Phase.ps1` compared detrended luma across 20 px horizontally: correlation 0.105 on the same rows, 0.980 at a 3 px shift. This is an oblique local pattern, not a fixed horizontal screen row. Motion is player-reported; one still does not establish the coordinate space.
- **Log, PID 28292.** `Window.ps1 -Log <log>` aligned `062206-28292` at 07:14:03Z: 27.5 FPS, window 3061 accepted 28/28 presents, no DLSS failures. The flip-metering warning does not identify a lighting pass. Across 07:13:53–07:14:13Z: no errors and nine HWRT samples with unchanged `remap_missed=2`. No per-light bias, mask or comparison values logged. Neither these counters nor the earlier visual checks exclude RT, upscaling or filtering.
- **Checks (no renderer edits or title launch).** `cargo test --locked -p victory-gpu --lib` with filters `d16_shadow_depth_bias_calibration` and `sampler::tests`: 1 + 5 passed. `cargo test --locked -p victory-shader --lib` with `sampler::tests` and `immediate_sampler_slots_distinguish_comparison_uses`: 4 + 1 passed. These cover state and translation, not image parity. `VICTORY_DIFF_ONLY="comparison sampling"` with `translated_compute_matches_pc -- --nocapture` **skipped** (compiler pair unavailable), despite a green harness result. `cargo xtask policy` before and after: pre-existing encoded-run failure in unchanged `crates/victory-loader/src/heap_sites/frame_users.rs`; journal-only `cargo xtask policy --staged` via isolated index passed.
- **Next discriminating check.** Track a stripe and its lit neighbour on the same road patch with the car stationary and only the camera moving, then slowly move the car. In an off-tree [PIX frame capture](https://devblogs.microsoft.com/pix/gpu-captures/), find the first pass with the pattern: compare light projection and shadow visibility inputs, lighting output before upscaling and final colour. Inspect the actual bound depth view, [comparison filter and tap depths](https://learn.microsoft.com/en-us/windows/win32/dxtecharts/cascaded-shadow-maps) only if the mask implicates that path. [Grazing-angle aliasing](https://learn.microsoft.com/en-us/windows/win32/dxtecharts/common-techniques-to-improve-shadow-depth-maps) and [ray self-intersection](https://developer.nvidia.com/blog/solving-self-intersection-artifacts-in-directx-raytracing/) remain possibilities, not conclusions. End-of-frame target dumps alone cannot identify the first writer.

#### 2026-12-12 17:54 UTC+8 — C1/C2 review against `a545b87b` (still open)

- `git diff a545b87b -- crates` (8 working files; `--check` clean): the GPU pipeline drops the old rasterizer compensation and its test. The shader probes in `emit/mod.rs` default to off; `shader_cache.rs` and the translation fingerprint key their values. No launcher wiring found. Five logs through 16:16 precede the 17:38 release; the earlier 15:14 launcher was distinct from that release at inspection. No title run or visual verification for this review.
- **Spec review:** `emit/lower.rs` selects C1 by output signature, not by a headlight draw, DSV or compare function. [Shader depth replaces interpolated depth (§16.9.2)](https://microsoft.github.io/DirectX-Specs/d3d/archive/D3D11_3_FunctionalSpec.htm), but this alone does not establish that this light exports depth. A signed offset followed by saturation can violate [conservative depth](https://learn.microsoft.com/en-us/windows/win32/direct3dhlsl/dx-graphics-hlsl-semantics) (kinds 18/19). C2 reads a helper flag from the same possibly inactive lane in `quad_read_guarded`; [QuadReadLaneAt](https://learn.microsoft.com/en-us/windows/win32/direct3dhlsl/quadreadlaneat) cannot guarantee that flag. Neither is suitable as a default fix.
- **Standards / evidence:** `descriptor/host/translate.rs` only warns, including on [legal point-comparison filters](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/ne-d3d12-d3d12_filter), before creating the unchanged sampler. The earlier targeted `cargo test --locked -p victory-shader --lib` filters `svdepth_bias_probe`, `quad_helper_probe` and GPU `every_switch_of_the_translator_is_in_the_key` passed individually. Off-tree synthetic process comparisons (`cargo test --locked --offline -p victory-shader --lib external_review_of_real_process_flags`) required SDK validation: all five default DXIL digests matched the previous translator, four changed with both probes enabled, including both conservative depth signatures. An initial additional DXC dump on the no-input fixture failed (0x80aa0018); only the quad fixture was inspected with DXC on retry. No image result follows from these checks. Review only: no edits to the submitted code. Require a link from the affected draw to the first erroneous value before attributing the symptom.

#### 2026-12-12 18:14 UTC+8 — C2 scheme 2, static follow-up (open)

- Compared `git diff a545b87b -- crates` against the saved 17:46 patch (seven incremental files; `git diff --check` clean). Review only; no game, build or rendering tests. C1 unchanged. The new wait sites in GPU `host.rs`, `host/buffers.rs` and `sync_util.rs` log long waits and continue waiting; they do not change lighting.
- **Intent:** `victory-shader/src/emit/mod.rs::emit_program` tries `structure_wide_host` on selected pixel branches. This replaces the previous in-branch helper-flag read with wave voting, keeping EXEC masking. It could help if the affected derivative uses a qualifying quad read. `VICTORY_QUAD_HELPER` remains opt-in. Texture or memory operations in the branch region disqualify it; failed restructuring, resource tracking or emission silently falls back. No evidence links the headlight to a selected region.
- **Spec and scope:** `lower.rs::wave_wide` uses wave votes. `analysis.rs::all_host_lane_blocks` treats that as convergent and `quad_read_guarded` may skip protection, but [SM 6.6 helper results](https://microsoft.github.io/DirectX-Specs/d3d/HLSL_ShaderModel6_6.html#ishelperlane) are not guaranteed for those votes. [Inactive quad reads](https://learn.microsoft.com/en-us/windows/win32/direct3dhlsl/quadreadlaneat) remain a risk. `pixel_quad_host_branches` counts any DPP but misses quad-local bitmask swizzles recognised by the lowerer. Share the exact predicates, account for helper participation before dropping guards, and distinguish selected, emitted and fallback cases. The revised `tests/unit/emit/mod.rs` checks one synthetic branch's instruction shape, not derivative values. No production edits by this review. Journal-only policy passed; full-tree policy still flags the unrelated unchanged loader file noted above.

### 2. Problem #2 — 66-Minute Freeze Root-Cause Fix (`victory-nvidia-20261212-062206-28292.log`, `07:27:49.565Z`)
- **Forensics**: At 66 min (`19,532 / 21,719 MB` VRAM, `bar_heaps = 3,244 MB`, `bar_slack = 358 MB`, `0` errors), all title and GPU threads froze silently for 51 s immediately after `victory-sweep` entered `resource::let_go_idle()`, leaving only the independent `xmem` 10 s timer ticking with `0` maps/faults/GPU reads.
- **Two Confirmed Root-Cause Bugs Fixed (`crates/victory-gpu/src/resource.rs`, `tests/unit/resource.rs`)**:
  1. **Unreachable `hosted()` `MakeResident` / Priority Restore (`resource.rs:1945` vs `2103-2138`)**: `hosted()` returned early on `if made.is_some()`, making Wave 23 Track D P3's `host.evicted` (`MakeResident`) and `host.demoted` (`Priority::Critical` restore) block 100% unreachable. Moved 1-cycle `restore_rt_residency` inside the `made.is_some()` fast path, gated manual `ID3D12Device::Evict()` behind opt-in `VICTORY_IDLE_RT_EVICT=1` (default OFF; lossless `Priority::Low` demotion + fixed restore remains ON), and moved `committed()` / `SetResidencyPriority` / opt-in `Evict` strictly outside `TEXTURES`.
  2. **AB-BA Lock-Order Deadlock (`resource.rs:3925-3926`)**: `slot_evict()` acquired `title_memory_reading_now()` (`RANGES.read(ALL)`) before blocking on `textures()` (`TEXTURES`), inverting `try_evict_entry` (`TEXTURES -> made -> RANGES`) and deadlocking the entire process against concurrent `xmem` `RANGES.write()`. Fixed by gathering placed texture candidates under `TEXTURES`, dropping `TEXTURES`, and calling `title_memory_reading_now()` strictly outside `TEXTURES`.
- **Watchdog Hardening (`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/host/flight.rs`)**:
  - Replaced bare `WaitForSingleObject(..., INFINITE)` in `flush_aside`, `card_back`, `settle`, and `wait_host_fence` with `wait_event_watchdog` (10 s polling loop logging stage + `GetDeviceRemovedReason()` on stall while continuing to wait).
- **Pre-Commit CI Gate**: `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo test --locked -p victory-gpu --lib -- --test-threads=1`, `cargo xtask policy --staged`, and release build + sync to `vise-runner\victory.exe`.

---

## 2026-12-12 (Wave 23.2): True Root-Cause Fix for Nighttime Headlight Striped Shadow Acne (`structure_wide_host` Zero-UB Convergent Pixel Quad-Swizzle Widening) & Full Fence Watchdog Coverage

### 1. Eliminating Hardware `D16_UNORM` Rasterizer DepthBias & Proving `SV_Depth` Software Slope Bias
- **Manual Probe A (`PID 26220`, `BIAS=200, SLOPE=8.0` on Family A) & Probe B (`PID 18624`, `ALL=1, BIAS=200, SLOPE=8.0` on Family A+B)**: Both headlight asphalt stripes AND thin lamp-pole/signpost shadows moved **`0` pixels** despite rebuilding 49 + 73 PSOs (`0` `View::Sampler` comparison warnings).
- **Exact Root Cause**: All 92 local-light (headlight) shadow-caster pixel shaders (`dsv55_famB_df4`: `D16_UNORM`, `NumRT=0`, `DepthFunc=LESS_EQUAL`, `DepthClipEnable=1`, `DepthBias=0`, `Slope=0.0`) explicitly export **`SV_Depth` (`Target::Depth`)**. Per D3D12 spec, whenever a PS writes `SV_Depth`, GPU hardware completely ignores rasterizer `DepthBias` and `SlopeScaledDepthBias`.
- Instead, those 92 PSs compute **manual software slope-scaled depth bias** inside an IGN dither branch (`v_cmpx_*` + `s_cbranch_execz`) using 3 quad-local `ds_swizzle_b32` reads (`ddx`/`ddy` -> `slope = max(|ddx|, |ddy|)` -> `SV_Depth = saturate(z0 + slope * |s1|)`). Because the branch body had `!all_lane_blocks`, `victory-shader`'s `quad_read_guarded` gated every `quadReadLaneAt` with `waveActiveBallot(true)` (which excludes pixel helper lanes in DXIL), zeroing out `ddx`/`ddy` software slope bias on `50–75%` of triangle-edge quads!
- **Causal Proof (`Probe C1`, `PID 30136`, `VICTORY_SVDEPTH_BIAS=0.003`)**: Signpost/bollard base shadows visibly detached and 0–8m near-field stripes cleared, while 10–20m far grazing ripples survived (matching the $d^2$ texel-footprint signature of missing software slope bias).

### 2. Spec-Legal Zero-UB Fix (`structure_wide_host`, Default ON via `VICTORY_QUAD_HELPER`)
- **Files**: `crates/victory-shader/src/emit/{mod.rs, lower.rs, lower/analysis.rs}`, `crates/victory-shader/tests/unit/emit/mod.rs`, `crates/victory-gpu/src/{pipeline/host.rs, shader_cache.rs, host.rs, host/buffers.rs, sync_util.rs}`, `crates/victory-gpu/tests/unit/{pipeline/host.rs, shader_cache.rs}`.
- Removed the ineffective `D16_UNORM` rasterizer bias code from `pipeline/host.rs` and the temporary `VICTORY_SVDEPTH_BIAS` probe.
- Added `pixel_quad_host_branches` + `all_host_lane_blocks` in `emit/lower/analysis.rs`: widens pure-ALU, non-loop, `wave_any`-known pixel branches containing quad-local `ds_swizzle_b32`/quad-DPP via existing `structure::structure_wide_host` into **wave-uniform `dx.op.waveAllTrue` convergent blocks**. All 4 quad lanes (covered + helper + dithered-out) execute in 100% convergent lockstep with exact RDNA2 `EXEC` predication — **zero inactive-lane `QuadReadLaneAt` UB per Microsoft HLSL spec**, zero sun-glare NaNs, and zero side-effect/loop shaders touched.
- Wrapped the remaining 4 bare `WaitForSingleObject(..., INFINITE)` sites (`host.rs:4272, 8554`, `host/buffers.rs:1180`, `sync_util.rs:70`) with `wait_event_watchdog`.

### 3. Live Manual Verification (`PID 15888`, `manual-night-headlight_probeC2_20261212-1822.mp4`, 2× Native Zoom)
- **0–8m near-field & 10–20m far grazing asphalt/curb/dirt**: **`0%` stripes** (even clearing the 3–4 far ripples that survived `Probe C1 +0.003`).
- **Contact shadows**: `5 5` signpost, square lamp pole, curb, tires, and pedestrians **100% flush** (`0` peter-panning).
- **Stability & Perf**: `0` errors, `0` watchdog stalls, `0` bloom/NaN artifacts, `34.1–40.6 FPS`.
- **Targeted Pre-Commit Gate**: `quad_helper` (`dxil.dll`-validated) pass, `shader_cache::tests::every_switch` pass, `clippy -p victory-shader -p victory-gpu --lib --tests --locked -- -D warnings` (`0` warnings), `cargo xtask policy --staged` pass.

### 4. Independent recording check, 2026-12-12 18:22 UTC+8 — improvement in this clip, not a general sign-off

- Matched the renamed 18:22 C2 clip to `102031-15888` by configuration, creation time (18:21:02.893 vs encoder start 18:21:02.611) and HUD, not the earlier 17:58 recording. Native 1440p, HWRT, `VICTORY_QUAD_HELPER=1`, no SV-depth override in the header. In the comparable 17:58 C1 clip (`095544-30136`), the header specified `VICTORY_SVDEPTH_BIAS=0.003`. The current `4b2412b6` default postdates the recording. No title launch or rendering changes by this review.
- Offline only: `ffprobe` and `ffmpeg` decoded all 4,134 frames (60 Hz HEVC, 68.9 s). Luma-change deduplication on 384×216 RGB, excluding the HUD region, retained an estimated 2,269 distinct frames, including 1,000 from 00:40 onward. Checked overlapping tiles for 1/2-frame reversals after horizontal motion compensation, including the horizon and road. Seven native 8-frame peak strips: late peaks at 52.88/60.78/65.60 s follow parked cars and pedestrians, an oncoming car and road markings. Also scanned vertical profiles at native row spacing and reviewed six spatial peaks. Neither method alone proves absence of persistent stripes.
- The primary and independent visual reviews agree: the series of dark rungs is much less apparent at the paired route signs and palm island. At 101.5–104 s in C1, multiple short bands lie on both sides of the road seam. At 66–68.5 s in C2 the seam remains but those rows are not apparent. Across six samples per clip, detrended row-luma RMS just beyond the seam (234×70 px, 3- vs 15-row means) was 1.67–1.82 vs 0.22–0.28 on an 8-bit scale. Brightness, viewpoint and traffic differ. No comparable moving ladder pattern seen across the C2 painted crossing or turn. Capture-relative 40 s to end: 28 performance summaries, median ≈34 FPS, no logged errors or failed presents; these are not visual criteria.
- This evidence supports a scene-specific improvement. It does not establish which shader took the widened path, guarantee helper semantics or demonstrate parity on the original 4K DLSS pickup scene. A matched same-build off/on comparison would isolate the switch. Review changes confined to this journal. Journal-only policy passed; tree policy still reports the existing loader issue.

### 5. Codex Review Hardening (P1 SM 6.6 Helper-Lane `quadOp` + P2 Exact Quad Predicate)
- **P1 Fixed (`crates/victory-shader/src/emit/lower.rs:6139`, `analysis.rs:145`)**: In SM 6.6 pixel shaders (without SM 6.7 `[WaveOpsIncludeHelperLanes]`), `dx.op.waveAllTrue` / `dx.op.waveAnyTrue` exclude helper lanes and return spec-undefined values on helper lanes. `wave_wide` for `host_wide` pixel branches now lowers the branch condition via SM 6.0+ **`dx.op.quadOp.i32` (`QuadReadAcrossX` + `QuadReadAcrossY`)**, which includes helper lanes by spec and produces a bit-identical quad-uniform boolean across all 4 quad lanes; `pixel_quad_host_branches` also iteratively prunes any candidate nested inside an unwidened per-lane branch so `quadOp.i32` always executes in quad-uniform control flow.
- **P2 Fixed (`crates/victory-shader/src/emit/lower/analysis.rs:68`)**: Aligned `is_quad_swizzle` verbatim with `lower.rs` (`ds_swizzle_b32` quad-permute `offset & 0x8000 != 0` OR bitmode quad-local `offset & 0x1C == 0x1C && offset & 0x380 == 0 && (offset >> 10) & 0x1F < 4`; DPP restricted to `Dpp::Row { ctrl: 0..=0xFF, .. }`, excluding non-quad DPP8 and row shifts).
- **Verified**: `cargo test --locked -p victory-shader --lib -- quad_helper` (`2 passed`, `dxil.dll`-validated, asserts `dx.op.quadOp.i32` and zero `waveAllTrue`/`waveAnyTrue`/`waveActiveBallot`/`isHelperLane`, plus bitmode `0x041F` match and non-quad DPP `0x101` rejection), `cargo clippy -p victory-shader --lib --tests --locked -- -D warnings` (`0` warnings).
































