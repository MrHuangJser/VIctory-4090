# `Close()` `0x80070057`: Cross-Family `CopyTextureRegion` and `placed_twins` Hardening (2026-12-13)

[简体中文](../../../journal/stability/2026-12-13-close-copy-invalidarg.md) · [Journal index](../README.md) · [Previous stability entry](2026-12-12-freeze.md)

## 2026-12-13-copy-close-invalidarg · `E_INVALIDARG` on `Close()` after 2h 51m long-play session

- **Build & run**: `e8bd57f5` build (4K + DLSS Balanced + 2x FG + HWRT, RTX 4090 D), off-repo long-play log `victory-nvidia-20261212-134226-31952.log` (`13:42:26Z` to `16:33:51Z`, **2h 51m** continuous runtime).
- **Symptoms & long-play memory health**:
  - Prior to the crash, VRAM and frame pacing stayed healthy: `DXGI card = 19,778 / 21,700 MB`, `hwrt live_mb = 898` (`blas_arenas = 112 (28/34/50)`, `arena_free_mb = 164`, cumulative `evicted_mb = 34,585`), `30–34 FPS` base (`60+ FPS` with DLSS FG), `0` freezes, `0` watchdog stalls.
  - At `16:33:51.218Z`, a graphics command list (`is_compute=false, title_calls=5323, states=14, copies=78, texture_backs=0, has_twins=false`) failed `ID3D12GraphicsCommandList::Close()` with `0x80070057 (E_INVALIDARG)`.
  - `OpRing` captured the last 16 recorded commands immediately prior to `Close()` as two sequential mip-shift `CopyTexReg` chains: `0x1db010746e0` (`dst_sub=2..8 <- src_sub=3..9`) and `0x1db01073600` (`dst_sub=0..8 <- src_sub=1..9`).
  - Earlier in the same log (`13:43:05Z`, line 23365), `CopyTextureRegion skipped` had fired once on a `5808x5808` `BC1_UNORM` atlas with `D3D12_BOX { left: 66, top: 0, right: 132, bottom: 66 }`, and `ONCE.call_once` suppressed any subsequent skip logs.
- **Root cause (code review + D3D12 spec verification)**:
  1. **Direct cross-family `CopyTextureRegion` in `placed_twins` (primary culprit)**: `crates/victory-gpu/src/resource.rs::placed_twins()` matches co-located texture views by equal block byte size (explicitly including e.g. an 11-mip `BC3` texture and a 9-mip `BC7` view over the same memory). `copy_resource` checked `family(a) == family(b)` and assumed cross-family copies belonged to region copies, but PC D3D12 forbids direct `CopyTextureRegion` across different typeless format families (e.g. `BC3_UNORM -> BC7_UNORM` latches `E_INVALIDARG` on the command list). The `placed_twins` loop in `list.rs` did not check format family, did not validate source extents when `host_box` was `None`, and did not record into `OpRing`, leaving `OpRing` stopping right on `CopyTexReg(0x1db01073600, 0x800000009)`.
  2. **Validation gaps in `copy_texture_region_valid` and `copy_resource_compatible`**:
     - Missing format-family compatibility and MSAA (`SampleDesc.Count > 1`) checks;
     - BC `D3D12_BOX` checked `left`/`top` 4-texel alignment only, missing `right`/`bottom` (e.g. `left=0, right=66` slipped past); `is_bc_format` omitted `79 (BC4_TYPELESS)`;
     - `src.kind == FOOTPRINT` skipped `pc_format` normalization, 512 B offset / 256 B `RowPitch` / BC 4-texel extent checks, and format compatibility;
     - `read_back` lacked source subresource, MSAA, box alignment, and footprint format checks;
     - `texture::card_writes` did not guard against `GetCopyableFootprints` returning `0` or `u64::MAX`;
     - Same-resource cross-subresource copies overwrote `COPY_SOURCE` with `COPY_DEST` under whole-resource state tracking.
- **Fix & touched symbols**:
  - `crates/victory-gpu/src/list.rs`: added `plan_copy_texture_region`, `CopyTexPlan::{Direct, BridgeThroughBuffer, Invalid}`, `concrete_copy_format`, `copy_formats_same_family`, `copy_formats_bridgeable`, and `copy_texture_region_via_between`; tightened `copy_resource_compatible` (format family) and `is_bc_format` (`BC4_TYPELESS`); routed both main and `placed_twins` paths through `plan_copy_texture_region`, bridging same-block-size cross-family (e.g. `BC3 <-> BC7`) and same-resource cross-subresource copies losslessly via `HostList::between` (pooled `uav_pool` `DEFAULT`-heap scratch buffer); hardened `read_back`; replaced `ONCE` skip warning with rate-limited logging (first 16 + every 1024th).
  - `crates/victory-gpu/src/host/list_ops.rs`: added `OP_COPY_TWIN_TEX` (`CopyTwinTex`) `OpRing` tag.
  - `crates/victory-gpu/src/resource.rs`: made `PlacedFootprint` fields `pub(crate)` for validation and format normalization.
  - `crates/victory-gpu/src/texture.rs`: guarded `card_writes` against `bytes == 0 || bytes == u64::MAX`.
  - `crates/victory-gpu/tests/unit/list.rs`: added `plan_copy_texture_region_*` unit tests and live host D3D12 `d3d12_cross_family_bc3_to_bc7_mip_chain_bridges_cleanly_on_host_device` (covering all 9 mips including `2x2`/`1x1` tails for both `BC3_UNORM -> BC7_UNORM` and `BC3_TYPELESS -> BC7_TYPELESS`).
