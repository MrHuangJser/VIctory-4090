# 释放保留区与复用写合并内存

[English](../../en/journal/memory/2026-12-13-wc-release.md) · [日志目录](../README.md)

## 复现

2026-12-13，在 `722fa827` 上用独立保留区和合成地址复现，并变基整合至 `126c34ee`。相邻的写合并区域可以合并查询，但中间一段单独释放时，以地址命中的合并区间代替实际保留区会同时丢掉左右两段。反过来，仅检查首块又会漏掉位于保留区内部的写入跟踪。即使登记已更新，存活的缓冲副本也会继续使用先前缓存的内存类型。

## 改动与代价

- `watch::title_memory_freed` 在系统释放前用原有 `allocation_end` 解析零长度通知。各追踪表按实际范围清理，保留上游的 GPU 驻留及冷页处理。局部解提交只清除完全覆盖块的差分标记。只遍历涉及的分区，松开分区锁后再进页面保护门。
- `Shadow::write_combined` 缓存登记代数及判断结果。登记覆盖变化后，下一次查询重新检查。连续区间仍合并，间接绘制、着色器及回传策略保持原样。
- **基于 `126c34ee` 的合入加固（1 P0 + 4 P1）**：
  - **[P0] 保护 `VICTORY_WC_BAR`（`mapped && !window`）副本**：在 `shadow.rs` 新增 `Shadow::is_wc_bar` 与 `Shadow::leaves_gpu_writes_on_card`，并在 `Shadow::writing` / `Shadow::copy_back_with` 同步兜底。即使对应 VA 被释放导致 `write_combined()` 翻转为 `false`，BAR 映射副本仍将着色器写入保留在显存侧（每个副本最多告警一次），绝不回落到经 PCIe BAR 的 CPU 回读路径。
  - **[P1] 取消无保护 `MEM_RELEASE` 的全局写锁停顿**：`watch::title_memory_freed` 将 `if must_open || len == 0` 收敛为 `if must_open`，避免未受页保护的整区释放反复阻塞 `GUARD_VP_GATE.write()`；已在 Pass 1 的发布者仍由 `pending_protect` 捕获。
  - **[P1] 补齐解析后字节长度的释放通知**：在 `bytes != 0` 时才调用 `shadow::gpu_readonly_freed(at, bytes)` 与 `hwrt::title_memory_freed(at, bytes)`，修复 `len == 0` 整区释放跳过 `hwrt` 淘汰的问题。
  - **[P1] 整区释放同步失效 `shadow::GPU_RESIDENT_MAP`**：在 `watch::title_memory_freed`（`bytes != 0`）中调用 `shadow::gpu_resident_invalidate_range(at, limit)`（无重叠时无锁 `O(1)` 返回，叶锁无外链），补齐 `b2dac9b8` 后保留副本残留 GPU 驻留转发项的缺口。
  - **[P1] 修正部分解提交用例并补充回归**：将 `decommit_clears_diff_flags_only_for_whole_blocks` 中的偏移步长由 `PAGE`（64 KiB `BLOCK`）修正为 `KERNEL_PAGE`（4 KiB），真正验证跨块边界保留；新增 `wc_bar_shadow_never_enters_cpu_readback_after_write_combined_release` 与 `zero_length_release_invalidates_interior_gpu_resident_map_entries`。
- 每次按基址整体释放要查询保留区边界。全局代数会使无关副本也重新检查一次。长时间流送时的净耗时仍需实测。

## 验证与后续

四个新增回归用例在原版失败，修改后与两个既有释放用例一同通过。另加部分解提交（4 KiB 偏移）、`VICTORY_WC_BAR` 回读免疫以及零长度释放清理 `GPU_RESIDENT_MAP` 回归测试。写入监控并发测试清理时传入字节长度。原版与移植版整组复跑时均出现 D3D12 设备移除。将开启调试层的全局屏障测试移入子进程，避免移除已有共享设备。诊断测试显式导入 `INFINITE`，依据 `compose::view` 检查 sRGB 显示平面按 UNORM 读取，并在设备支持时回读半强度红色。

原 PR #2 在 `722fa827` 上于 Windows 跑通 `cargo test --locked -p victory-gpu -- --test-threads=1`（单元测试 1,137 通过、121 忽略，集成测试 2 通过、5 忽略）及 `--features diagnostics`（单元测试 1,207 通过、123 忽略，集成与回放 3 通过、6 忽略）。在 `126c34ee` 加固分支上完成定向 `cargo clippy -p victory-gpu --all-targets --all-features --locked -- -D warnings`（零告警，默认特性同为零告警）、定向单元测试（`shadow::`、`watch::`、`host::stamps`、`compose::`、`list::`，`--features diagnostics --test-threads=1`，250 通过、0 失败、37 忽略）与 `cargo xtask policy --staged`（零违规）门禁验证。

本次只在合成测试验证移植与加固版。驾驶闪影的历史对照涉及其他改动，不能单独归因于此修复。后续应记录流送中边界查询次数、最长提交和重用后的读回结果。

[VirtualFree](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualfree) · [VirtualQuery](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualquery) · [EnableDebugLayer](https://learn.microsoft.com/en-us/windows/win32/api/d3d12sdklayers/nf-d3d12sdklayers-id3d12debug-enabledebuglayer)
