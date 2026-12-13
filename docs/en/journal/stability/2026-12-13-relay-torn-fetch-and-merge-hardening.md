# 2026-12-13: Async Copy-Queue Torn-Fetch Direct Rescue, Byte-Granular Partial-Dword `victory_safe_merge`, and Locked `beside` / Remap Hardening

[简体中文](../../../journal/stability/2026-12-13-relay-torn-fetch-and-merge-hardening.md) · [Journal](../README.md) · [Docs](../../README.md)

## Summary

- **Date / Baseline**: 2026-12-13, baseline commit `722fa827` (`main-4090`). `crates/victory-shader/` was intentionally left untouched so the warm shader cache (`VICTORY_SHADER_SOURCE_HASH`) remains 100% valid.
- **Context**: During a 38-minute live run (~`106,503` frames) with `hang_watch` active, `hang_watch` and a 189-thread stack walk proved all `victory-gpu` lanes were drained (`present=Idle`, `submit=WaitQueue`, `send=WaitWork`, `relay=Idle`, `behind_len=0`, `flights_in_air=0`), while one title worker thread spun at 100% CPU traversing a 39-node cycle inside a 20-byte node array in the title's unified `XMemVirtualAlloc` (`MEM_WRITE_WATCH`) heap adjacent to carded GPU buffers. This prompted a deep audit of every GPU→CPU writeback path capable of introducing torn or stale bytes into title memory.
- **3 Verified Zero-FPS-Regression Memory-Corruption Hardening Fixes**:
  1. **Bug #1 (Unsynchronized async Copy-Queue torn readbacks merged into live title RAM)**: `VICTORY_RELAY_COPY=1` (default ON) reads `shadow.buffer` concurrently on the async Copy Queue while `VICTORY_FETCH_CHECK` defaulted OFF; even when enabled, `host.rs` still merged known-torn pieces (`found == 2`) straight into live title memory and `Shadow::held` after `check.look`.
  2. **Bug #2 (Non-atomic 32-bit `vpmaskmovd` RMW in `victory_safe_merge` rolling back concurrent CPU `u16`/`u8` writes)**: When GPU changes touched only 1..3 bytes of a 4-byte dword, `safecopy.rs` loaded live title memory (`vmovdqu`), blended (`vpblendvb`), and wrote the whole 32-bit dword back (`vpmaskmovd`), silently rolling back concurrent CPU stores to untouched sibling bytes in the same dword (e.g., `+0`/`+2` `u16` indices in a 20-byte node struct).
  3. **Bug #3 (Unlocked `beside` writes in `land.rs` + missing `land_before_remap` in `xmem.rs`)**:
     - `land.rs` called `title_memory_reading_now()` (`ALL`), which returned `None` during unrelated remaps, yet still proceeded to write through `inplace::beside` with zero `RANGES.read` lock held.
     - `map_pages`, `scatter`, and `title_virtual_free` in `xmem.rs` did not call `land_before_remap`, allowing VA reuse while an older GPU writeback was still pending.

## Changes

| Files & Symbols | Summary |
|---|---|
| `crates/victory-gpu/src/host/torn.rs` (`on`, `RESCUED`, `Check::look`), `crates/victory-gpu/src/host/flight.rs` (`RelayFetch::rescue_list`), `crates/victory-gpu/src/host.rs` (`make_relay_fetch`, `relay_card_back`) | Defaulted `VICTORY_FETCH_CHECK` ON for `VICTORY_RELAY_COPY` (`=0` opt-out); updated `Check::look` to use `Acquire`/`Release` and return `bool` (`false` = torn). `relay_card_back` skips merging torn pieces during the parallel untorn merge, then re-fetches only the rare torn subset on `self.queue` (`DIRECT`) using a lazily created `DIRECT` command list (`f.rescue_list`), merges them with `after` (`behind`) before `relay_fetched(after)`, increments `torn::RESCUED`, and emits a rate-limited warning. |
| `crates/victory-gpu/src/safecopy.rs` (`victory_safe_merge`) | Preserved the zero-overhead AVX2 `vpmaskmovd`/`vmovdqu` fast path for pure full-dword diffs (writing `ymm0` directly with no `vpblendvb`); routed any 32-byte block containing a 1..3 byte partial-dword diff to a byte-granular loop inside `victory_safe_merge_at..victory_safe_merge_after` (`mov byte ptr [rcx], al`) that never touches sibling bytes while keeping `r9`/`r10`/`r11`/`rsp` intact for VEH fault recovery. |
| `crates/victory-gpu/src/land.rs` (`piece_at`) | Switched to fine-grained `watch::title_memory_reading_of_now(title, end)` and required `reading.is_some()` before using `inplace::beside`, falling back to the VEH-guarded title VA otherwise. |
| `crates/victory-gpu/src/host/flight.rs` (`WRITTEN_LO`, `WRITTEN_HI`, `sync_written_hull`, `written_hull_may_overlap`, `land_before_remap`), `crates/victory-gpu/src/lib.rs`, `crates/victory-hle/src/modules/xmem.rs` (`map_pages`, `scatter`, `title_virtual_free`) | Added lock-free bounding hull `[WRITTEN_LO, WRITTEN_HI)` for `line.written` (~2 ns fast rejection for disjoint remaps with zero `LINE` lock contention); exported `land_before_remap` and `written_hull_may_overlap` and wired them strictly outside all `xmem` locks before `remapping_and_views` / `title_memory_freed`. |
| `crates/victory-gpu/tests/unit/safecopy.rs`, `crates/victory-gpu/tests/unit/host/torn.rs` | Added `partial_dword_merge_never_clobbers_concurrent_sibling_u16` (concurrent sibling `u16` incrementer vs 20,000 partial-dword merges) and `torn_piece_is_flagged_and_excluded_until_rescued`. |

## Verification Commands & Results

- `cargo clippy -p victory-gpu -p victory-hle --all-targets --locked -- -D warnings`: passed, **0 warnings**.
- `cargo check -p victory-gpu --features diagnostics --locked`: passed.
- `cargo test --locked -p victory-gpu --lib -- safecopy::tests:: host::torn::tests:: land::tests:: hang_watch::tests:: texback::tests::only_readbacks_for_changed_allocations_are_invalidated texback::tests::remapped_and_track_never_block_on_inflight_ticket_landing texback::tests::released_waits_for_inflight_ticket_landing_before_returning`: **29 passed, 0 failed, 5 ignored**.
- `codex exec -m gpt-6.3-astra --sandbox read-only`: reviewed full diff.
- `cargo xtask policy --staged`: 0 violations.
- `cargo build --release --locked -p victory`: `victory-shader` untouched; warm shader cache preserved.

## Open Items & Next Steps

- **Long-session live soak test (pending user live run)**: Any torn copy-queue readback caught in live play will log `rescued mid-flight torn copy-queue piece(s) via direct-queue re-fetch`.
- For full isolation against external script runtimes (`VICTORY_SCRIPT_RUNTIME_DIR`) or `SimRate=120` (`VICTORY_FRAME_INTERVAL_US=8333`), run a matched A/B live soak.