- **Verification & measured results**:
  - Targeted unit tests: `cargo test --locked -p victory-gpu --lib -- list::tests::copy_texture_region list::tests::plan_copy_texture_region list::tests::d3d12_cross_family` — **3 passed, 0 failed** (including live RTX 4090 D3D12 9-mip chain bridging for `BC3_UNORM -> BC7_UNORM` and `BC3_TYPELESS -> BC7_TYPELESS`).
  - Performance micro-benchmark (`--release`): `cargo test --release --locked -p victory-gpu --lib -- list::tests::bench_copy_texture_region_plan_and_bridge --ignored --nocapture`:
    - Hot-path CPU validation (`1,000,000` iters): `tex2tex = 13.35 ns/call` (`500` copies/frame = `6.677 µs`), `footprint = 15.58 ns/call` (`500` copies/frame = `7.789 µs`), `cross_family = 19.53 ns/call`, zero extra GPU commands or allocations.
    - Live D3D12 9-mip chain (`20` chains = `180` mips): direct `direct_rec = 0.63 µs/mip` (`close = 3.8 µs`); bridged `bridged_rec = 5.80 µs/mip` (`52.2 µs` per 9-mip chain, `close = 44.6 µs`).
  - Static checks: `cargo clippy -p victory-gpu --lib --tests --locked -- -D warnings` (0 warnings), `cargo xtask policy --staged` pass.
  - **Limits & next steps**: Verified via synthetic tests and micro-benchmarks; not yet re-tested across another 3-hour live gameplay run.

## 2026-12-13-bc-uncompressed-direct · Regression Fix: Restore D3D12-Native Uncompressed <-> BC Direct Copies

- **Regression & symptoms**: On live run `victory-nvidia-20261212-165205-22912.log` (4K + DLSS Quality + 1x FG + HWRT, Grassrivers wetlands) after `fbd7da02`, `CopyTextureRegion skipped` fired **1,522,689 times**. Both 4K captures (`v1_5468`, `v2_5668`) showed intact grass/water/characters/vehicles over a **severe axis-aligned square checkerboard of pitch-black terrain tiles (with diagonal wireframe lines)**.
- **Root cause**:
  1. `plan_copy_texture_region` in `fbd7da02` only allowed same-typeless-family or equal-`(element_bytes, block_side)` bridged copies, omitting D3D12-native **64-bit / 128-bit uncompressed <-> block-compressed direct copies** (`src_fmt=17 R32G32_UINT -> dst_fmt=71 BC1_UNORM` `5808×5808` terrain virtual-texture atlas tiles, and `src_fmt=3 R32G32B32A32_UINT -> dst_fmt=78 BC3_UNORM_SRGB` `2048×2048` 12-mip baked textures).
  2. Furthermore, since `625a19aa`, `copy_texture_region_valid` wrongly enforced 4-texel alignment on `src_box` using `dst_bc`; per D3D12 spec, `src_box` is in **source texel units**, so non-4-multiple boxes like `left=66, right=132` on uncompressed `R32G32_UINT` are completely valid (only `dst` `(x, y)` must be 4-aligned, and destination extent scales by `4×`, i.e. `66×66` blocks = `264×264` BC1 texels).
- **Fix & verification**:
  - `crates/victory-gpu/src/list.rs`: added `copy_formats_bc_uncompressed_direct` (64-bit `BC1/BC4 <-> R32G32/R16G16B16A16`; 128-bit `BC2/BC3/BC5/BC6H/BC7 <-> R32G32B32A32`), classified as `CopyTexPlan::Direct` (zero bridge overhead), moved `src_box` 4-texel alignment strictly to `src_bc`, applied `×4` / `div_ceil(4)` destination extent scaling when `dst_bc != src_bc`, and allowed `4×`-scaled uncompressed <-> BC pairs in `copy_resource_compatible`.
  - `crates/victory-gpu/tests/unit/list.rs`: extended the live RTX 4090 D3D12 test `d3d12_cross_family_bc3_to_bc7_mip_chain_bridges_cleanly_on_host_device` to execute both exact failing patterns (`528×528 R32G32_UINT box={66,264,132,330} -> 5808×5808 BC1_UNORM` and `512×512 + 1×1 R32G32B32A32_UINT -> 2048×2048 BC3_UNORM_SRGB` across all 12 mips); `cargo test --locked -p victory-gpu --lib -- list::tests::copy_texture_region list::tests::plan_copy_texture_region list::tests::d3d12_cross_family` **3 passed, 0 failed**.
  - **Next steps**: Off-repo save snapshot (coordinates & clock) archived for Grassrivers repro; pending live confirmation with the rebuilt binary that terrain tiles render cleanly with `0` skipped copies.
