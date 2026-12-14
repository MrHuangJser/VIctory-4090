# GPU 单测进程整数除零与 WARP 对照

[English](../../en/journal/stability/2026-12-14-gpu-ci-divide.md) · [工程日志](../README.md) · [PR #2 合并记录](../memory/2026-12-14-pr2-wc-merge.md)

## 2026-12-14：故障范围

用 `gh run view <id> --log-failed` 查到 10 次 `victory-gpu --lib` 因 `0xc0000094` 退出，最早查到[12 月 11 日](https://github.com/MrHuangJser/VIctory-4090/actions/runs/48790849358)。[合并前](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49201759588)的 `fd8552d1` 和[合并后](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49218585380)的 `172ac494` 都出现该异常。另一次 `49110451499` 是 `INFINITE` 编译错误，不计入。不是 PR #2 新引入的故障。

末两轮未留存崩溃栈。对照 `cargo test --locked -p victory-gpu --lib -- --list` 的 1,303 个用例，分别有 496、501 项已报告结果。两轮最后完成的用例不同。[Rust 默认并行](https://doc.rust-lang.org/book/ch11-02-running-tests.html)，不能把最后的成功记录当成崩溃点。[Windows 异常码](https://learn.microsoft.com/en-us/windows/win32/debug/getexceptioncode)只能确认整数除零异常，不能确定故障模块。[普通 Rust 整数除零](https://doc.rust-lang.org/reference/expressions/operator-expr.html)通常触发 panic。

## 静态线索与本地对照

- 优先排查 `hwrt::tests::auto_compact_alloc_keeps_existing_in_as_map_until_publish` 进入 `manager()` 的初始化路径，以及同时运行的 `host::card_steps` 和 `host::refresh_tests`。没有证据说明 `HwRtManager::build_empty_tlas` 的零实例数就是除数，也未确认托管运行器使用的适配器。
- 初次独立运行 `blas_compaction_copy_shrinks_and_traces_correctly` 因找不到 `dxcompiler.dll` 报 `0x8007007E`。仅在测试进程中加入 Windows SDK 的 DLL 搜索路径后通过。用 `--exact --nocapture --test-threads=4` 对照 5 项候选测试，默认设备及 `--features diagnostics` 配合 `VICTORY_D3D12_WARP=1` 各报告 5 项通过。设备测试可提前返回，不能据此认定覆盖了全部设备分支。
- `cargo test --locked -p victory-gpu --lib -- --test-threads=4` 报 1,181 通过、1 失败、121 忽略；失败是 `hostmem` 的共享计数断言。WARP 诊断版四线程全组和单线程 `hwrt::` 均出现不同的错误：`dxr11_blas_refit_and_concurrent_batch` 计数为 0 而非 2，`dxr11_hardware_probe_and_dump` 出现 `0xc0000005`。独立测试复现了这两项，关闭 WARP 后各自通过。未复现 CI 的整数除零，不把不同异常合并归因。

## 处置与撤回

初查时未改代码或 CI。计划在 `windows-2025-vs2026` 隔离用例，获取 `STATUS_INTEGER_DIVIDE_BY_ZERO` 的调用栈，并在修复后复跑 `cargo test --workspace --locked`。下文接续这次调查，不把早期推测当成结论。

## 2026-12-14：定位与修复

[诊断运行 49220953268](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49220953268) 用未修改的 GPU 测试二进制，分别运行 `--exact --test-threads=1 --nocapture` 和并发组。自动压缩分配与 `blas_compaction_copy_shrinks_and_traces_correctly` 两个测试各自独立触发除零；其余 3 项单跑正常。CDB 首次异常栈从 `HwRtManager::new`、`build_empty_tlas`、`InitQueue::init_empty_tlas` 经 `ExecuteCommandLists` 进入 `d3d10warp!UMContext::BuildAccelerationStructure`。这是 WARP 执行零实例 TLAS 时的原生异常，不依赖测试并发。未确定驱动内部具体除数。

修复 `a0fbcee1`：`Host::adapter_desc` 读取创建 D3D12 设备时按 [LUID](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-getadapterluid) 取得的适配器。`hwrt::hardware_rt_host` 在 `manager()` 的一次性初始化中排除 [DXGI 软件标志](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ne-dxgi-dxgi_adapter_flag) 或 [Microsoft Basic Render Driver](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/d3d10-graphics-programming-guide-dxgi) 的 `0x1414:0x008c`。未取得描述时沿用原有能力检查。未改实体 GPU 的 TLAS、着色器、光追算法或逐帧路径，也不依赖 CI 环境变量。硬件专用测试显式报告缺少合适设备；新回归直接调用生产入口，断言软件设备拿不到管理器。保留纯算法、缓冲池和其他 WARP 测试。

## 本机验证与限制

- 测试进程使用 Windows SDK 的 DXC。运行 `cargo test --locked -p victory-gpu --lib --features diagnostics -- --test-threads=1 --nocapture hwrt::`。在 `VICTORY_D3D12_WARP=1` 下，旧版出现上述计数断言和访问冲突；调试器将访问冲突定位至 `d3d10warp.dll`。本机版本 `10.0.26100.10248` 与运行器 `10.0.26100.33648` 不同，不能认定两类异常同源。
- 新的 `software_device_never_initialises_the_hwrt_manager` 在修复前失败，修复后通过。WARP 下框架报告 33 项通过，其中 12 项明确跳过硬件专用部分。默认设备对照无硬件专用跳过，软件专用断言不适用。隔离工作树回滚 3 个文件后原哈希一致并复现访问冲突，重打补丁恢复正常。如需撤回，反向应用该提交的三个源码差异。未跑游戏，不作画质或帧率结论。

## 同环境复测与后续

- [运行 49222099073](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49222099073) 与初次诊断使用相同工作流和相同 WARP 版本，仅变更上述 3 个文件。5 项独立用例、并发组、串行光追组及默认并发 GPU 单测均正常退出，最后一组报告 1,184 通过、121 忽略、0 失败。确认生产入口拒绝了软件设备；12 项硬件专用测试未在 WARP 上执行设备部分。诊断工作流只在临时分支上，不随修复合入。
- 本机 `cargo test --locked -p victory-gpu -- --test-threads=1` 报 1,186 通过、126 忽略，加 `--features diagnostics` 报 1,257 通过、129 忽略，均无失败。`cargo clippy --locked -p victory-gpu --all-targets -- -D warnings` 及加 `--all-features` 均通过。
- 本机 `cargo test --workspace --locked` 仍有 2 项既有 `hostmem` 并发计数断言失败，单独复跑均通过。下一步单独隔离共享池计数。`cargo xtask policy` 仍报告 `frame_users.rs` 原有连续十六进制串，未扩大白名单。此次通过的是针对 GPU 的验证，不代表全仓 CI 已通过。
