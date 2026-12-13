# 2026-12-13：`GPU_RESIDENT_MAP` 归属隔离与首次刷新保护、`mid_cross` 拷贝屏障补齐及 HWRT 静态压缩抖动消除

[English](../../en/journal/graphics/2026-12-13-resident-map-cross-splice-and-hwrt-churn.md) · [工程日志](../README.md) · [文档目录](../../README.md)

## 摘要

- **日期 / 基线**：2026-12-13，基线提交 `8022d4e6`（`main-4090`），未改动 `crates/victory-shader/`（保持热着色器缓存 `VICTORY_SHADER_SOURCE_HASH` 100% 有效）。
- **调查背景**：在 `8022d4e6` 实机回测中，人物贴图与回写耗时已恢复正常（`36.7–38.7 FPS`，`BK 5.6–7.1 ms`，0 贴图闪烁），但门廊静止场景中盆栽棕榈叶投影出现 1–3 帧二值消失（`25` 次翻转 / `4.32 s`，`87.6%` 显示），同时日志显示静止镜头下存在持续 HWRT 重建↔压缩抖动（`blas_builds +~30/s`、`compacted +~10/s`、`tbl_ups +~12/s`）以及 `tlas_n % 600` 采样混叠盲区。代码审计同时定位出 `VICTORY_WC_NO_BACK` / `GPU_RESIDENT_MAP` / `VICTORY_CROSS_SPLICE` 与 `hwrt.rs` 中的 6 项零性能回归正确性缺陷。
- **修复内容（6 项零 FPS 损失缺陷）**：
  1. **Bug 1B（`Shadow::drop` 跨所有权误删 `GPU_RESIDENT_MAP`）**：新增 `gpu_resident_invalidate_owner(owner_id, lo, hi)`，由 `Shadow::drop` 按 `self.id` 仅清理自身或已释放弱引用的区间，防止后台 `victory-bury` 异步回收旧 shadow 时误删同虚拟地址上新活跃 shadow 的驻留条目。
  2. **Bug 1D（`mid_cross` 缺少 `COPY`/`CLEAR_UAV` 屏障）**：在 `cross::record_into` 的 `op.writer` Enhanced Barrier 中使用合法的 `D3D12_BARRIER_SYNC_ALL` + `D3D12_BARRIER_ACCESS_COMMON`（零售 `D3D12Core.dll` 禁止 `D3D12_BUFFER_BARRIER` 组合双写访问位或将 `SYNC_CLEAR_UNORDERED_ACCESS_VIEW` 与 `ACCESS_COMMON` 搭配），保证同提交内的着色器、`CopyBufferRegion` 与 `ClearUAV` 写入在跨 shadow 拷贝前严格可见。
  3. **Bug 1A（`taken == 0` 首次刷新误删活跃 `WC_NO_BACK` 条目）**：在 `Shadow::copy_stale` 与 `Shadow::copy_stale_lockfree` 中，仅对 `known == true`（确实发生过 CPU 写入的脏页，而非 `taken == 0` 首次建图填充）调用 `gpu_resident_invalidate_runs`，避免新/复用别名视图首次刷新误杀活跃 GPU 驻留输出。
  4. **Bug 1C & 1E（`Step::GpuWriteResident` 可见性与 `settle` 后保留驻留拷贝）**：
     - `host/refresh.rs` 将 `Step::GpuWriteResident` 同步纳入 `pre_front_written` 与 `SPAN_GIVEN`。
     - `host/cross.rs` `collect_noncarded_reads` 纳入非 carded（`WC_BAR`）的 `Step::GpuWriteResident` 范围（继续排除 carded `WC_NO_BACK`，不引入 CPU 回读）。
     - `host.rs` 在 `settle` 后 `behind == false` 且 `has_gpu_resident()` 为真时，保留/重算 `GPU_RESIDENT_MAP` 的 `cross_plan`（仅清 `waits`/`other_waits`），不再用 `cross_plan.clear()` 丢弃驻留转发。
  5. **Bug 2A（HWRT 5-TLAS 采样混叠、`zero_host_va` 与静默 0 三角形回退盲区）**：`hwrt.rs` 将日志步长从 `600`（`600 % 5 == 0`）改为互质 `599` 以覆盖全部 5 个 TLAS（含 4,389 实例世界 TLAS）；在 `harvest` 中统计 `pair[0] != 0 && pair[1] == 0` 计入 `STATS[19]` 并限频告警；为 `inactive_triangle_geom` 增加限频告警 `note_inactive_geom`。
  6. **Bug 2B（静止镜头非更新 BLAS 重建↔自动压缩无限抖动与 `drain_auto_compact` 租约保护）**：新增 `should_auto_compact_new_blas(..., already_live)`，当 `pb.dest_va` 已存在于 `as_map` 时不再附加 `ALLOW_COMPACT`；同时在 `drain_auto_compact` 中获取 `AsLease::try_acquire_exclusive` 并复查 `compact_seq`，防止 `CopyRTAS(COMPACT)` 与原地重建竞态。

## 改动清单

| 文件与符号 | 改动说明 |
|---|---|
| `crates/victory-gpu/src/shadow.rs` (`gpu_resident_invalidate_owner`, `Shadow::drop`, `copy_stale`, `copy_stale_lockfree`) | 按所有权精准失效 `GPU_RESIDENT_MAP`；仅对 `known == true` 脏写区段触发失效。 |
| `crates/victory-gpu/src/host/cross.rs` (`collect_noncarded_reads`, `record_into`) | 纳入非 carded `Step::GpuWriteResident`；为 `mid_cross` 写方屏障补齐 `SYNC_COPY` / `SYNC_CLEAR_UNORDERED_ACCESS_VIEW` / `ACCESS_COPY_DEST`。 |
| `crates/victory-gpu/src/host/refresh.rs` (`Batch::copy_spans` 各路径) | 为 `Step::GpuWriteResident` 同步标记 `pre_front_written` 与 `SPAN_GIVEN`。 |
| `crates/victory-gpu/src/host.rs` (`Host::submit`) | 传入 `runs` 给 `collect_noncarded_reads`；`settle` 后若仍有 `has_gpu_resident()` 则重算驻留转发计划而不清空。 |
| `crates/victory-gpu/src/hwrt.rs` (`should_auto_compact_new_blas`, `harvest`, `record_tlas_build`, `record_blas_build`) | 互质 `599` TLAS 日志步长、`harvest` 零主机 VA 统计告警、`already_live` 动态重建 BLAS 跳过 `ALLOW_COMPACT`。 |
| `crates/victory-gpu/tests/unit/shadow/merge_tests.rs`、`crates/victory-gpu/tests/unit/hwrt.rs` | 新增 `gpu_resident_invalidate_owner_preserves_newer_shadow_at_same_va` 与 `should_auto_compact_new_blas` 回归断言。 |

## 验证命令与结果

- `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`：通过，**0 警告**。
- `cargo check -p victory-gpu --features diagnostics --locked`：通过。
- `cargo test --locked -p victory-gpu --lib -- gpu_resident_ auto_compact_selects_only_immutable_static_blases --test-threads=1`：通过。
- `codex exec -m gpt-6.3-astra --sandbox read-only`：审阅完整 diff。
- `cargo xtask policy --staged`：0 违规。
- `cargo build --release --locked -p victory`：未改动 `victory-shader`，热着色器缓存保持有效。

## 未决事项与下一步

- 需在门廊盆栽场景进行实机复测（并结合 HWRT `RayQuery` 专项排查结论），确认投影闪烁是否消除及 `hwrt` 静止帧 `blas_builds`/`compacted`/`tbl_ups` 抖动归零情况。
