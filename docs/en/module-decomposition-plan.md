# Large modules: boundaries and acceptance

[简体中文](../module-decomposition-plan.md) · [Docs](README.md)

Line counts measure reading cost, not a design boundary. Split by ownership, synchronisation and independently testable responsibilities. File sizes from 2026-12-09 are historical.

## Sequence

1. `host.rs`: separate submission and flights, presentation, recording and buffers while keeping one owner for devices and queues.
2. `shadow.rs`, `watch.rs` and descriptors: separate CPU copies, dirty pages, landing and view translation. Do not duplicate registries.
3. `hwrt.rs`, `draw.rs` and `list.rs`: split by resource lifetime and recording while preserving entry points and calling conventions.
4. `victory-shader/src/emit/`: separate analysis, instruction generation and containers. Moving source can affect translation fingerprints; cache warmth is not runtime speed.

## Review checklist

Move one responsibility at a time. Check lock order, visibility, conditional compilation, external tests and safety notes. Attribute refactoring separately from policy changes. See the [module](journal/engineering/2026-12-09-modules.md) and [draw](journal/engineering/2026-12-09-launcher.md) records.

<a id="evidence"></a>

<details>
<summary>Historical evidence · old instructions and estimates are not current guidance</summary>

| Rank | Lines | Size | Path | Dominant Mixed Responsibilities |
|---:|---:|---:|---|---|
| 1 | 22,249 | 984 KB | `crates/victory-gpu/src/host.rs` | Device init, `HostList`, `Deferred`, `Batch` refresh engine, `Line` / `Flight` / `Handoff` async submission & relay, card-compare scheduling, `Presenter` / swapchain / `Meter` telemetry, WBI diagnostics, memory pools |
| 2 | 15,842 | 684 KB | `crates/victory-shader/src/emit/lower.rs` | GFX10 IR evaluation, ALU/VALU/SOP lowering, memory/image/sample lowering, mesh/primitive export lowering, interpolation, control-flow emission |
| 3 | 11,546 | 469 KB | `crates/victory-gpu/src/descriptor/host.rs` | Descriptor heap mirroring, dirty page scanning, CBV/SRV/UAV/sampler translation, L1 view caches, dynamic slot allocation |
| 4 | 10,938 | 447 KB | `crates/victory-gpu/src/shadow.rs` | Title-memory shadow mapping, BAR heap pool, two-sided `file_cpu` spill, dirty hashing/comparison, red-zone LRU eviction, copy-back |
| 5 | 9,506 | 425 KB | `crates/victory-gpu/src/draw.rs` | Graphics/compute/mesh draw/dispatch recording, root-signature binding, indirect clamp dispatch, PSO/state caching |
| 6 | 8,321 | 364 KB | `crates/victory-shader/src/emit/bitcode/opt.rs` | LLVM/DXIL IR optimisation passes (DCE, GVN/CSE, algebraic fold, CFG simplification, address/resource folding) |
| 7 | 8,081 | 318 KB | `crates/victory-shader/src/emit/rayquery.rs` | Software/inline ray-query loop recognition, TLAS/BLAS leaf fetch matching, candidate commitment, DXIL `RayQuery` state-machine synthesis |
| 8 | 7,529 | 313 KB | `crates/victory-gpu/src/hwrt.rs` | Xbox BVH ABI parsing, BLAS arena/pool & liveness, TLAS instance table ring/delta upload, batched AS build + barrier emission, init queue |
| 9 | 6,904 | 273 KB | `crates/victory-gpu/src/watch.rs` | Win32 `GetWriteWatch` journal, page-guard VEH handler, sharded `GuardSet`, lock-free `PageEpochs`/`Bits`, `SoftViews`/`RangeLock` |
| 10 | 5,292 | 213 KB | `crates/victory-gpu/src/resource.rs` | Console resource tracking, VA-to-resource lookup, slot eviction, state/view metadata |
| 11 | 4,939 | 196 KB | `crates/victory-gpu/src/list.rs` | Console command-list vtable, draw/copy/barrier/RT front-end recording, `HostList` bridging |
| 12 | 4,767 | 185 KB | `crates/victory-hle/src/modules/xmem.rs` | Console virtual memory allocation, physical pages, sparse commit, upload space reservation |

| Proposed Shared Module | Replaces Duplication Across | Small Interface & Payoff |
|---|---|---|
| `crates/victory-gpu/src/host/markers.rs` *(Phase 0 — landed immediately)* | Ad-hoc diagnostics/profiling hooks across `host.rs`, `cardmeter.rs`, `hwrt.rs`, `cross.rs` | `enabled()`, `scoped_list()`, `scoped_queue()`, `begin_list()` / `end_list()` using stack-buffered `WINPIX_EVENT_ANSI_VERSION` (`1`) with zero heap allocation; unifies Nsight Systems, Nsight Graphics, and PIX GPU markers. |
| `crates/victory-gpu/src/d3d_barrier.rs` | `D3D12_RESOURCE_BARRIER` (57 sites) & `D3D12_BUFFER_BARRIER` (36 sites) across `host.rs`, `cross.rs`, `place.rs`, `send.rs`, `card_steps.rs`, `hwrt.rs`, `hud.rs`, `replay/play.rs` | Unified `BarrierBatch` supporting both Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`) and legacy fallback (`ResourceBarrier`), automatic coalescing + `barstat` accounting in one place. |
| `crates/victory-gpu/src/sync_util.rs` | `unwrap_or_else(\|e\| e.into_inner())` (**255 sites** in `victory-gpu`, 96 in `host.rs`), `WaitForSingleObject` / fence-wait patterns (`host.rs`, `hwrt.rs`, `recorder.rs`, `upcheck.rs`) | `lock_recover(&Mutex<T>)`, `read_recover`/`write_recover`, and `FenceWaiter` RAII wrapper owning `(ID3D12Fence, HANDLE)` with clean drop and timeout/error handling. |
| `crates/victory-gpu/src/range_util.rs` | Interval coalescing/merging (`written_spans`, `merge_ranges` in `list/thin.rs`, `host/cross.rs`, `host.rs`, `shadow.rs`, `watch.rs`) | Single audited `coalesce_sorted` / `merge_ranges_into` / `overlaps_any` generic over `(u64, u64)` & `(usize, usize)` with reusable scratch `Vec` (zero allocation on hot paths). |
| `crates/victory-gpu/src/host/telemetry.rs` | Scattered `AtomicU64` counters (`SUBMISSION_US`, `HUD_*`, `SPLIT`, `SEND_SPLIT`, `COPY_BACK`, `CARD_CLOCK_US`, `JOB_GAP_PROF`) + `Meter` / `FrameTimes` / `perf summary` formatting in `host.rs` | Single lock-free `Telemetry` facade feeding both 5-second structured `perf summary` logs and 2 Hz `hud.rs` snapshots so HUD and logs never diverge. |

</details>
