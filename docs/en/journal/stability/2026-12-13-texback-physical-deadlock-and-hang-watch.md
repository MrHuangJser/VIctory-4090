# 2026-12-13: `texback::TICKETS` ↔ `xmem::PHYSICAL` Silent Deadlock Fix, `victory-send` Pre-Prep Self-Deadlock Guard, and Zero-Overhead `hang_watch`

[简体中文](../../../journal/stability/2026-12-13-texback-physical-deadlock-and-hang-watch.md) · [Journal](../README.md) · [Docs](../../README.md)

## Summary

- **Date / Baseline**: 2026-12-13, baseline commit `1a6df5f4` (`main-4090`). `crates/victory-shader/` was intentionally left untouched so the warm shader cache (`VICTORY_SHADER_SOURCE_HASH`) remains 100% valid.
- **Symptom & Conditions**: During a 53-minute live run (`VICTORY_DLSS=1`, `VICTORY_FRAMEGEN=1`, `VICTORY_HW_RT=1`, `VICTORY_SUBMIT_SPLIT=1`, `VICTORY_RELAY=1`, `VICTORY_LATE_WAIT=2`, `VICTORY_SOFT_VIEWS=1`, `VICTORY_FILE_BACKED_PAGES=1`, `VICTORY_RANGE_LOCK=1`, `VICTORY_THIN=1`) under host memory pressure (`physical_free_mib=2570`, `VRAM 19.4/21.4G`), the process froze silently for `32.3 s` right after `slDLSSGGetState after the present`: 3 consecutive 10 s windows showed `VICTORY_SOFT_VIEWS` frozen at `0 noted / 0 made views / 0 reads`, `0` 10 s GPU fence warnings, and `0` TDR, while OS DXGI budget callbacks remained alive.
- **Root Causes (Static Lock-Order Audit + Concurrency Unit Tests)**:
  1. **Rank #1 (Confirmed primary bug): `xmem::PHYSICAL` ↔ `texback::TICKETS` 2-thread AB-BA and 3-thread `RwLock` writer-waiting deadlock**.
     - Lock order A (`xmem` streaming remap): `remapping_and_views` (`crates/victory-hle/src/modules/xmem.rs`) acquires `MAPPING.write()` → `RANGES.write(X)` → `PHYSICAL.lock()`, then calls `title_memory_unmapping` / `title_memory_remapped` → `watch.rs` → `texback::remapped(X)` → `texback::invalidate` (previously taking `TICKETS.read()` and upgrading to `TICKETS.write()`).
     - Lock order B (`victory-relay` / `victory-land-*` in `texback::land`): Phase 1/3 acquired `RANGES.read(Y)` → **`TICKETS.read()`** across `read_via_beside_or_mapped` / `write_via_beside_or_mapped`, which on non-`beside` chunks or `section.window() == None` file-backed paths re-entered **`xmem::PHYSICAL.lock()`** via `watch::materialize` / `soft_read_inner`.
     - Even for completely disjoint addresses `X` and `Y`: if Thread B holds `TICKETS.read()` waiting on `PHYSICAL`, Thread C (`Target::new -> track()` or `released()`) queues on `TICKETS.write()`, and Thread A holding `PHYSICAL` calls `TICKETS.read()`, Rust's `WRITER_WAITING` futex `RwLock` blocks Thread A behind C — instantaneously freezing `xmem::PHYSICAL`, `MAPPING.write()`, and `victory-relay` with 0 GPU fence warnings and 0 TDR.
  2. **Rank #2 (Native / non-FG async-present self-deadlock): `victory-send` under `VICTORY_SEND_PRESENT_PACE_PREPREP=1`**.
     - `publish_present` pushes `Late::Run(F_p)` into `line.line` before pushing `SendItem::Present` onto `SENDS`. While `victory-send` paces `SendItem::Present` (before signaling `F_p`), pre-recording Frame N+1 `Handoff` could observe `card_results_low()` flip `true` and enter `prepare_published -> sender_wait` waiting for `F_p` to land — which can never happen because `victory-send` itself is the sole thread that signals `F_p` and executes `prepared_q`.
  3. **Rank #3 (Unprotected worker thread panics)**: `victory-check`, `victory-relay`, and `victory-aside` lacked `catch_unwind` + `host::fail`, allowing a panic to hang waiters silently forever.
  4. **Rank #4 (Missing empty-line escape in `sender_wait`)**: `sender_wait` lacked `relay_wait`'s `line.line.is_empty() && !line.settling` escape guard.
  5. **Observability**: Upgraded all 6 residual runtime `WaitForSingleObject(..., INFINITE)` waits to 10 s polled `wait_fence_watchdog` and added the zero-overhead `hang_watch` runtime watchdog.

## Changes

