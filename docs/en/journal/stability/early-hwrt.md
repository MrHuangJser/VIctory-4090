# Milestones 1–5: reuse, views and submission

[简体中文](../../../journal/stability/early-hwrt.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Next: Streaming crashes: acceleration structures and descriptors](device-removed.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

Initial measurements used an RTX 4090 D, 4K output, DLSS Performance at 1080p, hardware DXR and file-backed pages. The initial `scripts/compare-perf.ps1` convention skipped 60 seconds of cold start. Prefer each entry’s actual conditions.

<a id="j001"></a>

## J001 · M1 · Fence acceleration structure reuse

Overwriting a BLAS still referenced by a TLAS caused faults. Publish mappings in submission order and lease before reuse. This run held 461–513 MiB live and 3–29 MiB pending release.

M1 · [中文记录](../../../journal/stability/early-hwrt.md#j001)

<a id="source-j001"></a>

<details>
<summary>J001 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j002"></a>

## J002 · M2 · Shard the view caches

Separate submission, readback and GPU time before sharding the view caches. Median frame time fell from 97.4 to 47.6 ms across the two windows, not an isolated lock measurement.

M2 · [中文记录](../../../journal/stability/early-hwrt.md#j002)

<a id="source-j002"></a>

<details>
<summary>J002 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j003"></a>

## J003 · M3 · P1 averages versus tails

Submission improved slightly but P95 rose from 68.9 to 99.9 ms. Back out excessive landing threads and the split-submit default at that point. Investigate cloth shadows separately.

M3 · [中文记录](../../../journal/stability/early-hwrt.md#j003)

<a id="source-j003"></a>

<details>
<summary>J003 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j004"></a>

## J004 · M4 · Constant port trial

GPU and translator defaults disagreed, and sparse backing affected scattered writes. Correcting the setup did not justify enabling VICTORY_PORT_CONSTANTS by default.

M4 · [中文记录](../../../journal/stability/early-hwrt.md#j004)

<a id="source-j004"></a>

<details>
<summary>J004 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j005"></a>

## J005 · M5 · Submission in the VRAM profile

Coalesce GPU work, enlarge the view cache and read 1 MiB chunks in Shadow::take. Steady play reached about 19.8 FPS; area transitions still fell to 2.6–3.5 FPS.

M5 · [中文记录](../../../journal/stability/early-hwrt.md#j005)

<a id="source-j005"></a>

<details>
<summary>J005 · Original field notes (historical, not current defaults)</summary>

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

</details>
