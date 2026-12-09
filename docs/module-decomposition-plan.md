# Large-File Decomposition & Reuse Plan

## 1. Current Codebase Footprint (2026-12-09)

A full scan of `crates/`, `apps/`, and `xtask/` (`662` `.rs` files, `409,940` lines total) shows heavy concentration in a small set of monolithic implementation files:

- `>= 5,000` lines: **10 files** (`111,015` lines — **27.1%** of the entire workspace)
- `>= 3,000` lines: **23 files**
- `>= 1,000` lines: **92 files**

### Top Monolithic Source Files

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

---

## 2. Design Principles (Deep Modules & Clean Seams)

Splitting purely by line count creates shallow pass-through wrappers that hurt navigation and compile times. Every extraction must satisfy three criteria:

1. **Deep module, small interface**: Each new submodule owns its state, invariants, and internal helpers behind a narrow `pub(crate)` or `pub(super)` interface — callers should not know how locking, pooling, or D3D12 struct packing works inside.
2. **Real seam & zero hot-path regression**: Keep tight inner loops (`#[inline]`, flat `Vec`/slab storage, no extra `Arc`/`Mutex` hops or dynamic dispatch) identical in generated code.
3. **Preserve build/cache stability & 3-tier test layout**:
   - Every new module under `src/` keeps **zero inline `#[test]`** blocks; mirror tests under `<crate>/tests/unit/` (`docs/testing-layout.md`).
   - Note that `crates/victory-gpu/build.rs` fingerprints `crates/victory-shader/src/**` and `crates/victory-gpu/src/shader_cache.rs` into `VICTORY_TRANSLATOR`. Restructuring `victory-gpu` (outside `shader_cache.rs`) **never invalidates user shader caches**; schedule `victory-shader` splits alongside intentional translator changes so cache churn happens once.

---

## 3. Cross-Cutting Shared Primitives to Extract & Reuse

Before or alongside splitting individual large files, five heavily duplicated patterns in `victory-gpu` should become small, reusable deep modules:

