# Reservation release and write-combined memory reuse

[简体中文](../../../journal/memory/2026-12-13-wc-release.md) · [Journal](../README.md)

## Reproduction

On 2026-12-13, tests using independent reservations and synthetic addresses reproduced stale state on `722fa827`, then rebased and integrated onto `126c34ee`. Adjacent write-combined regions share one lookup interval. Releasing the middle reservation by removing the entire interval also loses both neighbours. Looking only at the first block can miss interior write-watch state. A retained buffer copy can keep the previous memory type even after the registry changes.

## Changes and costs

- `watch::title_memory_freed` resolves a zero-size notification through the existing `allocation_end` before the OS releases the mapping. Cleanup follows the actual extent, including upstream GPU-resident and cold write-watch tracking. Partial decommits clear diff flags for fully covered blocks only. Visit the intersecting shards and drop their locks before taking the protection gate.
- `Shadow::write_combined` caches a generation and the result. Coverage changes invalidate the next lookup. Coalescing, indirect draws, shaders and readback policy remain unchanged.
- **Integration hardening on `126c34ee` (1 P0 + 4 P1)**:
  - **[P0] Protect `VICTORY_WC_BAR` (`mapped && !window`) shadows**: Added `Shadow::is_wc_bar` and `Shadow::leaves_gpu_writes_on_card` in `shadow.rs`, with matching guards in `Shadow::writing` and `Shadow::copy_back_with`. Even if a freed VA flips `write_combined()` to `false`, a BAR-mapped shadow keeps shader writes on the card (logging a warning at most once per shadow) and never falls through to CPU readback over uncached PCIe BAR.
  - **[P1] Drop global write-lock stall on unguarded `MEM_RELEASE`**: Changed `if must_open || len == 0` to `if must_open` in `watch::title_memory_freed` so unguarded whole releases do not stall `GUARD_VP_GATE.write()`; publishers already in Pass 1 are still caught via `pending_protect`.
  - **[P1] Pass resolved `bytes` to release hooks**: Guard `shadow::gpu_readonly_freed(at, bytes)` and `hwrt::title_memory_freed(at, bytes)` with `if bytes != 0`, fixing zero-length `MEM_RELEASE` skipping `hwrt` eviction.
  - **[P1] Invalidate `shadow::GPU_RESIDENT_MAP` on release**: Call `shadow::gpu_resident_invalidate_range(at, limit)` when `bytes != 0` in `watch::title_memory_freed` (lock-free `O(1)` when disjoint, out-degree 0 leaf lock), closing stale GPU-resident forwarding left after `b2dac9b8`.
  - **[P1] Fix partial-decommit test and add regressions**: Changed `decommit_clears_diff_flags_only_for_whole_blocks` from `PAGE` (64 KiB `BLOCK`) to `KERNEL_PAGE` (4 KiB) so partial-block preservation is actually tested; added `wc_bar_shadow_never_enters_cpu_readback_after_write_combined_release` and `zero_length_release_invalidates_interior_gpu_resident_map_entries`.
- A whole release now queries the reservation boundary. The global generation can cause unrelated shadows to recheck once. The net cost during prolonged streaming remains unmeasured.

## Validation and follow-up

Four new regressions failed before the fix and passed alongside two existing release tests afterwards. Additional regressions cover 4 KiB partial decommit, `VICTORY_WC_BAR` CPU-readback immunity and zero-length release invalidation of `GPU_RESIDENT_MAP`. The concurrent write-watch test now passes a byte length at cleanup. Both the untouched base and the port encountered D3D12 device removal in the full suite. Run the global barrier test that enables the debug layer in a child process to protect existing shared devices. Diagnostics tests import `INFINITE` explicitly, check the UNORM view used for encoded sRGB planes by `compose::view` and read back half-red where casting is supported.

Original PR #2 on `722fa827` passed `cargo test --locked -p victory-gpu -- --test-threads=1` on Windows (1,137 unit tests passed, 121 ignored; 2 integration tests passed, 5 ignored) and `--features diagnostics` (1,207 unit tests passed, 123 ignored; 3 integration and replay tests passed, 6 ignored). On the `126c34ee` hardened branch, verified targeted `cargo clippy -p victory-gpu --all-targets --all-features --locked -- -D warnings` (0 warnings; default features also 0 warnings), targeted unit tests (`shadow::`, `watch::`, `host::stamps`, `compose::`, `list::` with `--features diagnostics --test-threads=1`: 250 passed, 0 failed, 37 ignored) and `cargo xtask policy --staged` (0 violations).

The port and hardened integration were tested with synthetic cases. Historical driving results involved other changes and cannot isolate this fix. A streaming follow-up should measure boundary queries, worst submission times and readback after reuse.

[VirtualFree](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualfree) · [VirtualQuery](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtualquery) · [EnableDebugLayer](https://learn.microsoft.com/en-us/windows/win32/api/d3d12sdklayers/nf-d3d12sdklayers-id3d12debug-enabledebuglayer)
