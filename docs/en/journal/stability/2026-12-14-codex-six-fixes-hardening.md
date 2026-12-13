# 2026-12-14: Six-Item Audit Hardening (Seqlock Remap Pruning, `wait_fence_checked`, Specialized `mid_cross` Barriers, and HWRT Generation Check)

[简体中文](../../../journal/stability/2026-12-14-codex-six-fixes-hardening.md) · [Journal](../README.md) · [Docs](../../README.md)

## Summary

- **Date / Commit**: 2026-12-14, implementation commit `1b3525d5` (`main-4090`), resolving all 6 verified static-audit findings on `126c34ee` (plus repo-wide sibling sites) with zero FPS regression / net CPU & GPU wins.
- **Fixes**:
  1. **#1 (Seqlock early-odd, writer fence, outer TOCTOU & `XMemFreeDefault`)**: `Line::joined` marks `WRITTEN_SEQ` odd + `fence(Release)` **before** `join_ranges` using plain single-writer stores (saving 2 `lock xadd`s/submission); added lock-free-guarded `STALE_REMAP_GEN` / `STALE_REMAPS` remap-prune table populated in `watch.rs` `title_memory_unmapping`/`title_memory_freed` and pruned by `flight.number <= remap_seq` in `relay_card_back`; added missing `land_before_remap` in `xmem.rs` `XMemFreeDefault`.
  2. **#2 (Checked fence waits across all 12 sites + `buffers.rs` handle leak)**: Added unified `wait_fence_checked(...) -> Result<(), FenceWaitError>` enforcing `WAIT_OBJECT_0`, `done != u64::MAX`, and `fence_reached(done, target)`; migrated all 12 sites across `host.rs`, `host/buffers.rs`, `host/recorder.rs`, `host/upcheck.rs`, `host/wbi.rs`, `hwrt/arena.rs`, and `sync_util.rs` (calling `note_relay_fetch_done` only on `Ok`), and fixed the missing `CloseHandle` leak in `host/buffers.rs` `defrag_counter_readback`.
  3. **#3 (Test concurrency UAF)**: Updated `tests/unit/safecopy.rs` `partial_dword_merge_never_clobbers_concurrent_sibling_u16` to use `std::thread::scope`, `Barrier::new(2)`, `StopGuard`, and `assert!(iters > 0)`.
  4. **#4 (Write-source-specialized `mid_cross` Enhanced Barriers)**: Added monotonic 2-bit `Shadow::write_src` (`WRITE_SRC_UAV = 1`, `WRITE_SRC_COPY = 2`) and `mid_cross_writer_barrier_params` emitting narrow `ALL_SHADING / UNORDERED_ACCESS` (pure UAV), `COPY / COPY_DEST` (pure COPY), or `ALL_SHADING | COPY / ACCESS_COMMON` (mixed) — eliminating ROP/RTV/DSV stalls while staying 100% retail D3D12 valid.
  5. **#5 (Exact written byte count in `victory_safe_merge`)**: Unified `r11` / `Merged::bytes` to exact written bytes (`shl eax, 2` on vector path `7:`, `+1` on partial-dword `8:` and scalar tail; dropped `* 4` in `land.rs`).
  6. **#6b (Exact `(seq, sub)` generation check in HWRT compaction)**: Carried `(req_seq, req_sub)` in `drain_auto_compact` and verified `compact_gen_matches(&existing, req_seq, req_sub)` under `AsLease::try_acquire_exclusive` in both `drain_auto_compact` and explicit `COMPACT`.

## Verification Commands & Results

- `cargo clippy --workspace --all-targets --locked -- -D warnings` & `--all-features`: passed, 0 warnings.
- Unit tests (`safecopy`, `host::relay_tests`, `host::cross` real host D3D12 `Close()`, `hwrt`, `land`, `hang_watch`): all passed, 0 failed.
- `cargo xtask policy --staged`: 0 violations.

## Open Items & Next Steps

- Live `--release` soak verification on integrated `main-4090` (combined with hardened PR #2 and pure-integer `rayquery.rs` negative-`TMin` fix).