| Proposed Shared Module | Replaces Duplication Across | Small Interface & Payoff |
|---|---|---|
| `crates/victory-gpu/src/host/markers.rs` *(Phase 0 — landed immediately)* | Ad-hoc diagnostics/profiling hooks across `host.rs`, `cardmeter.rs`, `hwrt.rs`, `cross.rs` | `enabled()`, `scoped_list()`, `scoped_queue()`, `begin_list()` / `end_list()` using stack-buffered `WINPIX_EVENT_ANSI_VERSION` (`1`) with zero heap allocation; unifies Nsight Systems, Nsight Graphics, and PIX GPU markers. |
| `crates/victory-gpu/src/d3d_barrier.rs` | `D3D12_RESOURCE_BARRIER` (57 sites) & `D3D12_BUFFER_BARRIER` (36 sites) across `host.rs`, `cross.rs`, `place.rs`, `send.rs`, `card_steps.rs`, `hwrt.rs`, `hud.rs`, `replay/play.rs` | Unified `BarrierBatch` supporting both Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`) and legacy fallback (`ResourceBarrier`), automatic coalescing + `barstat` accounting in one place. |
| `crates/victory-gpu/src/sync_util.rs` | `unwrap_or_else(\|e\| e.into_inner())` (**255 sites** in `victory-gpu`, 96 in `host.rs`), `WaitForSingleObject` / fence-wait patterns (`host.rs`, `hwrt.rs`, `recorder.rs`, `upcheck.rs`) | `lock_recover(&Mutex<T>)`, `read_recover`/`write_recover`, and `FenceWaiter` RAII wrapper owning `(ID3D12Fence, HANDLE)` with clean drop and timeout/error handling. |
| `crates/victory-gpu/src/range_util.rs` | Interval coalescing/merging (`written_spans`, `merge_ranges` in `list/thin.rs`, `host/cross.rs`, `host.rs`, `shadow.rs`, `watch.rs`) | Single audited `coalesce_sorted` / `merge_ranges_into` / `overlaps_any` generic over `(u64, u64)` & `(usize, usize)` with reusable scratch `Vec` (zero allocation on hot paths). |
| `crates/victory-gpu/src/host/telemetry.rs` | Scattered `AtomicU64` counters (`SUBMISSION_US`, `HUD_*`, `SPLIT`, `SEND_SPLIT`, `COPY_BACK`, `CARD_CLOCK_US`, `JOB_GAP_PROF`) + `Meter` / `FrameTimes` / `perf summary` formatting in `host.rs` | Single lock-free `Telemetry` facade feeding both 5-second structured `perf summary` logs and 2 Hz `hud.rs` snapshots so HUD and logs never diverge. |

---

## 4. Phased Decomposition Roadmap (Aligned with 60 FPS Optimization)

Rather than halting performance work for a big-bang refactor, decompose incrementally along the exact files touched by each performance wave:

### Phase 1 — `crates/victory-gpu/src/host.rs` (`22,249` -> `< 3,500` lines core)
`host/` already has 17 clean submodules (`card_steps`, `cross`, `hud`, `place`, `recorder`, `send`, etc.). Extract the remaining large vertical slices out of `host.rs` into sibling `host/*.rs` modules:

1. **`host/markers.rs`** *(Done first)* — Zero-alloc D3D12 PIX/Nsight GPU event markers (`VICTORY_GPU_MARKERS=1`).
2. **`host/telemetry.rs`** (`~1,400` lines) — `CardClock`, `HUD_*` counters, `SPLIT`/`SEND_SPLIT`/`JOB_GAP_PROF`, `Meter`, `FrameTimes`, `submit_split_line`, `card_clock_line`, `perf summary`.
3. **`host/present.rs`** (`~2,200` lines) — `Presentation`, `SwapChainRetry`, `Presenter`, `PlanePass`, `present_planes`, Streamline/FSR present integration, window resize/recovery.
4. **`host/refresh.rs`** (`~2,500` lines) — `Batch`, `NoncardedBloom`, `Touch`, `refresh_front`, `flush_all`, `title_written*`, `Deferred` step execution (`run_copies`).
5. **`host/flight.rs`** (`~3,200` lines) — `Line`, `Flight`, `Sent`, `Handoff`, `SendItem`, `AsyncSendTake`, `PooledPreludeState`, `RelayFetch`, `RelayBack`, `victory-send` / `victory-relay` loops.
6. **`host/check.rs`** (`~1,400` lines) — `CardShared`, `CardWork`, `CheckJob`, `CheckWorkerState`, GPU compare/rehash scheduling.
7. **`host/pool.rs`** (`~1,000` lines) — `Budget`, `BudgetSlot`, `Counted`, `Scratch`, `Spare<T>`, `DefragCounter`, upload/readback ring allocators.
8. **`host/wbi.rs`** (`~1,200` lines) — Diagnostics-only `mod wbi` (currently inline at `host.rs:2506`).

*Payoff*: Every CPU-GPU serial-gap and transport-layer optimisation now edits a `1,000–2,500`-line focused file (`host/flight.rs`, `host/refresh.rs`, `host/present.rs`, `host/telemetry.rs`) instead of a 22k-line monolith.

### Phase 2 — Transport & Memory Layer (`shadow.rs`, `watch.rs`, `descriptor/host.rs`)
- **`shadow.rs` (`10,938` lines)** -> `shadow/` directory:
  - `shadow/bar_pool.rs` (BAR VRAM pool & budget enforcement)
  - `shadow/evict.rs` (red-zone LRU, `let_go_idle`, two-sided spill)
  - `shadow/copy_back.rs` (dirty compare + write-back into title memory)
  - `shadow/hash.rs` (chunk/SIMD hashing & dirty detection)
- **`watch.rs` (`6,904` lines)** -> `watch/` directory (already has `watch/rangelock.rs`):
  - `watch/journal.rs` (`Journal`, `PageEpochs`, `Bits`)
  - `watch/guards.rs` (`Guards`, `GuardSet`, `Blocks`, VEH fault handling & `VirtualProtect` batching)
  - `watch/ask.rs` (`Asking`, `AskedFirst`, `ask_ahead` orchestration)
  - `watch/soft_views.rs` (`SoftViews`, `Remapping`, `Reading`)
- **`descriptor/host.rs` (`11,546` lines)** -> split by responsibility:
  - `descriptor/translate.rs` (CBV/SRV/UAV/sampler descriptor decoding & host view creation)
  - `descriptor/heap_sync.rs` (dirty heap page scan & parallel copy batches)
  - `descriptor/cache.rs` (L1/L2 view caches & dynamic slot recycling)

### Phase 3 — Ray Tracing & Draw Front-End (`hwrt.rs`, `draw.rs`, `list.rs`)
- **`hwrt.rs` (`7,529` lines)** -> `hwrt/` directory:
  - `hwrt/abi.rs` (Xbox BVH structs, `OwnedGeometry`/`OwnedBuild`, index-buffer decode)
  - `hwrt/arena.rs` (`ArenaPacker`, `BlasArena`, `BlasPool`, `ScratchPool`, `Liveness`)
  - `hwrt/tlas.rs` (`TableRing`, `CachedBlasTable`, `TableDelta`, TLAS build & instance patching)
  - `hwrt/blas.rs` (batched BLAS build/refit/rehydrate + Enhanced Barriers)
  - `hwrt/init_queue.rs` (`InitQueue`, background AS init & validation `check`)
- **`draw.rs` (`9,506` lines)** -> `draw/` directory:
  - `draw/state.rs` (graphics/compute/mesh PSO & root-binding cache)
  - `draw/indirect.rs` (indirect draw/dispatch/mesh argument clamping & command signatures)
  - `draw/record.rs` (hot draw/dispatch emission)

### Phase 4 — Shader Translator (`victory-shader/src/emit/`)
Schedule alongside intentional DXIL/codegen optimisation waves (so `VICTORY_TRANSLATOR` invalidates once per shader wave):
- **`emit/lower.rs` (`15,842` lines)** -> expand existing `emit/lower/` (`amd`, `analysis`, `memory`, `minmax`, `pair`, `round16`) with:
  - `emit/lower/alu.rs` (VALU/SALU/conversion/bitfield lowering)
  - `emit/lower/image.rs` (texture load/sample/gather/store & coordinate lowering)
  - `emit/lower/buffer.rs` (raw/typed/structured buffer load/store/atomic lowering)
  - `emit/lower/export.rs` (VS/PS/MS outputs, MRT/depth/mesh primitive exports)
  - `emit/lower/cfg.rs` (structured control flow, phi, wave/lane ops)
- **`emit/bitcode/opt.rs` (`8,321` lines)** -> `emit/bitcode/opt/` per pass family (`dce.rs`, `fold.rs`, `cse.rs`, `cfg.rs`, `mem.rs`).
- **`emit/rayquery.rs` (`8,081` lines)** -> `emit/rayquery/` (`detect.rs`, `tlas.rs`, `leaf.rs`, `commit.rs`, `emit.rs`).

---

## 5. Verification Checklist for Every Split PR

Every decomposition slice must remain a pure refactor (no stealth behaviour changes mixed in) and pass:
1. `cargo clippy --workspace --all-targets --locked -- -D warnings`
2. `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`
3. `cargo test --workspace --locked`
4. `cargo xtask policy` (Rule #1 + strict zero-inline-test separation)
5. Matched before/after A/B timing check whenever a hot-path module (`host/refresh`, `host/flight`, `descriptor`, `hwrt`) is moved across compilation boundaries.