| Files & Symbols | Summary |
|---|---|
| `crates/victory-gpu/src/texback.rs` (`Ticket`, `track`, `invalidate`, `released`, `replaced`, `remapped`, `land`) | Turned global `TICKETS` into a strict **out-degree 0 pure leaf lock** (`track` writes only; `invalidate` reads only to set `valid = false`, never upgrades to write, never held across I/O or `xmem`). Added per-`Ticket` `landing: Mutex<()>` acquired by `land` under `RANGES.read`; only `released`/`replaced` (which hold neither `PHYSICAL` nor `RANGES`) wait on matched `ticket.landing` AFTER dropping `TICKETS.read()`, while `remapped` (already serialized by `RANGES.write`) returns immediately. Strict acyclic DAG: `RANGES -> ticket.landing -> xmem::PHYSICAL -> TICKETS`. |
| `crates/victory-gpu/src/host.rs` (`wait_fence_watchdog`, `hang_watch_gpu_snapshot`, `prepare_published`, `send_published`, `card_clock_watch`, `relay_card_back`, `relay_land`, `send_late`, `execute_prepared`, `submit`) | Added 10 s polled `wait_fence_watchdog` logging `stage`, `waited_s`, `completed`, `target`, and `device_removed` (hex); upgraded `card_clock_watch` and `relay_card_back` `INFINITE` waits; updated `prepare_published(..., allow_wait)` to return `Err(Box<Handoff>)` when `!allow_wait && h.flown && card_results_low()` instead of entering `sender_wait`; wired `hang_watch` stage updates and lock-free GPU fence snapshots. |
| `crates/victory-gpu/src/host/flight.rs` (`sender`, `sender_wait`, `relay_worker`, `publish_present`) | `preprep_on` calls `prepare_published(*h, false)`, pushing `Err(h)` back to the front of `SENDS` and setting `preprep_blocked` to prevent self-deadlock; added empty-line escape to `sender_wait`; wrapped `relay_worker` in `catch_unwind` + `fail()`; wired `send`/`relay` stage updates. |
| `crates/victory-gpu/src/host/check.rs` (`begin_record_check`), `crates/victory-gpu/src/host/aside.rs` (`aside`) | Wrapped `victory-check` and `victory-aside` worker loops in `catch_unwind` + `fail()`. |
| `crates/victory-gpu/src/host/upcheck.rs`, `crates/victory-gpu/src/host/wbi.rs`, `crates/victory-gpu/src/host/recorder.rs`, `crates/victory-gpu/src/hwrt/arena.rs`, `crates/victory-gpu/src/hwrt.rs` | Upgraded the remaining 4 runtime `WaitForSingleObject(..., INFINITE)` waits to `wait_fence_watchdog` and cleaned up unused `INFINITE` imports. |
| `crates/victory-gpu/src/hang_watch.rs`, `crates/victory-gpu/src/lib.rs`, `crates/victory-gpu/src/host/present.rs`, `crates/victory-gpu/src/streamline.rs`, `crates/victory-gpu/src/queue/behind.rs` | Added zero-overhead atomic hang watchdog (`Relaxed` atomic stage, monotonic ms, and cached OS TID trackers for `present`/`submit`/`send`/`relay`; background `victory-hang-watch` thread wakes every 5 s, skips when `PRESENT_COUNT == 0` or `VICTORY_RECORD` is active, and emits `victory_gpu::hang_watch` warnings every 15 s while stalled `>= 15 s`). |
| `crates/victory-gpu/tests/unit/hang_watch.rs`, `crates/victory-gpu/tests/unit/texback.rs` | Added 3 watchdog/lane-tracker unit tests and 2 concurrency regression tests (`remapped_and_track_never_block_on_inflight_ticket_landing` and `released_waits_for_inflight_ticket_landing_before_returning`). |

## Verification Commands & Results

- **Static checks & feature build**:
  - `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`: passed, **0 warnings**.
  - `cargo check -p victory-gpu --features diagnostics --locked`: passed (covers `host/wbi.rs`).
- **Unit tests (synthetic / concurrency tests, no game data)**:
  - `cargo test --locked -p victory-gpu --lib -- hang_watch`: **3 passed, 0 failed**.
  - `cargo test --locked -p victory-gpu --lib -- texback::tests::only_readbacks_for_changed_allocations_are_invalidated texback::tests::remapped_and_track_never_block_on_inflight_ticket_landing texback::tests::released_waits_for_inflight_ticket_landing_before_returning`: **3 passed, 0 failed**.
- **Independent read-only review**: `codex exec -m gpt-6.3-astra --sandbox read-only` over the full diff.
- **Release build**: `cargo build --release --locked -p victory` (`victory-shader` untouched; warm shader cache preserved).
- **Policy & test-layout gate**: `cargo xtask policy --staged` (0 violations; pre-existing untouched `crates/victory-loader/src/heap_sites/frame_users.rs` finding in full-tree scan is unrelated).

## Open Items & Next Steps

- **Long-session live soak test (pending user live run)**: Static deadlock root causes, concurrency regression tests, and the zero-overhead watchdog are complete; a fresh 1h+ live soak test has not yet been run.
- If any silent freeze recurs on hardware, `victory_gpu::hang_watch` and 10 s `wait_fence_watchdog` will pinpoint the stalled lane, stage, OS TID, and GPU fence progress within `15 s` (including Streamline `SwapchainPresent` / `StreamlineGetState`).
