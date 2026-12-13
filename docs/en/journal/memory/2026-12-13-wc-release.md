# Reservation release and write-combined memory reuse

[简体中文](../../../journal/memory/2026-12-13-wc-release.md) · [Journal](../README.md)

## Reproduction

On 2026-12-13, tests using independent reservations and synthetic addresses reproduced stale state on `722fa827`. Adjacent write-combined regions share one lookup interval. Releasing the middle reservation by removing the entire interval also loses both neighbours. Looking only at the first block can miss interior write-watch state. A retained buffer copy can keep the previous memory type even after the registry changes.

## Changes and costs

- `watch::title_memory_freed` resolves a zero-size notification through the existing `allocation_end` before the OS releases the mapping. Cleanup follows the actual extent, including upstream GPU-resident and cold write-watch tracking. Partial decommits clear diff flags for fully covered blocks only. Visit the intersecting shards and drop their locks before taking the protection gate.
- `Shadow::write_combined` caches a generation and the result. Coverage changes invalidate the next lookup. Coalescing, indirect draws, shaders and readback policy remain unchanged.
- A whole release now queries the reservation boundary. The global generation can cause unrelated shadows to recheck once. The net cost during prolonged streaming remains unmeasured.

## Validation and follow-up

Four new regressions failed before the fix and passed alongside two existing release tests afterwards. A fifth test covers partial decommit. The concurrent write-watch test now passes a byte length at cleanup. Both the untouched base and the port encountered D3D12 device removal in the full suite. Run the global barrier test that enables the debug layer in a child process to protect existing shared devices. Diagnostics tests import `INFINITE` explicitly, check the UNORM view used for encoded sRGB planes by `compose::view` and read back half-red where casting is supported.

On Windows, cargo test --locked -p victory-gpu -- --test-threads=1 passed 1,137 unit tests with 121 ignored, plus two integration tests with five ignored. Adding --features diagnostics passed 1,207 unit tests with 123 ignored, plus three integration and replay tests with six ignored. cargo clippy --locked -p victory-gpu --all-targets -- -D warnings passed with and without --all-features.

The port was tested with synthetic cases. Historical driving results involved other changes and cannot isolate this fix. A streaming follow-up should measure boundary queries, worst submission times and readback after reuse.

[VirtualFree](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualfree) · [VirtualQuery](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualquery) · [EnableDebugLayer](https://learn.microsoft.com/en-us/windows/win32/api/d3d12sdklayers/nf-d3d12sdklayers-id3d12debug-enabledebuglayer)
