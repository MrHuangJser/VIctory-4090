# Streaming crashes: acceleration structures and descriptors

[简体中文](../../../journal/stability/device-removed.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: Milestones 1–5: reuse, views and submission](early-hwrt.md) · [Next: Async faults: submission order and DRED](async-dred.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j006"></a>

## J006 · M5.1 · Device removal on area changes

Runs 155308 and 163323 stalled before 0x887A0005. Correct HWRT cache reuse; both port configurations failed, so one switch could not explain it.

M5.1 · [中文记录](../../../journal/stability/device-removed.md#j006)

<a id="source-j006"></a>

<details>
<summary>J006 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.1: New-Area `0x887A0005` Crash Root Cause & HWRT Cache Safety Fix

### Observed Failure Pattern (`155308.log` & `163323.log`)
- Entering a new area produced a repeatable sequence: sharp FPS drop + stutter
  during streaming (`2.6-4.3 FPS`, `488-1061 ms` peaks), followed shortly after
  by **`GetDeviceRemovedReason() = 0x887A0005`** (`DXGI_ERROR_DEVICE_REMOVED` —
  GPU hardware fault/reset, **not** `0x887A0006` TDR timeout):
  - `155308.log` (Port #1 ON): failed at frame `4101` (`3m15s`), `6.6 ms` after
    first-binding 6 compute pipelines including two `78-79 KiB` shaders
    (`7fb216a0c6dee3a9`, `dbba7e080e26ec20`).
  - `163323.log` (Port #1 OFF): failed at frame `15610` (`2m54s`, after FPS had
    already recovered to `19.8 FPS` / `49.0 ms`), `26.2 ms` after first-binding
    5 compute pipelines including two `72-74 KiB` shaders (`55858df1827ed9d0`,
    `c41429a8461b2032`). None of these four shaders ran in `134620`/`142826`.

### Proven Code Bug & Fix (`crates/victory-gpu/src/hwrt.rs`)
- **Root cause**: Telemetry across all four runs (`134620`, `142826`, `155308`,
  `163323`) showed **`releases_evicting=0`** and **`evictions=0`** — the title
  streams meshes inside persistent sub-allocated arenas and recycles virtual
  addresses in place without freeing resources or triggering `evict_range`.
  Broadening `cached_meshlet_ib` (to `b.is_rehydrate`) and `validated_ibs` (to
  non-update rebuilds and rehydrates, where `validated_ibs` has no idle eviction)
  could therefore return stale decoded indices or stale `max_idx` on recycled
  new-area streaming addresses, risking out-of-bounds vertex reads during DXR
  BLAS builds/traces (`0x887A0005`).
- **Fix**: Restored `b1622ed2` safety boundaries in `hwrt.rs` —
  `cached_meshlet_ib` only caches `!b.is_rehydrate` dynamic BLASes (rehydrates
  decode inline via `decode_rockstar_meshlet_ib` into batch staging), and
  `validated_ibs` lookup/insert is gated strictly to `was_update_req` /
  `!b.is_rehydrate`.
- **Diagnostics Ready**: Rebuilt both `release` (`target\release\victory.exe`)
  and `diag` (`target\diag\victory.exe`, `--features diagnostics`). If the
  new-area crash still reproduces after the `hwrt.rs` fix, running
  `PLAY_MEMORY_RT.cmd -Dred` will capture exact DRED breadcrumbs, faulting GPU
  command/shader, and page-fault VA.

---

</details>

<a id="j007"></a>

## J007 · M5.2 · DRED and reference lifetimes

A 99.7% view-cache hit rate did not stop crashes. Follow DRED evidence through TLAS ownership of BLAS storage; cache efficiency is not stability.

M5.2 · [中文记录](../../../journal/stability/device-removed.md#j007)

<a id="source-j007"></a>

<details>
<summary>J007 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.2: DRED Root-Cause Findings & HWRT TLAS/BLAS Lifetime Fixes

- **Measured post-5.1 runs & DRED triage**:
  - Release run (`2m11s`, steady Window after first `30 s`): FPS `20.5` (`P50 57.9 ms`), Max `5,273.8 ms` (`-13.1%` vs `6,068.7 ms` baseline), `gpu_busy_ms 33.3 ms` (`24.5-31.7 ms` steady), Shadow virtual-view cache hit `99.7%` (`map+unmap 177.7 -> 9.9 ms`, `-94.5%`), XMem virtual-view cache hit `98.5%` (`misses -96.9%`), Commit peak `32,252 -> 31,739 MB` (`-513 MB`), VRAM peak `16,908 -> 16,427 MB` (`-481 MB`). However, entering the same new streaming area still reproduced `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) without any large compute-shader first-bind stall, ruling out the P0/P1/P2 memory-cache changes and the shader-first-bind hypothesis.
  - Diagnostic `-Dred` run (`6m32s`): `0x887A0005` occurred in the same streaming area with `PageFaultVA == 0`, `breadcrumbs (done/count, list) []`, zero Windows System Event Log TDR (`4101`/`nvlddmkm`) events, and `List 5 of 33` executing in-flight RayQuery/compute resolve dispatches — matching pre-P0 evidence of RT-core traversal hitting a retired BLAS through a stale or dangling TLAS VA.
- **Root-cause fixes in `crates/victory-gpu/src/hwrt.rs`**:
  - **Evict stale TLASes cleanly instead of draining their graveyards**: raised `STALE_TLAS_MS` from `10_000` (`10 s`) to `60_000` (`60 s`, updating `check::REASONS`) and updated `HwRtManager::sweep` so TLASes failing `tlas_in_use` are removed from `tlas_map` and retired (`retire(stale)`) with `hold.graveyard` kept attached, preventing a still-registered TLAS from tracing freed BLAS GPU VAs.
  - **Retain BLAS graveyards on recording-time replaced and freed TLASes**: added `pending_replaced_tlases: Mutex<Vec<Weak<HostAs>>>` populated inside `tlas_map.write()` in `alloc_or_reuse_tlas`, `execute_copy` (TLAS overwrite), and `title_memory_freed` (`gone_tlas`). While still held alive by deferred command lists or `host::retire`, these `Weak` TLAS entries continue receiving referenced evicted BLASes via `hold_for_tlas_set_locked` and auto-prune once retired.
  - **Close eviction/graveyard lock gaps without lock-order inversion**: enforced `as_map -> submitted_blas_map -> tlas_map -> pending_replaced_tlases -> HostAs::hold` across `publish_blas_batch`, `execute_copy`, `hold_for_live_tlases_locked`, `hold_for_tlases`, and `sweep`, queried `descriptor::active_tlas_views()` outside all HWRT locks in `sweep` (omitting it from per-eviction paths), bumped `as_map_version` when `sweep` evicts idle BLASes, and deferred dropping upgraded TLAS / retired BLAS handles until all HWRT locks are released.
  - Added regression unit tests `stale_tlas_sweep_evicts_tlas_from_map_instead_of_leaving_dangling_entry` and `recording_time_replaced_tlas_retains_referenced_blas_in_graveyard`.

---

</details>

<a id="j008"></a>

## J008 · M5.3 · Correct RayQuery lowering

Fix DXIL opcode mapping and guard reads without a committed hit. Run 010236 lasted 8 min 19 s without a crash or pipeline failure. Later streaming faults remained separate.

M5.3 · [中文记录](../../../journal/stability/device-removed.md#j008)

<a id="source-j008"></a>

<details>
<summary>J008 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.3: Root Cause & Fix of `0x887A0005` — DXIL `RayQuery` Opcode Swap & Unchecked `Committed*` Getters

### Elimination Matrix
- `HWRT=0` runs passed cleanly (`204929`, `233038`, with RT resolve on or off).
- `HWRT=1` runs with `VICTORY_HW_RT_EMPTY_TLAS=1`, `VICTORY_INDIRECT_BATCH=0`, `VICTORY_HW_RT_NO_BUILD=1`, and `VICTORY_HW_RT_NO_BUILD=1 + VICTORY_HW_RT_NO_HLE=1` (`001107`) all hit `0x887A0005`, ruling out the HLE BVH builder and GPU acceleration-structure builds/refits.
- Diffing all 2,734 compute shaders between `HWRT=0` and `HWRT=1` narrowed the difference in `001107` to the 14 bound `RayQuery`-lifted compute shaders.

### Root Causes & Fixes (`victory-shader`)
1. **Swapped DXIL `RayQuery` 3x4 matrix opcodes** (`crates/victory-shader/src/emit/shader.rs`):
   - `COMMITTED_OBJ_TO_WORLD_3X4` was misassigned to opcode `187` (`RayQuery_CandidateWorldToObject3x4`) and `CANDIDATE_WORLD_TO_OBJ_3X4` to `188` (`RayQuery_CommittedObjectToWorld3x4`), verified against `dxc.exe` SM 6.6 output.
   - All 6 primary RT trace compute variants were invoking `CandidateWorldToObject3x4` (`187`) after `Proceed()` completed (DXR 1.1 state-machine UB + corrupt inverse transforms). Fixed (`187`/`188`) and added regression unit test `ray_query_matrix_opcodes_match_dxil_spec`.
2. **Unchecked DXR 1.1 `Committed*` state getters** (`crates/victory-shader/src/emit/rayquery.rs`):
   - Callbacks (`committed_*_old`), post-loop `done_blk` readouts (`CommittedBaryU`/`V`, `CommittedFrontFace`), and `Single`/`Merged` attribute loads called hit-only `Committed*` DXIL intrinsics on missed (`CommittedStatus() == 0`) or inactive lanes.
   - Unified active-lane `guard` branching and `CommittedStatus == 1` gating across callbacks, `done_blk`, and `emit_committed_attr_checked`.
   - Offline validation with `dxil.dll`: `19/19` lifted RT compute shaders validated; disassembly showed opcode `187` dropped to `0` across all 6 trace variants (`188` = `54/18/18/54/18/54`), and `150/150` hit-only getters guarded in the primary trace shader.

### Verified Full-HWRT Measurements (4K DLSS Performance, Series X, `FG=0`, `VICTORY_FILE_BACKED_PAGES=native`)
- **`victory-nvidia-20261202-010236.log` (8m19s driving/neighborhood)**: `0` crashes, `0` pipeline failures, `20.6 FPS` (`P50 55.1 ms`, `Max 4,774.2 ms`, `-21.3%` vs P0 `134620`), `gpu_busy_ms 30.5 ms`, `Shadow 99.8%` (`map+unmap 45.6 ms`, `-74.3%`), `XMem 96.7%` (`misses -78.4%`, `oversize 0`), `graveyard peak 20 MB`.
- **`victory-nvidia-20261202-011357.log` (4m05s coastal/water)**: `0` crashes, `0` pipeline failures, `26.7 FPS` (`+25.7%` vs P0 `134620`), `cpu_submit 37.9 ms` (`-17.4%`), `refreshes 13.5 ms` (`-27.7%`), `cpu_back 14.1 ms` (`-23.6%`), `gpu_busy_ms 27.7 ms`, `Shadow 99.9%` (`map+unmap 6.1 ms`, `-96.6%`), `XMem 99.8%` (`misses -99.2%`), `live AS 318 MB`, `graveyard 3 MB`, `Commit peak 27,532 MB` (`-14.6%`), `VRAM peak 14,381 MB` (`-14.9%`).

### Follow-Up Rendering & Integration Items
- Wire `hwrt::requested()` cleanly into `pipeline::builder_runs()`, `host/panel.rs` (`RAY TRACING ON`), and `draw::sky_miss_left_out()` / `ambient.rs` / `mirror.rs` (the F3 panel currently reports `RAY TRACING OFF` and `sky_miss_left_out()` skips the reflections miss pass even under `VICTORY_HW_RT=1`).
- Triage three newly observed rendering artifacts under full HWRT:
  1. Transient rainbow/colored probe tint on distant sunlit light-colored walls (resolves when moving closer or holding camera still).
  2. World-space diagonal diamond grid seams on shallow water near docks (visible at intermediate view angles/distances, changing from dark lines to faint bright lines when panning).
  3. View-angle-dependent reflection stipple/noise patches on water surfaces.

---

</details>

<a id="j009"></a>

## J009 · M5.4 · Residency and queue order

Check ray parameters, default-buffer residency and the initialisation queue. Allocation alone does not make pages ready; wait for residency before publishing mappings.

M5.4 · [中文记录](../../../journal/stability/device-removed.md#j009)

<a id="source-j009"></a>

<details>
<summary>J009 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.4: Streaming-Area `0x887A0005` Triage — HWRT Residency, Queue/Publish Ordering, `GeometryIndex()` Alignment & Per-List WBI Isolation

### Problem & Evidence
- Subsequent full-HWRT runs (`131941`, `133334`, `142816`, `180617`, `191824`) still hit silent `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`, `PageFaultVA == 0`, empty DRED breadcrumbs) ~`1.5-3.5` minutes in when entering populated streaming areas.
- Diagnostics added (`VICTORY_WBI_TRACE=1`, GPU `WriteBufferImmediate` markers + 4-channel `COPY`-queue ring counters) proved across `131941`, `133334`, `180617`, and `191824` that all async `COPY` queues (`relay_copy`, `tex_ahead_0`, `tex_ahead_1`) were idle (`in == out`) at removal time.
- D3D12 Debug Layer run (`133334`) caught two distinct host-side hazards previously masked by `ID`-only log rate-limiting:
  - `id=538` (`INVALID_SUBRESOURCE_STATE`): `card_check` bound buffers still in `COPY_DEST` (promoted from `COMMON` earlier in the same `ExecuteCommandLists` batch).
  - `id=1047` (`OBJECT_ACCESSED_WHILE_STILL_IN_USE`): `HostList::prelude` emitted `DIRECT`-queue transition/aliasing barriers on textures still being written by `uploads ahead` on the `COPY` queue.
- `180617` (`1m47s`, `frame=14120`) crashed during a 15-second HWRT streaming burst (`live_as 2,714 -> 3,776`, `366 -> 480 MiB`). After fixing HWRT residency/queue/publish ordering, `191824` doubled survival to `3m27s` (`frame=28891`) and crashed `7 µs` after `hwrt: failed to decode Rockstar meshlet IB; skipping geometry` on multi-geometry BLASes.

### Fixes Implemented
1. **DXIL `RayQuery` `RayDesc` Sanitization** (`crates/victory-shader/src/emit/rayquery.rs`):
   - Added `Lower::sanitize_ray_desc` at `TraceRayInline` sites so NaN/Inf origins/directions or negative `TMin` / `TMax < TMin` are clamped to a clean zero-length miss ray instead of risking RT-core hardware faults.
   - Path-sensitive constant-PHI CFG reachability audit across all 20 lifted `RayQuery` compute shaders confirmed 0 dynamically reachable uninitialized `RayQuery` handles.
2. **HWRT Buffer Residency & Page-Table Mapping** (`crates/victory-gpu/src/hwrt.rs`, `crates/victory-gpu/src/host.rs`):
   - Updated `create_default_buffer` to allocate with `host::not_resident()`, wait on `host::resident_soon(device, &res, true)` (`mapped()`), and mark `host::hot(device, &res)`.
   - Updated `cached_meshlet_ib` to allocate with `host::not_resident()`, `host::resident`, and `host::mapped`, and released `self.pool` across `create_default_buffer` in `ensure_scratch` / `ensure_instances`.
   - Added missing `before_send(&self.queue)` in `Host::send_published`.
3. **Persistent `COMPUTE` `InitQueue` & Submission-Ordered TLAS/BLAS Publishing** (`crates/victory-gpu/src/hwrt.rs`):
   - Replaced per-reallocation temporary `DIRECT` `CreateCommandQueue` (hooked by Streamline) + CPU spin-wait in `init_empty_tlas_buffer` with a single persistent `COMPUTE` `InitQueue` created once in `HwRtManager::new`.
   - Stopped spurious TLAS reallocations during concurrent `VICTORY_THIN=1` worker recording (`!existing.shared_copy`), added submission-ordered `publish_tlas` (keeping `tlas_map` and `refresh_tlas_views` in true submission order), and synced `as_map` alongside `submitted_blas_map` in `publish_blas_batch`.
4. **Multi-Geometry BLAS `GeometryIndex()` Preservation & `was_update_req` IB Cache Scope** (`crates/victory-gpu/src/hwrt.rs`):
   - Replaced `continue;` skips inside `execute_blas_batch` with spec-compliant inactive geometry descriptors (`inactive_triangle_geom` / `inactive_aabb_geom`, `StartAddress = 0, VertexCount = 0`) so `host_geoms.len() == b.geometries.len()` always holds and `RayQuery::CommittedGeometryIndex()` never shifts onto a mismatched geometry's vertex/index/material table entry.
   - Gated both `cached_meshlet_ib` and `validated_ibs.insert` strictly on `was_update_req` (instead of `!b.is_rehydrate`) so static streaming-arena BLAS builds decode meshlet IBs inline into batch staging and never serve stale cached indices on recycled addresses.
5. **Cross-Queue Texture Sync, `card_check` Decay Boundary & `VICTORY_WBI_SYNC=1`** (`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/texture/ahead.rs`):
   - Added `texture::ahead::listed` synchronization in `HostList::prelude` for `syncs`, `uploads`, `aliased_prelude`, and `states` (fixing `id=1047`), and upgraded `HostTexture::ahead` atomics to `Acquire`/`Release`/`AcqRel`.
   - Added an `ExecuteCommandLists` cut before `card.check` in `send_published` and `submit` so buffers decay `COPY_DEST -> COMMON` before `card_check` binds them as SRVs (fixing `id=538`), and updated `Host::log_messages` deduplication to key on `(id, severity, pointer-stripped signature)`.
   - Upgraded `VICTORY_WBI_TRACE=1` with `VICTORY_WBI_SYNC=1` (synchronous per-list fence wait + immediate `GetDeviceRemovedReason()` check after every command list and around `card_sync` / `Present`), full pipeline-list logging, and recent list-ring output.

### Verification
- RTX 4090 D unit & DXR 1.1 GPU tests: `hwrt` (`10/10`, including `dxr11_out_of_order_tlas_and_blas_recording_publishes_in_submission_order` and `dxr11_multi_geometry_blas_preserves_geometry_index_when_earlier_geometry_is_skipped`), `wbi`, and `texture::ahead` (`2/2`).
- Live verification in `victory-nvidia-20261202-200730.log` (`VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=1`) reached `6m55s` (`46,910` submissions) and isolated the exact faulting command list in Milestone 5.5 below.

---

</details>

<a id="j010"></a>

## J010 · M5.5 · Descriptor type isolation

Trace failing list L701109 to bindless CBV and null-slot type mismatches. Mark slots with VIEW_CONSTANT and cover hardware and WARP with a synthetic case.

M5.5 · [中文记录](../../../journal/stability/device-removed.md#j010)

<a id="source-j010"></a>

<details>
<summary>J010 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.5: Exact Faulting List (`L701109`) Isolated — NVIDIA `raw_twins=false` Bindless `ResourceHeap` CBV/Null/Structured Descriptor-Type Mismatch Fix

### Problem & Evidence
- `victory-nvidia-20261202-200730.log` (`VICTORY_WBI_SYNC=1`) caught `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) synchronously on a single command list (`where_tag="submit" idx=0 total=2`, immediately after `L701790=[card_check]` completed cleanly, with all 3 async `COPY` queues idle at `in == out` and Streamline `Present` failing 183 ms later).
- The faulting submission contained 1 compute command list (`L701109`, multi-frame hair/groom compute pass containing 32 compute shaders, none of which use `RayQuery`).
- Cross-run `first bind` correlation across `180617`, `191824`, and `200730` showed that **the exact same 3 hair compute pipelines** bound for the very first time in the session `3.1-4.0 s` before the crash in all three runs (recorded into the multi-frame hair compute list and faulting the GPU the moment that list was submitted).
- **Root Cause (Three Interlocking NVIDIA-Only `raw_views() == 0` / `raw_twins=false` Bugs)**:
  1. **Cross-type bindless `ResourceHeap` buffer descriptor loads (`victory-shader/src/emit/{shader,mod,lower}.rs`)**: On NVIDIA (`MaxViewDescriptorHeapSize == 1_000_000` -> `raw_views() == 0`), there is no raw-SRV twin region in the descriptor heap; every `ResourceHeap` handle dereferences `ResourceDescriptorHeap[slot]` directly. `SLOT_STRIDES[slot]` previously encoded `0` for both `View::Constant` (`D3D12_CONSTANT_BUFFER_VIEW_DESC`) and null/unwritten/texture slots (`null_view` `Texture2D` SRV / `null_buffer_view` `Buffer` SRV). `Lower::smem` branched on `stride != 0 ? rawBufferLoad : cbufferLoadLegacy` (issuing `cbufferLoadLegacy` on `Texture2D`/`Buffer` SRVs whenever `stride == 0`), while `Lower::buffer` never checked `SLOT_STRIDES` at all for untyped/narrow/format loads (issuing unguarded `rawBufferLoad` on `CBuffer` and `Texture2D` hardware descriptors). In the faulting hair shaders, the exact same `ResourceHeap` descriptor slot was accessed by both `Lower::buffer` (unguarded `ByteAddressBuffer`) and `Lower::smem` (`stride == 0 -> CBuffer`), guaranteeing a hardware descriptor-type mismatch and GPU MMU fault whenever `stride == 0` (<= 64 KiB groom CBV or null slot `0`). Additionally, `Lower::slot_word` only matched `Source::Loaded`, leaving `Fetched`/`Phi`/`Select`/`Lanes`/`LanePhi` `ResourceHeap` descriptors unguarded.
  2. **Bindless `View::Constant` mirroring & 256-byte alignment (`victory-gpu/src/descriptor/host.rs`)**: `View::Constant` reported `is_buffer() == true` (`later == true` in `mirror_inner`), but `view_stride_and_kind` returned `(None, 0)`, so non-tabled `View::Constant` slots were never tracked in `self.buffers`/`self.changed` or mirrored/refreshed by `heap_buffer_pass`, and `make_twinned` on NVIDIA refused 16-byte-aligned CBVs (`gpu % 256 != 0`, logged in `200730`) instead of allocating a 256-byte-aligned `shadow::exact` copy and clamping `SizeInBytes` to `room & !255`.
  3. **Non-16-byte structured views & raw null UAVs (`victory-gpu/src/descriptor/host.rs`)**: When `raw_views() == 0`, `off_elements` allowed non-16-byte-aligned structured buffer views (e.g. stride `8` at offset `8`) to stay off 16 bytes so `raw_window` failed and left a `StructuredBuffer` SRV where translated shaders read `ByteAddressBuffer`; `null_for` emitted a typed `R32_UINT` null buffer UAV for raw/structured UAVs; and `mirror_inner` did not clear `SLOT_STRIDES[index]` when `!later && kept.is_none()`.

### Fixes Implemented
1. **Explicit `VIEW_CONSTANT` Bit in `SLOT_STRIDES`** (`crates/victory-shader/src/emit/{shader.rs,mod.rs,diff_tests.rs,waterfall_tests.rs}`):
   - Narrowed `VIEW_STRIDE_BITS` to `(1 << 29) - 1` and added `VIEW_CONSTANT = 1 << 29` to distinguish live `View::Constant` CBV slots from null/unmade/texture slots (`0`).
   - Updated `diff_tests` and `waterfall_tests::run` to bind `SLOT_STRIDES` and mark `View::Cbv` with `VIEW_CONSTANT`.
2. **Guarded Bindless `ResourceHeap` Buffer Lowering** (`crates/victory-shader/src/emit/lower.rs`):
   - Extended `Lower::slot_word` (when `!allow_table`) to support `Phi`/`Select`/`Fetched`/`Lanes`/`LanePhi` `ResourceHeap` sources in addition to `Source::Loaded`, and added `Lower::slot_buffer_kind` returning `(stride, is_buffer, is_cbv)`.
   - Updated `Lower::smem` to run `cbufferLoadLegacy` only when `is_cbv` (`VIEW_CONSTANT`) is set (returning `0` on null/texture slots without touching the descriptor).
   - Updated `Lower::buffer` (gated on `used.is_none() && raw_views() == 0`, preserving AMD raw-twin `raw_views() != 0` behavior) to guard untyped `buffer_load_dword*`, narrow `byte`/`short` loads, and `tbuffer_load_format_*` (via factored `format_total_bits`/`format_convert`) across `is_buffer` (`ByteAddressBuffer`) vs `is_cbv` (`CBuffer`, using 16-byte row stride when indexed), and guard typed loads, stores, and atomics on `is_buffer` so null/texture slots cleanly yield `0` / no-op without hardware descriptor mismatch.
3. **Host Descriptor Alignment & Mirroring on `raw_views() == 0`** (`crates/victory-gpu/src/descriptor/host.rs`):
   - Updated `view_stride_and_kind` to return `(Some(0), VIEW_CONSTANT)` for non-empty `View::Constant` (`(None, 0)` for null `View::Constant(0, 0)`), and `HostHeap::constant_at` to write `VIEW_CONSTANT`.
   - Added shared `constant_home` used by both `make_twinned` and `buffer_copy` so non-256-byte-aligned or tail-crossing `View::Constant` slots on `raw_views() == 0` use a 256-byte-aligned `shadow::exact` copy with `SizeInBytes` clamped to `room & !255` (while tabled per-frame CBVs remain skipped in `heap_buffer_pass` via `copied_tabled`).
   - Updated `off_elements` to route non-16-byte-aligned structured views (`stride % 4 == 0`) through `shadow::exact` when `raw_views() == 0`, zeroed `SLOT_STRIDES[index]` on failed `mirror_inner` (`!later && kept.is_none()`), and emitted raw `R32_TYPELESS | RAW` null buffer UAVs in `null_for` for non-typed buffer UAVs.

### Verification
- `cargo test --locked -p victory-shader --lib`: new hardware + WARP DXIL-validated regression test `emit::valu_tests::resource_heap_cbv_and_null_slots_never_mismatch_raw_buffer_loads` passed (verifying `s_buffer_load_dword`, `buffer_load_dwordx2`, `buffer_load_ushort`, `tbuffer_load_format_xy`, `buffer_store_dword`, and `buffer_atomic_add` across raw SRV, CBV, raw UAV, and `Texture2D` null slots with `GetDeviceRemovedReason() == S_OK`), `size_tests` (`9/9`), `diff_tests` (`4/4`), and full shader lib (`471+` prior passing tests).
- `cargo test --locked -p victory-gpu --lib descriptor::host::tests` (`73/73`, including `constant_views_mark_view_constant_and_align_for_cbv_without_twins` and `views_off_their_elements_are_told`) and `hwrt::tests` (`8/8` on RTX 4090 D with SDK `dxcompiler.dll`).
- `crates/victory-gpu/build.rs` hashes all `victory-shader/src/**` files into `VICTORY_TRANSLATOR`, automatically invalidating stale cached DXIL and pipeline-library entries on rebuild.
- Live full-FPS verification runs on rebuilt `diag` binary (`213538`, `214900`) are documented in Milestone 5.6 below.

---

</details>
