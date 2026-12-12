# High-speed streaming and VRAM churn

[简体中文](../../../journal/memory/2026-12-10-streaming.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: Draw modules and graphics settings integration](../engineering/2026-12-09-launcher.md) · [Next: Frame pacing, foliage and write-watch](../performance/2026-12-11-pacing.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j096"></a>

## J096 · High-speed driving · Round one

Correct non-finite handling for R9G9B9E5. Track fast streaming, reload commit and 1% lows with recording and frame generation recorded.

12-10 · [中文记录](../../../journal/memory/2026-12-10-streaming.md#j096)

<a id="source-j096"></a>

<details>
<summary>J096 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j097"></a>

## J097 · High-speed driving · VRAM pressure

Investigate texture starvation, VRAM churn and the roughly 1 GiB HWRT limit. Protect the active working set when tightening budgets.

12-10 · [中文记录](../../../journal/memory/2026-12-10-streaming.md#j097)

<a id="source-j097"></a>

<details>
<summary>J097 · Original field notes (historical, not current defaults)</summary>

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

</details>

<a id="j098"></a>

## J098 · Bisect from a clean visual baseline

Restore changes one at a time against b5510ecd. A faster build with different rendering cannot replace the clean control.

12-10 · [中文记录](../../../journal/memory/2026-12-10-streaming.md#j098)

<a id="source-j098"></a>

<details>
<summary>J098 · Original field notes (historical, not current defaults)</summary>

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

</details>
