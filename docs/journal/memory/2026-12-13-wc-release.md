# 释放保留区与复用写合并内存

[English](../../en/journal/memory/2026-12-13-wc-release.md) · [日志目录](../README.md)

## 复现

2026-12-13，在 `722fa827` 上用独立保留区和合成地址复现。相邻的写合并区域可以合并查询，但中间一段单独释放时，以地址命中的合并区间代替实际保留区会同时丢掉左右两段。反过来，仅检查首块又会漏掉位于保留区内部的写入跟踪。即使登记已更新，存活的缓冲副本也会继续使用先前缓存的内存类型。

## 改动与代价

- `watch::title_memory_freed` 在系统释放前用原有 `allocation_end` 解析零长度通知。各追踪表按实际范围清理，保留上游的 GPU 驻留及冷页处理。局部解提交只清除完全覆盖块的差分标记。只遍历涉及的分区，松开分区锁后再进页面保护门。
- `Shadow::write_combined` 缓存登记代数及判断结果。登记覆盖变化后，下一次查询重新检查。连续区间仍合并，间接绘制、着色器及回传策略保持原样。
- 每次按基址整体释放要查询保留区边界。全局代数会使无关副本也重新检查一次。长时间流送时的净耗时仍需实测。

## 验证与后续

四个新增回归用例在原版失败，修改后与两个既有释放用例一同通过。另加部分解提交测试。写入监控并发测试清理时传入字节长度。原版与移植版整组复跑时均出现 D3D12 设备移除。将开启调试层的全局屏障测试移入子进程，避免移除已有共享设备。诊断测试显式导入 `INFINITE`，依据 `compose::view` 检查 sRGB 显示平面按 UNORM 读取，并在设备支持时回读半强度红色。

Windows 上 cargo test --locked -p victory-gpu -- --test-threads=1 单元测试 1,137 通过、121 忽略，集成测试 2 通过、5 忽略。增加 --features diagnostics 后单元测试 1,207 通过、123 忽略，集成与回放 3 通过、6 忽略。cargo clippy --locked -p victory-gpu --all-targets -- -D warnings 默认和 --all-features 均通过。

本次只在合成测试验证移植版。驾驶闪影的历史对照涉及其他改动，不能单独归因于此修复。后续应记录流送中边界查询次数、最长提交和重用后的读回结果。

[VirtualFree](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualfree) · [VirtualQuery](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualquery) · [EnableDebugLayer](https://learn.microsoft.com/en-us/windows/win32/api/d3d12sdklayers/nf-d3d12sdklayers-id3d12debug-enabledebuglayer)
