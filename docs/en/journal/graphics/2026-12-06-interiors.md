# Indoor flashes, RT state and floor regressions

[简体中文](../../../journal/graphics/2026-12-06-interiors.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: CPU 13, compile caches and test layout](../engineering/2026-12-06-workspace.md) · [Next: Road workloads and dual-CCD scheduling](../performance/2026-12-07-road.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j049"></a>

## J049 · Indoor flashes · Build a reproducer

Use orbits, walking and input replay to isolate short flashes. Run a163a suggested checking effective hardware RT rather than configuration alone.

12-06 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j049)

<a id="source-j049"></a>

<details>
<summary>J049 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j050"></a>

## J050 · Indoor lighting · Propagate actual RT state

Feed hwrt::active() to ambient, sky-miss and mirror paths so a live RT scene does not receive the wrong fallback.

12-06 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j050)

<a id="source-j050"></a>

<details>
<summary>J050 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j051"></a>

## J051 · BLAS · Suballocation arenas

Compare 16 MiB suballocation arenas in a165a and a165b. Track reusable space and holes as well as live structure size.

12-06 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j051)

<a id="source-j051"></a>

<details>
<summary>J051 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j052"></a>

## J052 · F3 performance panel

Add an in-session visibility toggle. Hiding the panel and stopping sampling are different; record visibility for comparisons.

12-06 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j052)

<a id="source-j052"></a>

<details>
<summary>J052 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j053"></a>

## J053 · Initial refresh striping

Split large refresh_front ranges into 4 MiB tasks. Compare tails in a167a and a167b; see J071 for the later size.

12-06 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j053)

<a id="source-j053"></a>

<details>
<summary>J053 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j054"></a>

## J054 · Floor flashes · Bisection

Use b01–b124 to isolate flashes lasting 1–7 frames. Audit CARD_BUFFERS offline to separate data errors from exposure changes.

12-07 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j054)

<a id="source-j054"></a>

<details>
<summary>J054 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j055"></a>

## J055 · Floor flashes · Resource inheritance

Runs b125–b138 narrowed the issue to code_join, carried and synchronisation order. Check which bytes survive reuse and which need refreshing.

12-07 · [中文记录](../../../journal/graphics/2026-12-06-interiors.md#j055)

<a id="source-j055"></a>

<details>
<summary>J055 · Original field notes (historical, not current defaults)</summary>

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

</details>
