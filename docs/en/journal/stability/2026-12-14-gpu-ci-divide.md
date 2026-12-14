# Integer divide exception in GPU unit tests and WARP comparison

[简体中文](../../../journal/stability/2026-12-14-gpu-ci-divide.md) · [Journal](../README.md) · [PR #2 merge notes](../memory/2026-12-14-pr2-wc-merge.md)

## 2026-12-14: scope

`gh run view <id> --log-failed` identified 10 runs where `victory-gpu --lib` exited with `0xc0000094`, as early as [December 11](https://github.com/MrHuangJser/VIctory-4090/actions/runs/48790849358). Both [pre-merge](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49201759588) `fd8552d1` and [post-merge](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49218585380) `172ac494` show it. Run `49110451499` had an `INFINITE` compilation error and is excluded. PR #2 did not introduce the failure.

Neither of the two latest runs retained a crash stack. Compared with 1,303 cases listed by `cargo test --locked -p victory-gpu --lib -- --list`, they reported 496 and 501 results respectively. Different tests finished last. [Rust runs tests in parallel by default](https://doc.rust-lang.org/book/ch11-02-running-tests.html), so the last success does not identify the crash site. The [Windows exception code](https://learn.microsoft.com/en-us/windows/win32/debug/getexceptioncode) indicates an integer divide exception, not the faulting module. [Ordinary Rust integer division by zero](https://doc.rust-lang.org/reference/expressions/operator-expr.html) normally panics.

## Static leads and local controls

- Prioritise the `manager()` initialisation path in `hwrt::tests::auto_compact_alloc_keeps_existing_in_as_map_until_publish` and concurrent `host::card_steps` and `host::refresh_tests` tests. There is no evidence that the zero instance count in `HwRtManager::build_empty_tlas` is the divisor. The hosted runner adapter remains unknown.
- The first isolated `blas_compaction_copy_shrinks_and_traces_correctly` run could not load `dxcompiler.dll` and reported `0x8007007E`. Adding the Windows SDK DLL directory for the test process only resolved it. With `--exact --nocapture --test-threads=4`, 5 candidate tests reported 5 passes each on the default device and with `--features diagnostics` plus `VICTORY_D3D12_WARP=1`. Device tests can return early; the counts do not prove all device paths ran.
- `cargo test --locked -p victory-gpu --lib -- --test-threads=4` reported 1,181 passed, 1 failed, 121 ignored. A shared counter assertion failed in `hostmem`. The full four-worker WARP diagnostics run and serial `hwrt::` run exposed different failures: `dxr11_blas_refit_and_concurrent_batch` reported 0 instead of 2 and `dxr11_hardware_probe_and_dump` hit `0xc0000005`. Both reproduced in isolation and passed with WARP off. Neither reproduced the CI integer divide exception; do not conflate the failures.

## Disposition and rollback

The initial investigation changed neither code nor CI. The plan was to isolate cases on `windows-2025-vs2026`, capture the `STATUS_INTEGER_DIVIDE_BY_ZERO` stack and rerun `cargo test --workspace --locked` after the fix. The follow-up below distinguishes the initial hypotheses from confirmed findings.

## 2026-12-14: diagnosis and fix

[Diagnostic run 49220953268](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49220953268) ran the unmodified GPU test binary with `--exact --test-threads=1 --nocapture` and in parallel groups. Both the auto-compaction allocation test and `blas_compaction_copy_shrinks_and_traces_correctly` triggered the divide independently; the other 3 candidates passed in isolation. The CDB first-chance stack led from `HwRtManager::new`, `build_empty_tlas` and `InitQueue::init_empty_tlas` through `ExecuteCommandLists` to `d3d10warp!UMContext::BuildAccelerationStructure`. The native exception occurred when WARP executed the zero-instance TLAS build, without requiring parallel tests. The internal divisor remains unknown.

Fix `a0fbcee1`: `Host::adapter_desc` reads the adapter obtained by the D3D12 device's [LUID](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-getadapterluid) at creation. In the one-time initialisation of `manager()`, `hwrt::hardware_rt_host` excludes devices with the [DXGI software flag](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ne-dxgi-dxgi_adapter_flag) or the [Microsoft Basic Render Driver](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/d3d10-graphics-programming-guide-dxgi) identity `0x1414:0x008c`. If no descriptor is available the previous capability check still applies. No CI variable dependency or changes to hardware TLAS construction, shaders, ray tracing algorithms or per-frame code. Hardware-only tests report missing prerequisites. A new regression calls the production entry point and verifies software cannot obtain a manager. Pure logic, buffer pool and unrelated WARP tests remain enabled.

## Local validation and limits

- Used Windows SDK DXC in test processes and ran `cargo test --locked -p victory-gpu --lib --features diagnostics -- --test-threads=1 --nocapture hwrt::`. With `VICTORY_D3D12_WARP=1`, the original code hit the counter assertion and access violation above. The debugger located the access violation in `d3d10warp.dll`. The local build `10.0.26100.10248` differs from the runner's `10.0.26100.33648`; the two exception types are not proven to share a cause.
- The new `software_device_never_initialises_the_hwrt_manager` failed before the fix and passed afterwards. The WARP harness reported 33 passes, including 12 explicit hardware-only skips. The default device control had no hardware-only skips; the software-only assertion did not apply. Restoring the 3 files in an isolated checkout matched their original hashes and reproduced the access violation. Reapplying the patch restored the passing result. Reverse the three source changes to roll back. No title run or visual or frame-rate claims.

## Matched rerun and follow-up

- [Run 49222099073](https://github.com/MrHuangJser/VIctory-4090/actions/runs/49222099073) used the same workflow and WARP version with only the 3 files above changed. All 5 isolated cases, the parallel group, serial ray tracing group and default parallel GPU unit suite exited normally. The last group reported 1,184 passes, 121 ignored and 0 failures. The production entry point rejected the software device; 12 hardware-only tests did not run their device checks on WARP. The diagnostic workflow exists only on the temporary branch and is not part of the fix.
- Locally, `cargo test --locked -p victory-gpu -- --test-threads=1` reported 1,186 passes, 126 ignored. With `--features diagnostics` it reported 1,257 passes, 129 ignored. Neither run had failures. `cargo clippy --locked -p victory-gpu --all-targets -- -D warnings` passed with and without `--all-features`.
- The local `cargo test --workspace --locked` still failed 2 existing parallel `hostmem` counter assertions. Each passed in isolation. Investigate shared pool counters separately. `cargo xtask policy` still reported the existing hex run in `frame_users.rs`; the allowlist is unchanged. The passing GPU checks do not represent a green workspace CI.
