# 2026-12-14：独立审计六项加固（Seqlock 重映射裁剪、`wait_fence_checked`、`mid_cross` 写源特化屏障与 HWRT 精确代际校验）

[English](../../en/journal/stability/2026-12-14-codex-six-fixes-hardening.md) · [工程日志](../README.md) · [文档目录](../../README.md)

## 摘要

- **日期 / 提交**：2026-12-14，实现提交 `1b3525d5`（`main-4090`），针对 `126c34ee` 独立静态审查检出的 6 项并发、围栏与屏障问题（及全仓同类调用点）完成零性能损耗/净提速修复。
- **修复清单**：
  1. **#1（Seqlock 晚置奇、写侧屏障、外层 TOCTOU 与 `XMemFreeDefault` 补漏）**：`Line::joined` 在 `join_ranges` 前用单写者普通存储 + `fence(Release)` 将 `WRITTEN_SEQ` 置奇（省去每次提交 2 次 `lock xadd`）；新增受 `WRITTEN_LO/HI` 保护的 `STALE_REMAP_GEN` / `STALE_REMAPS` 裁剪表，在 `watch.rs` `title_memory_unmapping`/`title_memory_freed` 登记重叠解除映射并在 `relay_card_back` 按 `flight.number <= remap_seq` 裁剪旧写回；在 `xmem.rs` `XMemFreeDefault` 保留区路径补齐 `land_before_remap`。
  2. **#2（全仓 12 处围栏等待状态校验与 `buffers.rs` 句柄泄漏修复）**：新增统一 `wait_fence_checked(...) -> Result<(), FenceWaitError>`（校验 `WAIT_OBJECT_0`、`done != u64::MAX` 与 `fence_reached(done, target)`），迁移 `host.rs`、`host/buffers.rs`、`host/recorder.rs`、`host/upcheck.rs`、`host/wbi.rs`、`hwrt/arena.rs` 与 `sync_util.rs` 全部 12 处调用（`relay_fetch` 仅在 `Ok` 时调用 `note_relay_fetch_done`），并修复 `host/buffers.rs` `defrag_counter_readback` 漏调 `CloseHandle` 的句柄泄漏。
  3. **#3（测试并发 UAF 修复）**：`tests/unit/safecopy.rs` `partial_dword_merge_never_clobbers_concurrent_sibling_u16` 改用 `std::thread::scope`、`Barrier::new(2)`、`StopGuard` 与 `assert!(iters > 0)`。
  4. **#4（`mid_cross` 写方 Enhanced Barrier 按写源特化）**：在 `Shadow` 增加单调 2-bit `write_src`（`WRITE_SRC_UAV = 1`、`WRITE_SRC_COPY = 2`），由 `mid_cross_writer_barrier_params` 对纯 UAV 发 `ALL_SHADING / UNORDERED_ACCESS`、对纯拷贝发 `COPY / COPY_DEST`、仅对混合写源发 `ALL_SHADING | COPY / ACCESS_COMMON`，解除 `SYNC_ALL` 对不相关 ROP/RTV/DSV 的阻塞且 100% 零售合法。
  5. **#5（`victory_safe_merge` 精确字节计数）**：统一 `r11` / `Merged::bytes` 为精确写入字节数（向量路径 `7:` 增 `shl eax, 2`，部分字 `8:` 与标量尾路按字节累加，`land.rs` 去掉 `* 4`）。
  6. **#6b（HWRT 压缩精确 `(seq, sub)` 代际校验）**：`drain_auto_compact` 队列传递 `(req_seq, req_sub)`，在持 `AsLease::try_acquire_exclusive` 后通过 `compact_gen_matches` 精确校验 `compact_seq == req_seq && compact_sub == req_sub`，并在 `hwrt.rs` 显式 `COMPACT` 路径同步补齐 `AsLease` + 精确代际复核。

## 验证命令与结果

- `cargo clippy --workspace --all-targets --locked -- -D warnings` 与 `--all-features`：均通过，0 警告。
- 单元测试（`safecopy`、`host::relay_tests`、`host::cross` 真实宿主 D3D12 `Close()`、`hwrt`、`land`、`hang_watch`）：全部通过，0 失败。
- `cargo xtask policy --staged`：0 违规。

## 未决事项与下一步

- 随集成后的 `main-4090`（含 PR #2 硬化与 `rayquery.rs` 纯整数负 `TMin` 修复）共同进行 `--release` 实机长时验证。
