//! Hardware ray-tracing support (DXR 1.1: native BLAS/TLAS builds via
//! `ID3D12Device5` / `ID3D12GraphicsCommandList4` and SM 6.6 `RayQuery`
//! execution on the host GPU's RT cores).
//!
//! Gated behind `VICTORY_HW_RT=1`. When enabled and the host GPU supports
//! `D3D12_RAYTRACING_TIER_1_1`, VIctory intercepts `XboxBvhBuilder.dll` via
//! HLE, builds native host BLASes and TLASes keyed by console GPU VA, remaps
//! TLAS `D3D12_RAYTRACING_INSTANCE_DESC::AccelerationStructure` addresses on
//! the GPU with a tiny compute shader, and hands host TLAS GPU VAs to lifted
//! `RayQuery` trace shaders.
//!
//! A DXR tier alone does not identify hardware. In CI run 49220953268
//! (2026-12-14), WARP advertised DXR 1.1 but divided by zero executing the
//! empty TLAS build. Exclude software before creating the manager; leave
//! the host device available to the other, non-HWRT paths.
//! https://learn.microsoft.com/windows/win32/api/dxgi/ne-dxgi-dxgi_adapter_flag
//!
//! Where it came from, and what changed on the way to native Windows:
//! dakisback2/VIctory-Nvidia-Linux ecc49d5b and 72f8316a wrote it for
//! vkd3d-proton; Leslie-d-a/VIctory-NVIDIA-HWRT (61e389e0, 5f55bca8,
//! 93d25392) ran it on Windows' own D3D12 (RTX 5080, Studio 621.24,
//! 2026-11-29) and found two things the Linux runs never showed:
//! - with `VICTORY_SOFT_VIEWS=copies` (what `victory play` sets) the title's
//!   vertex and index buffers are placeholders to Windows until touched, so
//!   [`readable_len`] materializes them first (`watch::materialize`);
//!   without it the scene had 7 BLAS instead of ~950 and frames went black;
//! - nothing was ever let go: a 20-minute drive kept 18 GB of structures on a
//!   16 GB card. A released title buffer now takes its structures with it
//!   (`VICTORY_HW_RT_EVICT=0`: kept) and a BLAS no TLAS named for
//!   `VICTORY_HW_RT_IDLE_S` seconds (30; 0: never) is let go and built again
//!   if a TLAS names it later.
//!
//! The translator's half (`victory_shader::emit::hw_rt`, `rayquery.rs`) keys
//! the shader cache on the switch only while it is on, and with it off every
//! translation is the one upstream makes. The menu's RAY TRACING item
//! (`VICTORY_BVH_BUILDER=1`, the title's own builder) is the other way to
//! ray-traced light and is not meant to run beside this one.
//! shortcut: the meshlet-compressed index and quantized vertex formats are
//! decoded on the CPU, from the title's memory.
// The builder's entry points take the title's pointers, as the rest of the
// console surface here does (`descriptor.rs`, `device.rs`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{Interface, s};

use crate::host::{HostList, host, retire, retire_resource, retire_resources};
use crate::object::{E_INVALIDARG, HRESULT, S_OK, This};

/// Whether hardware RT-core raytracing is requested (`VICTORY_HW_RT=1`, off
/// unless asked for). Pinned at its first answer: the HLE module, the
/// translations and the structures made all follow it, so it cannot change
/// while the title runs (not even through `VICTORY_AB`).
pub fn requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::asked_for!("VICTORY_HW_RT"))
}

/// Whether per-frame dynamic BLAS `PERFORM_UPDATE` refits are enabled
/// (on by default when `VICTORY_HW_RT=1`; set `VICTORY_HW_RT_REFIT=0` to
/// force full BLAS rebuilds).
fn blas_refit_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_REFIT").is_none_or(|v| v != "0"))
}

/// Whether Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`) may be
/// used for HWRT acceleration-structure and remap synchronization when the
/// host device supports `OPTIONS12::EnhancedBarriersSupported`
/// (`VICTORY_HW_RT_ENHANCED_BARRIERS=0` forces legacy `ResourceBarrier`).
fn enhanced_barriers_asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_HW_RT_ENHANCED_BARRIERS").is_none_or(|v| v != "0")
    })
}

/// Pure Blackwell (RTX 50) adapter detector used to gate hardware BLAS
/// compaction by default (RTX 50 prebuilt/auto compaction caused device loss
/// in upstream reports `#4149` / `#4322`; explicit `VICTORY_HW_RT_COMPACT=1`
/// still overrides).
fn is_blackwell_adapter(vendor_id: u32, name: &str) -> bool {
    if vendor_id != 0x10DE {
        return false;
    }
    let upper = name.trim_end_matches('\0').to_ascii_uppercase();
    let mut words = upper.split_ascii_whitespace();
    words.clone().any(|w| w == "BLACKWELL")
        || (!words.clone().any(|w| matches!(w, "ADA" | "QUADRO"))
            && words.any(|w| w == "RTX")
            && words.next().is_some_and(|model| {
                let digits = model
                    .strip_suffix("TI")
                    .or_else(|| model.strip_suffix('D'))
                    .unwrap_or(model);
                matches!(digits.as_bytes(), [b'5', b'0', b'1'..=b'9', b'0'..=b'9'])
            }))
}

fn is_blackwell_host() -> bool {
    static IS_BW: OnceLock<bool> = OnceLock::new();
    *IS_BW.get_or_init(|| {
        let Some(desc) = host().and_then(|h| h.adapter_desc()) else {
            return false;
        };
        let len = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..len]);
        is_blackwell_adapter(desc.VendorId, &name)
    })
}

/// Pure resolver for `VICTORY_HW_RT_COMPACT`: explicit `"0"` / `"1"` overrides
/// adapter defaults; unset defaults to on for pre-Blackwell GPUs and off on
/// Blackwell (RTX 50).
fn compact_enabled_for(env: Option<&str>, blackwell: bool) -> bool {
    match env.map(str::trim) {
        Some("0") => false,
        Some("1") => true,
        _ => !blackwell,
    }
}

/// Whether `CopyRaytracingAccelerationStructure(..., COMPACT)` executes real
/// hardware BLAS compaction using GPU postbuild `COMPACTED_SIZE` readbacks
/// (on by default on pre-Blackwell GPUs, off by default on RTX 50 Blackwell;
/// set `VICTORY_HW_RT_COMPACT=0|1` to override).
fn compact_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let env = std::env::var("VICTORY_HW_RT_COMPACT").ok();
        compact_enabled_for(env.as_deref(), is_blackwell_host())
    })
}

/// Whether legacy `ResourceBarrier` fallback paths emit per-resource
/// `D3D12_RESOURCE_UAV_BARRIER`s instead of full-pipeline global UAV barriers
/// (`VICTORY_HW_RT_SCOPED_BARRIERS=1`, opt-in).
fn scoped_rt_barriers_enabled() -> bool {
    crate::asked_for!("VICTORY_HW_RT_SCOPED_BARRIERS")
}

/// Builds deduplicated per-resource legacy `D3D12_RESOURCE_BARRIER_TYPE_UAV`
/// barriers for `resources`, falling back to a single global UAV barrier if
/// `resources` is empty.
///
/// # Safety
/// Every resource in `resources` must remain live until the enclosing
/// `ResourceBarrier` call returns.
unsafe fn legacy_uav_barriers(resources: &[&ID3D12Resource]) -> Vec<D3D12_RESOURCE_BARRIER> {
    let mut seen: Vec<*mut std::ffi::c_void> = Vec::with_capacity(resources.len());
    let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(resources.len().max(1));
    for &res in resources {
        let raw = res.as_raw();
        if !seen.contains(&raw) {
            seen.push(raw);
            barriers.push(D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        // SAFETY: non-owning borrow inside `ManuallyDrop`; caller guarantees liveness.
                        pResource: unsafe { std::mem::transmute_copy(res) },
                    }),
                },
            });
        }
    }
    if barriers.is_empty() {
        barriers.push(D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        });
    }
    barriers
}

/// Whether immutable static BLASes (`!ALLOW_UPDATE` without a title-requested
/// `COMPACTED_SIZE` postbuild) automatically add `ALLOW_COMPACTION`, read back
/// their compacted size into `compact_rb`, and compact asynchronously on a
/// subsequent frame (`VICTORY_HW_RT_AUTO_COMPACT`, on unless `0`).
fn auto_compact_enabled() -> bool {
    compact_enabled() && crate::toggled!("VICTORY_HW_RT_AUTO_COMPACT")
}

/// Rate-limited warning when a BLAS geometry falls back to a 0-triangle
/// `inactive_triangle_geom` due to a missing shadow or misaligned VB/IB.
fn note_inactive_geom(reason: &'static str, dest_va: u64, buf_va: u64) {
    static INACTIVE_GEOMS: AtomicU64 = AtomicU64::new(0);
    let n = INACTIVE_GEOMS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 8 || n.is_power_of_two() {
        tracing::warn!(
            reason,
            count = n,
            dest = format_args!("{dest_va:#x}"),
            buf = format_args!("{buf_va:#x}"),
            "hwrt: emitting 0-triangle inactive_triangle_geom fallback"
        );
    }
}

/// Returns `true` iff `existing` still holds the exact `(req_seq, req_sub)`
/// compaction generation observed before acquiring `AsLease`. Prevents ABA
/// size-mismatch UB when another thread rebuilds `existing` in-place between
/// reading `compact_rb` and recording `CopyRaytracingAccelerationStructure`.
#[inline]
fn compact_gen_matches(existing: &HostAs, req_seq: u64, req_sub: u64) -> bool {
    existing.compact_seq.load(Ordering::Acquire) == req_seq
        && existing.compact_sub.load(Ordering::Acquire) == req_sub
}

/// Pure candidate selector for automatic static BLAS compaction when building a
/// BLAS at `console_va`. Skips `ALLOW_COMPACT` when `already_live` is true (a
/// non-update BLAS being rebuilt at an existing `console_va`, e.g. dynamic
/// wind-swaying props) so `drain_auto_compact` never strips `ALLOW_COMPACT` and
/// triggers endless `Staging` + `TableRing` + compaction churn on every frame.
fn should_auto_compact_new_blas(
    allow_update: bool,
    is_refit: bool,
    has_title_compact_pb: bool,
    auto_compact_on: bool,
    already_live: bool,
) -> bool {
    !already_live && should_auto_compact_blas(allow_update, is_refit, has_title_compact_pb, auto_compact_on)
}

/// Pure candidate selector for automatic static BLAS compaction.
fn should_auto_compact_blas(
    allow_update: bool,
    is_refit: bool,
    has_title_compact_pb: bool,
    auto_compact_on: bool,
) -> bool {
    auto_compact_on && !allow_update && !is_refit && !has_title_compact_pb
}

/// Maximum BLAS count and unique buffer count for exact per-buffer Enhanced
/// Barriers before falling back to a full-pipeline `D3D12_GLOBAL_BARRIER`.
/// Raised from `16 / 48` to `32 / 96` after Nsight Systems measured `15.9`
/// `BuildRaytracingAccelerationStructure`/f sitting right on the `16`-BLAS cliff.
const SCOPED_BLAS_MAX_BATCH: usize = 32;
const SCOPED_BLAS_MAX_BUFS: usize = 96;

/// Whether small dynamic BLAS refit/build batches (`<= 32` BLASes, single wave)
/// emit exact per-buffer Enhanced Barriers on their VB/IB/AS buffers instead of
/// a full-pipeline `D3D12_GLOBAL_BARRIER`, allowing Ada Lovelace SMs to overlap
/// unrelated pixel/lighting draws with BLAS refits (`VICTORY_HW_RT_SCOPED_BLAS_BARRIER`,
/// on unless `0`).
fn scoped_blas_barrier_enabled() -> bool {
    crate::toggled!("VICTORY_HW_RT_SCOPED_BLAS_BARRIER")
}

/// Pure gate deciding whether a single-wave BLAS batch should emit exact
/// per-buffer Enhanced Barriers instead of a global barrier.
fn should_use_scoped_blas_barriers(
    prepared_len: usize,
    total_bufs: usize,
    enabled: bool,
) -> bool {
    enabled
        && prepared_len > 0
        && prepared_len <= SCOPED_BLAS_MAX_BATCH
        && total_bufs > 0
        && total_bufs <= SCOPED_BLAS_MAX_BUFS
}

/// Pure VRAM pressure classifier for `HwRtManager::sweep`, unified with
/// [`crate::host::VramZone`] (absolute free-byte floors + `>=5%` hysteresis,
/// eliminating the `< 14 GiB` cliff).
fn hwrt_vram_pressured(video: Option<[u64; 4]>) -> bool {
    let Some([budget, used, ..]) = video else {
        return false;
    };
    if budget == 0 {
        return false;
    }
    crate::host::vram_zone_step(crate::host::current_vram_zone(), budget, used)
        != crate::host::VramZone::Green
}

/// Whether BLAS allocations <= [`BLAS_ARENA_MAX_ITEM`] (4 MiB) are suballocated
/// at 256-byte alignment from shared 16 MiB `DEFAULT` arena buffers instead of
/// issuing a dedicated 64 KiB+ `CreateCommittedResource` per BLAS
/// (on by default; set `VICTORY_HW_RT_ARENA=0` to force dedicated buffers).
fn blas_arena_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::toggled!("VICTORY_HW_RT_ARENA"))
}

/// Cached lock-free HWRT BVH/BLAS live bytes and AS count for the F3 HUD.
static HUD_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static HUD_LIVE_AS: AtomicU64 = AtomicU64::new(0);

/// Lock-free `(live_bvh_bytes, live_as_count)` for the F3 HUD.
pub(crate) fn hud_bytes() -> (u64, u64) {
    let live = HUD_LIVE_BYTES.load(Ordering::Relaxed);
    let pool = BVH_POOL_BYTES.load(Ordering::Relaxed);
    (live.saturating_add(pool), HUD_LIVE_AS.load(Ordering::Relaxed))
}

/// Stage sync mask for acceleration structure reads/writes.
/// `victory-shader` (`rayquery.rs`) only lowers `RayQuery` in compute shaders
/// (`HwStage::Cs`), so scoping shading sync to `COMPUTE_SHADING` (instead of
/// `ALL_SHADING`) satisfies the D3D12 Enhanced Barriers spec for both BLAS and
/// TLAS reads while allowing vertex/mesh/pixel rasterization to overlap BLAS
/// waves and TLAS builds.
const SYNC_AS_READ: D3D12_BARRIER_SYNC = D3D12_BARRIER_SYNC(
    D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE.0
        | D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE.0
        | D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO.0
        | D3D12_BARRIER_SYNC_RAYTRACING.0
        | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0,
);
const ACCESS_AS_RW: D3D12_BARRIER_ACCESS = D3D12_BARRIER_ACCESS(
    D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ.0
        | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0,
);

/// Builds a whole-buffer Enhanced Barrier descriptor borrowing `res` inside
/// `ManuallyDrop`.
///
/// # Safety
/// `res` must remain alive until the enclosing `ID3D12GraphicsCommandList7::Barrier`
/// call returns.
#[inline]
unsafe fn buf_barrier(
    res: &ID3D12Resource,
    sync_before: D3D12_BARRIER_SYNC,
    sync_after: D3D12_BARRIER_SYNC,
    access_before: D3D12_BARRIER_ACCESS,
    access_after: D3D12_BARRIER_ACCESS,
) -> D3D12_BUFFER_BARRIER {
    D3D12_BUFFER_BARRIER {
        SyncBefore: sync_before,
        SyncAfter: sync_after,
        AccessBefore: access_before,
        AccessAfter: access_after,
        // SAFETY: non-owning borrow inside `ManuallyDrop`; caller guarantees liveness.
        pResource: unsafe { std::mem::transmute_copy(res) },
        Offset: 0,
        Size: u64::MAX,
    }
}

/// Emits one Enhanced Buffer Barrier group on `list7`.
///
/// # Safety
/// `list7` must be open and every borrowed `pResource` in `barriers` must be live.
#[inline]
unsafe fn emit_buffer_barriers(
    list7: &ID3D12GraphicsCommandList7,
    barriers: &[D3D12_BUFFER_BARRIER],
) {
    if barriers.is_empty() {
        return;
    }
    // SAFETY: caller's invariants.
    unsafe {
        list7.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: barriers.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: barriers.as_ptr(),
            },
        }]);
    }
}

/// Emits one Enhanced Global Barrier group on `list7`.
///
/// # Safety
/// `list7` must be open.
#[inline]
unsafe fn emit_global_barrier(list7: &ID3D12GraphicsCommandList7, barrier: D3D12_GLOBAL_BARRIER) {
    // SAFETY: caller's invariants.
    unsafe {
        list7.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pGlobalBarriers: &barrier,
            },
        }]);
    }
}

/// Queries the host D3D12 device's DXR raytracing tier.
pub(crate) fn raytracing_tier(device: &ID3D12Device) -> D3D12_RAYTRACING_TIER {
    let mut opts5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: plain CheckFeatureSupport query for OPTIONS5.
    let ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut opts5).cast(),
            size_of_val(&opts5) as u32,
        )
    }
    .is_ok();
    if ok {
        opts5.RaytracingTier
    } else {
        D3D12_RAYTRACING_TIER_NOT_SUPPORTED
    }
}

/// Whether the host GPU supports DXR 1.1 (`RayQuery` + `ID3D12Device5` +
/// `ID3D12GraphicsCommandList4`).
pub(crate) fn supported(device: &ID3D12Device) -> bool {
    raytracing_tier(device).0 >= D3D12_RAYTRACING_TIER_1_1.0
        && device.cast::<ID3D12Device5>().is_ok()
}

fn software_adapter(desc: &windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1) -> bool {
    use windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_FLAG_SOFTWARE;
    // Match victory-shader's hardware selection, including the Basic Render
    // Driver when the default display adapter does not carry the flag.
    desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
        || (desc.VendorId, desc.DeviceId) == (0x1414, 0x8c)
}

fn hardware_rt_host() -> Result<&'static crate::host::Host, &'static str> {
    let host = host().ok_or("no D3D12 device")?;
    // Check the actual device, not the requested adapter or a CI environment
    // variable. Preserve the existing capability test if DXGI cannot name it.
    if host.adapter_desc().as_ref().is_some_and(software_adapter) {
        return Err("software DXGI adapter");
    }
    if !supported(&host.device) {
        return Err("host GPU lacks DXR 1.1");
    }
    Ok(host)
}

/// Whether hardware RT is both requested and active on the host GPU.
pub(crate) fn active() -> bool {
    requested() && manager().is_some()
}

mod abi;
pub use abi::{XboxBatchedBuildDesc2, XboxBuildDesc, XboxBuildInputs, XboxGeometryDesc, XboxPostbuildDesc, XboxPrebuildInfo};
pub(crate) use abi::{HwRtOp, OwnedBuild, OwnedGeometry, invalidate_readable_cache};
#[allow(unused_imports)]
use abi::*;
mod arena;
/// RAII guard captured by a TLAS `defer_host` closure: clears `alive` when
/// `HostList::reset()` drops `Deferred::copies` (strictly before the list's
/// scratch chunk holding `meta_addr` is recycled).
struct AwaitedGuard(Arc<AtomicBool>);

impl Drop for AwaitedGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Pending cross-list TLAS remap-table settlement entry: tracks a TLAS built
/// during `submit_seq` while one or more BLASes in `as_map` had not yet run
/// `publish_blas_batch`. When those BLASes publish later inside the same
/// pre-submit batch, `settle_awaited_tlases` refreshes `table_ring` and updates
/// the list's mapped `meta_addr` before `ExecuteCommandLists` fires.
struct AwaitedTlas {
    submit_seq: u64,
    meta_addr: usize,
    table_ring: Arc<TableRing>,
    awaited_vas: Vec<u64>,
    alive: Arc<AtomicBool>,
}

/// Pure helper returning sorted console VAs present in `rec_map` whose BLAS
/// build is not yet published in `sub_map` (either unsubmitted or pointing to a
/// newer recording-time `HostAs` instance).
fn collect_awaited_vas(
    rec_map: &BTreeMap<u64, Arc<HostAs>>,
    sub_map: &BTreeMap<u64, Arc<HostAs>>,
) -> Vec<u64> {
    let mut out = Vec::new();
    for (&va, rec_entry) in rec_map {
        if rec_entry.kind != AsKind::Blas || va == 0 {
            continue;
        }
        let missing_or_newer = !rec_entry.submitted.load(Ordering::Acquire)
            || !sub_map.get(&va).is_some_and(|s| Arc::ptr_eq(s, rec_entry));
        if missing_or_newer {
            out.push(va);
        }
    }
    out
}

/// Pure helper deciding whether `entry` is still eligible for same-submission
/// `awaited` patching when `published_vas` land on `current_sub`.
fn awaited_matches_publish(
    submit_seq: u64,
    current_sub: u64,
    alive: bool,
    awaited_vas: &mut Vec<u64>,
    published_vas: &[u64],
) -> (bool, bool) {
    if !alive || submit_seq != current_sub {
        return (false, false);
    }
    let before = awaited_vas.len();
    awaited_vas.retain(|va| !published_vas.contains(va));
    let matched = awaited_vas.len() < before;
    let keep = !awaited_vas.is_empty();
    (matched, keep)
}

/// Count of cross-list awaited TLAS remap tables patched once pending BLASes
/// published in the same submission batch.
static STATS_AWAITED_SETTLED: AtomicU64 = AtomicU64::new(0);

#[allow(unused_imports)]
use arena::*;
struct HwRtManager {
    device: ID3D12Device,
    device5: ID3D12Device5,
    /// Whether Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`) are
    /// enabled on `device`. When `true`, internal HWRT scratch/instance/stats/
    /// seen buffers start in `COMMON` and never mix legacy transitions with
    /// Enhanced `D3D12_BUFFER_BARRIER`s (`postbuild` stays legacy `UAV`).
    enhanced_barriers: bool,
    remap_root: ID3D12RootSignature,
    remap_pso: ID3D12PipelineState,
    init_queue: Mutex<InitQueue>,
    empty_tlas: Arc<HostAs>,
    /// Recording-time BLAS map (keyed by console VA). Used by worker threads to
    /// locate reuse/refit/copy candidates; not read by `publish_blas_table_locked`.
    as_map: RwLock<BTreeMap<u64, Arc<HostAs>>>,
    /// Submission-ordered BLAS map (keyed by console VA). Updated strictly inside
    /// submission `defer_host` steps (and title frees / idle sweeps) so a TLAS
    /// build's remap table never sees an unbuilt BLAS from a later frame.
    submitted_blas_map: RwLock<BTreeMap<u64, Arc<HostAs>>>,
    /// Host TLAS map (keyed by console VA). Kept separate from BLASes so
    /// graveyard maintenance touches only the handful of live TLASes.
    ///
    /// Lock order across HWRT maps: `as_map -> submitted_blas_map -> tlas_map ->
    /// pending_replaced_tlases -> HostAs::hold` and
    /// `submitted_blas_map -> blas_table -> table_ring.state -> table_delta`
    /// (never call `active_tlas_views()` or drop retiring `HostAs` arcs while
    /// holding any of these locks).
    tlas_map: RwLock<BTreeMap<u64, Arc<HostAs>>>,
    /// Weak handles to TLASes displaced or removed from `tlas_map` (recording-time
    /// replacement, TLAS copy overwrite, or title release) while still held by
    /// deferred command lists or the `host::retire` bury queue.
    pending_replaced_tlases: Mutex<Vec<Weak<HostAs>>>,
    /// Monotonically incremented whenever `submitted_blas_map` changes a
    /// `console_va -> host_va` mapping.
    as_map_version: AtomicU64,
    /// Submission-ordered sequence number for TLAS builds (`TlasHold::build_seq`).
    tlas_build_seq: AtomicU64,
    blas_table: Mutex<CachedBlasTable>,
    table_delta: Mutex<TableDelta>,
    /// Cached `(flags, bucket_num_descs) -> (ResultDataMaxSizeInBytes, ScratchDataSizeInBytes)`
    /// for TLAS builds, eliminating ~99.8% of per-TLAS `PrebuildInfo` COM calls.
    tlas_prebuild: Mutex<HashMap<(i32, u32), (u64, u64)>>,
    /// Cache of decoded Rockstar meshlet index buffers (`(ib_va, icount, vcount, flip)` -> UPLOAD buffer).
    /// Skinned dynamic BLAS updates reuse the same immutable meshlet IB every frame.
    decoded_ibs: RwLock<BTreeMap<(u64, u32, u32, bool), Arc<DecodedIb>>>,
    /// Cache of scanned `max_idx` for standard (non-meshlet) index buffers so
    /// per-frame dynamic BLAS updates skip `VirtualQuery` + linear CPU scans.
    validated_ibs: RwLock<BTreeMap<(u64, u32, i32), u32>>,
    pool: Mutex<ScratchPool>,
    /// Liveness sampling and fence-driven readbacks ([`HwRtManager::harvest`]).
    live: Mutex<Liveness>,
    /// The last full build (not an update) of every BLAS address, kept so a
    /// structure let go for being idle can be built again if a TLAS names it.
    recipes: Mutex<BTreeMap<u64, OwnedBuild>>,
    /// Monotonic slot allocator for `ScratchPool::compact_rb`.
    compact_next: AtomicU64,
    /// Immutable static BLASes built with automatic `ALLOW_COMPACTION` awaiting
    /// fence-completed `compact_rb` size readback and async `COPY_MODE_COMPACT`.
    auto_compact_queue: Mutex<std::collections::VecDeque<(u64, Weak<HostAs>)>>,
    /// Same-submission TLAS remap tables awaiting concurrent cross-list BLAS
    /// `publish_blas_batch` steps before `ExecuteCommandLists` fires.
    /// Never held simultaneously with any other HWRT lock.
    awaited_tlases: Mutex<Vec<AwaitedTlas>>,
}

// SAFETY: D3D12 devices, roots, PSOs and synchronized maps are free-threaded.
unsafe impl Send for HwRtManager {}
// SAFETY: as above.
unsafe impl Sync for HwRtManager {}

static STATS: [AtomicU64; 28] = [const { AtomicU64::new(0) }; 28];
// 0: blas_builds, 1: blas_refits, 2: tlas_builds, 3: rehydrates, 4: copies,
// 5: evictions, 6: tlas_hits, 7: tlas_misses, 8: decoded_quant24_vbs,
// 9: decoded_meshlet_ibs, 10: blas_update_fallbacks, 11: blas_waves,
// 12: blas_prep_us, 13: tlas_prep_us, 14: bytes let go with evictions,
// 15: title buffer releases that held something of ours, 16: BLAS let go for
// being idle, 17: built again from a kept build, 18: samples read, 19: sampled
// instances naming a structure we did not have, 20: table_ring_hits,
// 21: table_ring_uploads, 22: blas_pool_hits, 23: blas_pool_misses,
// 24: blas_compacted, 25: blas_compact_saved_bytes,
// 26: blas_arenas, 27: blas_arena_allocs

/// Per-window (5 s) microsecond accumulators for `hwrt perf` summaries:
/// 0: blas_prep_us, 1: q24_us, 2: mib_us, 3: vq_us, 4: table_us, 5: tlas_us.
static PERF_US: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// 6-bucket BLAS refit-fallback reason counters logged in `hwrt: built native DXR TLAS`:
/// 0: no_src, 1: not_submitted, 2: no_allow_update, 3: flags, 4: geom, 5: lease_or_alloc.
static REFIT_FB_REASONS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static PERF_LAST_MS: AtomicU64 = AtomicU64::new(0);
static LAST_REMAP_MISSED: AtomicU64 = AtomicU64::new(0);

struct PerfTimer(usize, std::time::Instant);

impl PerfTimer {
    #[inline]
    fn start(slot: usize) -> Self {
        Self(slot, std::time::Instant::now())
    }
}

impl Drop for PerfTimer {
    #[inline]
    fn drop(&mut self) {
        PERF_US[self.0].fetch_add(self.1.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// Creates a committed `DEFAULT`-heap GPU buffer for HWRT structures and
/// scratch pools. Uses `D3D12_HEAP_FLAG_NONE` (no per-buffer
/// `CREATE_NOT_RESIDENT + MakeResident + mapped()` Copy-queue flush) because
/// HWRT buffers are never placed into live bindless descriptor heaps ahead of
/// their first command list submission (matching dakisback2/VIctory-Nvidia-Linux 1583113).
fn create_default_buffer(
    device: &ID3D12Device,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
    label: impl FnOnce() -> String,
) -> windows::core::Result<ID3D12Resource> {
    let mut res: Option<ID3D12Resource> = None;
    let width = bytes.max(256).next_multiple_of(256);
    // SAFETY: plain committed default buffer creation.
    let created = unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            },
            state,
            None,
            &mut res,
        )
    };
    created.inspect_err(|_e| {
        #[cfg(feature = "diagnostics")]
        crate::host::wbi_probe_host_detail("hwrt_create_buf_err", || {
            format!("bytes={width} err={_e}")
        });
    })?;
    let res = res.ok_or_else(windows::core::Error::empty)?;
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    crate::residency::set_resource(device, &res, crate::residency::Priority::Critical);
    crate::hostmem::committed_sized(
        crate::hostmem::Pool::RayTracing,
        &heap_props,
        &res,
        width.max(1).next_multiple_of(64 << 10),
    );
    crate::host::name(&res, label);
    Ok(res)
}

/// A persistently mapped readback buffer of `bytes`, created in the copy-dest state.
fn create_readback(device: &ID3D12Device, bytes: u64) -> Option<(ID3D12Resource, *mut std::ffi::c_void)> {
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain readback buffer creation + persistent map.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_READBACK,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bytes,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut res,
            )
            .ok()?;
    }
    let rb = res?;
    let rb_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    crate::residency::set_resource(device, &rb, crate::residency::Priority::Low);
    crate::hostmem::committed_sized(
        crate::hostmem::Pool::ReadBack,
        &rb_props,
        &rb,
        bytes.max(1).next_multiple_of(64 << 10),
    );
    crate::host::name(&rb, || format!("hwrt sample readback {bytes}"));
    let mut ptr = std::ptr::null_mut();
    // SAFETY: valid readback buffer mapping.
    unsafe { rb.Map(0, None, Some(&mut ptr)) }.ok()?;
    (!ptr.is_null()).then_some((rb, ptr))
}

/// A transition barrier of all of `resource` (not held by the barrier).
fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed interface pointer, alive for the barrier's use.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

impl HwRtManager {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let device5: ID3D12Device5 = device.cast()?;
        let code = crate::host::compile(REMAP_HLSL, s!("remap"), s!("cs_5_1"))?;
        // SAFETY: compiled shader carries its own root signature.
        let (remap_root, remap_pso) = unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &code)?;
            let pso: ID3D12PipelineState =
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })?;
            (root, pso)
        };

        let mut opts12 = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: plain CheckFeatureSupport query for OPTIONS12.
        let enhanced_barriers = enhanced_barriers_asked()
            && unsafe {
                device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut opts12).cast(),
                    size_of_val(&opts12) as u32,
                )
            }
            .is_ok()
            && opts12.EnhancedBarriersSupported.as_bool();
        let buf_init_state = if enhanced_barriers {
            D3D12_RESOURCE_STATE_COMMON
        } else {
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        };

        // Build one valid 0-instance empty TLAS on our persistent COMPUTE queue
        // so unbound/missing TLAS slots cleanly miss every ray without page faulting.
        let mut init_queue = InitQueue::new(device, &device5)?;
        let empty_tlas = Self::build_empty_tlas(device, &device5, &mut init_queue)?;
        // `postbuild` stays legacy UAV (64 KiB = 4,096 × 16-byte batched slots).
        let postbuild = create_default_buffer(
            device,
            65536,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "hwrt postbuild".into(),
        )?;
        let compact_rb = create_readback(device, (COMPACT_SLOTS * size_of::<u64>()) as u64)
            .map(|(rb, ptr)| (rb, ptr.cast::<u64>() as *const u64));
        let stats = create_default_buffer(
            device,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            buf_init_state,
            || "hwrt stats".into(),
        )?;
        let stats_rb = {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: plain readback buffer creation + persistent map.
            let ok = unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_READBACK,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut res,
                )
            }
            .is_ok();
            if ok && let Some(rb) = res {
                crate::host::name(&rb, || "hwrt stats rb".into());
                let mut ptr = std::ptr::null_mut();
                // SAFETY: valid readback buffer mapping.
                if unsafe { rb.Map(0, None, Some(&mut ptr)) }.is_ok() && !ptr.is_null() {
                    Some((rb, ptr.cast::<u32>() as *const u32))
                } else {
                    None
                }
            } else {
                None
            }
        };

        tracing::info!(
            tier = raytracing_tier(device).0,
            enhanced_barriers,
            blas_arena = blas_arena_enabled(),
            idle_s = idle_ms() / 1000,
            empty_tlas = format_args!("{:#x}", empty_tlas.gpu_va),
            "hardware DXR 1.1 RT manager initialized (VICTORY_HW_RT=1)"
        );

        Ok(HwRtManager {
            device: device.clone(),
            device5,
            enhanced_barriers,
            remap_root,
            remap_pso,
            init_queue: Mutex::new(init_queue),
            empty_tlas,
            as_map: RwLock::new(BTreeMap::new()),
            submitted_blas_map: RwLock::new(BTreeMap::new()),
            tlas_map: RwLock::new(BTreeMap::new()),
            pending_replaced_tlases: Mutex::new(Vec::new()),
            as_map_version: AtomicU64::new(1),
            tlas_build_seq: AtomicU64::new(0),
            blas_table: Mutex::new(CachedBlasTable::default()),
            table_delta: Mutex::new(TableDelta {
                needs_full: true,
                pending: Vec::new(),
            }),
            tlas_prebuild: Mutex::new(HashMap::new()),
            decoded_ibs: RwLock::new(BTreeMap::new()),
            validated_ibs: RwLock::new(BTreeMap::new()),
            pool: Mutex::new(ScratchPool {
                scratch: None,
                instances: None,
                table_ring: None,
                postbuild,
                compact_rb,
                stats,
                stats_rb,
            }),
            live: Mutex::new(Liveness::default()),
            recipes: Mutex::new(BTreeMap::new()),
            compact_next: AtomicU64::new(0),
            auto_compact_queue: Mutex::new(std::collections::VecDeque::new()),
            awaited_tlases: Mutex::new(Vec::new()),
        })
    }

    #[inline]
    fn buf_init_state(&self) -> D3D12_RESOURCE_STATES {
        if self.enhanced_barriers {
            D3D12_RESOURCE_STATE_COMMON
        } else {
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
        }
    }

    #[inline]
    fn enhanced_list7(&self, list: &HostList) -> Option<ID3D12GraphicsCommandList7> {
        self.enhanced_barriers
            .then(|| list.list.cast::<ID3D12GraphicsCommandList7>().ok())
            .flatten()
    }

    fn build_empty_tlas(
        device: &ID3D12Device,
        device5: &ID3D12Device5,
        init_queue: &mut InitQueue,
    ) -> windows::core::Result<Arc<HostAs>> {
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 0,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs and out pointer.
        unsafe { device5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        let size = info.ResultDataMaxSizeInBytes.max(256);
        let buffer = create_default_buffer(
            device,
            size,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            || "hwrt empty tlas".into(),
        )?;
        // SAFETY: live resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        init_queue.init_empty_tlas(gpu_va)?;
        BVH_BYTES.fetch_add(size, Ordering::Relaxed);
        Ok(Arc::new(HostAs {
            kind: AsKind::Tlas,
            buffer,
            gpu_va,
            size,
            buf_range: (gpu_va, gpu_va.saturating_add(size)),
            allow_update: false,
            base_flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0,
            update_scratch: 0,
            geom_keys: Vec::new(),
            num_descs: 0,
            seen_ms: AtomicU64::new(now_ms()),
            hold: Mutex::new(TlasHold {
                build_seq: 0,
                referenced: Some(HashSet::new()),
                graveyard: HashMap::new(),
            }),
            console_va: 0,
            let_go: AtomicU8::new(0),
            traced_us: AtomicU64::new(0),
            submitted: AtomicBool::new(true),
            shared_copy: AtomicBool::new(false),
            recording_use: AtomicU32::new(0),
            compact_seq: AtomicU64::new(0),
            compact_sub: AtomicU64::new(0),
            arena_kind: ArenaKind::Staging,
            arena_slot: None,
        }))
    }

    fn ensure_scratch(&self, list: &HostList, bytes: u64) -> Option<ID3D12Resource> {
        let need = bytes.max(256).next_multiple_of(65536);
        {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref buf, cap)) = pool.scratch
                && cap >= need
            {
                list.keep(buf);
                return Some(buf.clone());
            }
        }
        let alloc = need.next_power_of_two().max(4 << 20);
        let buf = create_default_buffer(
            &self.device,
            alloc,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            self.buf_init_state(),
            || format!("hwrt scratch {alloc}"),
        )
        .ok()?;
        let (chosen, retired) = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref cur, cap)) = pool.scratch
                && cap >= alloc
            {
                (cur.clone(), Some(buf))
            } else {
                let old = pool.scratch.replace((buf.clone(), alloc)).map(|(o, _)| o);
                (buf, old)
            }
        };
        if let Some(old) = retired {
            retire_resource(old);
        }
        list.keep(&chosen);
        Some(chosen)
    }

    fn ensure_instances(&self, list: &HostList, bytes: u64) -> Option<ID3D12Resource> {
        let need = bytes.max(256).next_multiple_of(4096);
        {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref buf, cap)) = pool.instances
                && cap >= need
            {
                list.keep(buf);
                return Some(buf.clone());
            }
        }
        let alloc = need.next_power_of_two().max(256 << 10);
        let buf = create_default_buffer(
            &self.device,
            alloc,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            self.buf_init_state(),
            || format!("hwrt instances {alloc}"),
        )
        .ok()?;
        let (chosen, retired) = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ref cur, cap)) = pool.instances
                && cap >= alloc
            {
                (cur.clone(), Some(buf))
            } else {
                let old = pool.instances.replace((buf.clone(), alloc)).map(|(o, _)| o);
                (buf, old)
            }
        };
        if let Some(old) = retired {
            retire_resource(old);
        }
        list.keep(&chosen);
        Some(chosen)
    }

    /// Ensures the persistent [`TableRing`] upload buffer has at least
    /// `need_cap` entries per slot (`>= TABLE_RING_MIN_CAP`) and keeps it alive
    /// on `list`.
    fn ensure_table_ring(&self, list: &HostList, need_cap: u32) -> Option<Arc<TableRing>> {
        let want_cap = need_cap.max(TABLE_RING_MIN_CAP).next_power_of_two().min(1 << 20);
        {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref ring) = pool.table_ring
                && ring.slot_cap >= want_cap
            {
                list.keep(&ring.buffer);
                return Some(ring.clone());
            }
        }
        let total_bytes = u64::from(want_cap) * 16 * (TABLE_RING_SLOTS as u64);
        // Prefer device-local Resizable BAR (`GPU_UPLOAD`) so the TLAS remap shader
        // reads the BLAS hash table at GDDR6X speed (~165 GB/s random vs ~9 GB/s PCIe).
        let (buffer, ptr, gpu_va) = if let Some((buf, data)) =
            crate::host::host().and_then(|h| h.mapped_card_buffer_local(total_bytes, false))
        {
            crate::host::name(&buf, || format!("hwrt table ring BAR {want_cap}x{TABLE_RING_SLOTS}"));
            // SAFETY: live mapped `GPU_UPLOAD` buffer.
            let gpu_va = unsafe { buf.GetGPUVirtualAddress() };
            (buf, data.cast::<std::ffi::c_void>(), gpu_va)
        } else {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: plain committed UPLOAD buffer creation + persistent map fallback.
            let made = unsafe {
                self.device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_UPLOAD,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: total_bytes,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )
            };
            let buffer = made.ok().and(res)?;
            crate::host::name(&buffer, || format!("hwrt table ring {want_cap}x{TABLE_RING_SLOTS}"));
            let mut ptr = std::ptr::null_mut();
            // SAFETY: persistent CPU mapping of `total_bytes` write-combined upload memory.
            let gpu_va = unsafe {
                buffer.Map(0, None, Some(&mut ptr)).ok()?;
                if ptr.is_null() {
                    return None;
                }
                buffer.GetGPUVirtualAddress()
            };
            (buffer, ptr, gpu_va)
        };
        let ring = Arc::new(TableRing {
            buffer,
            gpu_va,
            ptr: ptr.cast::<[u64; 2]>(),
            slot_cap: want_cap,
            state: Mutex::new(RingState::default()),
        });
        let (chosen, retired) = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref cur) = pool.table_ring
                && cur.slot_cap >= want_cap
            {
                (cur.clone(), Some(ring))
            } else {
                let old = pool.table_ring.replace(ring.clone());
                (ring, old)
            }
        };
        if let Some(old) = retired {
            retire(old);
        }
        list.keep(&chosen.buffer);
        Some(chosen)
    }

    /// Cached monotonic TLAS prebuild sizing (`(result_bytes, scratch_bytes)`).
    /// Queries D3D12 only on bucket miss instead of every per-frame TLAS build.
    fn tlas_prebuild_info(
        &self,
        flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
        num_descs: u32,
    ) -> (u64, u64) {
        let bucket = tlas_prebuild_bucket(num_descs);
        let key = (flags.0, bucket);
        {
            let cache = self.tlas_prebuild.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&sizes) = cache.get(&key) {
                return sizes;
            }
        }
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: flags,
            NumDescs: bucket,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid inputs and out pointer (`InstanceDescs` is ignored by prebuild query).
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info);
        }
        let sizes = (info.ResultDataMaxSizeInBytes, info.ScratchDataSizeInBytes);
        let mut cache = self.tlas_prebuild.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(key, sizes);
        sizes
    }

    /// Chooses a power-of-two TLAS BLAS-remap hash table capacity with
    /// hysteresis so steady-state fluctuations around a power-of-2 boundary
    /// don't trigger redundant table rebuilds.
    fn tlas_table_cap(&self, approx_blas: usize) -> u32 {
        let cached_cap = self.blas_table.lock().unwrap_or_else(|e| e.into_inner()).cap;
        tlas_table_cap_for(approx_blas, cached_cap)
    }

    /// Allocates or reuses a BLAS `HostAs` buffer for `console_va` using
    /// zero-allocation [`geom_keys_match`] on the hot reuse path and [`BLAS_POOL`]
    /// power-of-2 VRAM reuse on allocation miss.
    #[allow(clippy::too_many_arguments)]
    fn alloc_or_reuse_blas_descs(
        &self,
        console_va: u64,
        size: u64,
        allow_update: bool,
        base_flags: i32,
        update_scratch: u64,
        geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC],
        force_new: bool,
    ) -> Option<AsLease> {
        let need = size.max(256).next_multiple_of(256);
        let num_descs = geoms.len() as u32;
        if !force_new {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&console_va)
                && existing.size >= need
                && existing.allow_update == allow_update
                && existing.base_flags == base_flags
                && existing.update_scratch == update_scratch
                && existing.num_descs == num_descs
                && geom_keys_match(&existing.geom_keys, geoms)
                && let Some(lease) = AsLease::try_acquire_exclusive(existing)
            {
                existing.compact_seq.store(0, Ordering::Release);
                existing.compact_sub.store(0, Ordering::Release);
                existing.stamp();
                return Some(lease);
            }
        }
        self.alloc_fresh_blas(
            console_va,
            need,
            allow_update,
            base_flags,
            update_scratch,
            geom_keys_from_descs(geoms),
            num_descs,
            false,
        )
    }

    /// Allocates or reuses a BLAS `HostAs` buffer for `console_va` under the
    /// exclusive `as_map` write lock so concurrent `VICTORY_THIN=1` translators
    /// never race on in-place reuse. Newly created buffers stay out of
    /// `submitted_blas_map` until [`Self::publish_blas_batch`] runs at submit.
    #[allow(clippy::too_many_arguments)]
    fn alloc_or_reuse_blas(
        &self,
        console_va: u64,
        size: u64,
        allow_update: bool,
        base_flags: i32,
        update_scratch: u64,
        geom_keys: Vec<GeomKey>,
        num_descs: u32,
        force_new: bool,
    ) -> Option<AsLease> {
        let need = size.max(256).next_multiple_of(256);
        if !force_new {
            let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&console_va)
                && existing.size >= need
                && existing.allow_update == allow_update
                && existing.base_flags == base_flags
                && existing.update_scratch == update_scratch
                && existing.num_descs == num_descs
                && existing.geom_keys == geom_keys
                && let Some(lease) = AsLease::try_acquire_exclusive(existing)
            {
                existing.compact_seq.store(0, Ordering::Release);
                existing.compact_sub.store(0, Ordering::Release);
                existing.stamp();
                return Some(lease);
            }
        }
        self.alloc_fresh_blas(
            console_va,
            need,
            allow_update,
            base_flags,
            update_scratch,
            geom_keys,
            num_descs,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn alloc_fresh_blas(
        &self,
        console_va: u64,
        need: u64,
        allow_update: bool,
        base_flags: i32,
        update_scratch: u64,
        geom_keys: Vec<GeomKey>,
        num_descs: u32,
        compact_dest: bool,
    ) -> Option<AsLease> {
        self.alloc_fresh_blas_inner(
            console_va,
            need,
            allow_update,
            base_flags,
            update_scratch,
            geom_keys,
            num_descs,
            compact_dest,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn alloc_fresh_blas_inner(
        &self,
        console_va: u64,
        need: u64,
        allow_update: bool,
        base_flags: i32,
        update_scratch: u64,
        geom_keys: Vec<GeomKey>,
        num_descs: u32,
        compact_dest: bool,
        register_as_map: bool,
    ) -> Option<AsLease> {
        let use_arena = blas_arena_enabled() && need <= BLAS_ARENA_MAX_ITEM;
        let alloc_size = if use_arena {
            blas_arena_size(need)
        } else {
            blas_alloc_size(need)
        };
        let arena_kind = if compact_dest {
            ArenaKind::Compact
        } else if allow_update {
            ArenaKind::Update
        } else {
            ArenaKind::Staging
        };
        let finished = crate::host::submissions().1;
        let (buffer, gpu_va, actual_size, buf_range, arena_slot) = if use_arena {
            let arena = BlasArena::arena_for(arena_kind);
            let (chunk_idx, offset, buffer, gpu_va, reused) =
                BlasArena::alloc(arena, &self.device, alloc_size, finished, 1)?;
            STATS[27].fetch_add(1, Ordering::Relaxed);
            if reused {
                STATS[22].fetch_add(1, Ordering::Relaxed);
            } else {
                STATS[23].fetch_add(1, Ordering::Relaxed);
            }
            let base = gpu_va.saturating_sub(offset);
            (
                buffer,
                gpu_va,
                alloc_size,
                (base, base.saturating_add(BLAS_ARENA_BYTES)),
                Some((chunk_idx, offset)),
            )
        } else {
            let pooled = if blas_poolable(alloc_size) {
                let pool = if compact_dest { &COMPACT_POOL } else { &BLAS_POOL };
                pool.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take(alloc_size, finished)
            } else {
                None
            };
            match pooled {
                Some((buffer, gpu_va, actual_size, _)) => {
                    STATS[22].fetch_add(1, Ordering::Relaxed);
                    (
                        buffer,
                        gpu_va,
                        actual_size,
                        (gpu_va, gpu_va.saturating_add(actual_size)),
                        None,
                    )
                }
                None => {
                    STATS[23].fetch_add(1, Ordering::Relaxed);
                    let buffer = create_default_buffer(
                        &self.device,
                        alloc_size,
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                        || format!("hwrt blas {console_va:#x} ({alloc_size}B)"),
                    )
                    .ok()?;
                    // SAFETY: live resource.
                    let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
                    (
                        buffer,
                        gpu_va,
                        alloc_size,
                        (gpu_va, gpu_va.saturating_add(alloc_size)),
                        None,
                    )
                }
            }
        };
        BVH_BYTES.fetch_add(actual_size, Ordering::Relaxed);
        let entry = Arc::new(HostAs {
            kind: AsKind::Blas,
            buffer,
            gpu_va,
            size: actual_size,
            buf_range,
            allow_update,
            base_flags,
            update_scratch,
            geom_keys,
            num_descs,
            seen_ms: AtomicU64::new(now_ms()),
            hold: Mutex::new(TlasHold::default()),
            console_va,
            let_go: AtomicU8::new(0),
            traced_us: AtomicU64::new(0),
            submitted: AtomicBool::new(false),
            shared_copy: AtomicBool::new(false),
            recording_use: AtomicU32::new(1),
            compact_seq: AtomicU64::new(0),
            compact_sub: AtomicU64::new(0),
            arena_kind,
            arena_slot,
        });
        if check_on() {
            check::reborn(gpu_va);
        }
        if register_as_map {
            let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            map.insert(console_va, entry.clone());
        }
        Some(AsLease(entry))
    }

    /// Allocates or reuses a TLAS `HostAs` buffer for `console_va` under the
    /// exclusive `tlas_map` write lock. Newly allocated TLAS buffers are
    /// pre-initialised as a valid 0-instance TLAS on the persistent `COMPUTE`
    /// init queue and sized to at least [`MIN_TLAS_BYTES`] (1 MiB) so runtime
    /// reallocations are rare and safe.
    /// Returns `(lease, is_new, replaced_old)`.
    fn alloc_or_reuse_tlas(
        &self,
        console_va: u64,
        size: u64,
        allow_update: bool,
        base_flags: i32,
        num_descs: u32,
    ) -> Option<(AsLease, bool, Option<Arc<HostAs>>)> {
        let need = size.max(256).next_multiple_of(256);
        {
            let map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&console_va)
                && existing.size >= need
                && !existing.shared_copy.load(Ordering::Acquire)
            {
                existing.stamp();
                return Some((AsLease::acquire(existing.clone()), false, None));
            }
        }
        let alloc_size = need.next_power_of_two().max(MIN_TLAS_BYTES);
        let buffer = create_default_buffer(
            &self.device,
            alloc_size,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            || format!("hwrt tlas {console_va:#x} ({alloc_size}B)"),
        )
        .ok()?;
        // SAFETY: live resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        // Pre-initialise with a valid 0-instance TLAS on the persistent COMPUTE
        // queue so any out-of-order trace before this list runs cleanly misses
        // instead of traversing garbage.
        if let Err(e) = self
            .init_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .init_empty_tlas(gpu_va)
        {
            tracing::warn!(error = %e, va = format_args!("{console_va:#x}"), "hwrt: empty TLAS pre-init failed");
        }
        BVH_BYTES.fetch_add(alloc_size, Ordering::Relaxed);
        let entry = Arc::new(HostAs {
            kind: AsKind::Tlas,
            buffer,
            gpu_va,
            size: alloc_size,
            buf_range: (gpu_va, gpu_va.saturating_add(alloc_size)),
            allow_update,
            base_flags,
            update_scratch: 0,
            geom_keys: Vec::new(),
            num_descs,
            seen_ms: AtomicU64::new(now_ms()),
            hold: Mutex::new(TlasHold::default()),
            console_va,
            let_go: AtomicU8::new(0),
            traced_us: AtomicU64::new(0),
            submitted: AtomicBool::new(true),
            shared_copy: AtomicBool::new(false),
            recording_use: AtomicU32::new(1),
            compact_seq: AtomicU64::new(0),
            compact_sub: AtomicU64::new(0),
            arena_kind: ArenaKind::Staging,
            arena_slot: None,
        });
        let replaced = {
            let mut map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            let prev = map.insert(console_va, entry.clone());
            TLAS_MAP_EPOCH.fetch_add(1, Ordering::Release);
            if let Some(ref old) = prev
                && !Arc::ptr_eq(old, &entry)
            {
                self.record_replaced_tlas_locked(old);
            }
            prev
        };
        Some((AsLease(entry), true, replaced))
    }

    /// Publishes a TLAS into `tlas_map` at submission time (strict host queue
    /// order) so out-of-order `VICTORY_THIN=1` recording never leaves an older
    /// TLAS active in `tlas_map` or live descriptor heaps.
    fn publish_tlas(
        &self,
        console_va: u64,
        entry: Arc<HostAs>,
        is_new_tlas: bool,
        replaced: Option<Arc<HostAs>>,
    ) {
        let (displaced, need_refresh) = {
            let mut map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            if map.get(&console_va).is_some_and(|cur| Arc::ptr_eq(cur, &entry)) {
                (None, is_new_tlas)
            } else {
                let prev = map.insert(console_va, entry.clone());
                TLAS_MAP_EPOCH.fetch_add(1, Ordering::Release);
                if let Some(ref old) = prev
                    && !Arc::ptr_eq(old, &entry)
                {
                    self.record_replaced_tlas_locked(old);
                }
                (prev, true)
            }
        };
        if let Some(old) = replaced {
            retire(old);
        }
        if let Some(old) = displaced
            && !Arc::ptr_eq(&old, &entry)
        {
            retire(old);
        }
        if need_refresh {
            crate::descriptor::refresh_tlas_views(console_va, entry.gpu_va, &entry.buffer);
        }
        #[cfg(feature = "diagnostics")]
        crate::host::wbi_probe_host_detail("hwrt_publish_tlas", || {
            format!("va={console_va:#x} host={:#x} refresh={need_refresh}", entry.gpu_va)
        });
    }

    /// Remembers a TLAS displaced or removed from `tlas_map` as a weak handle
    /// so BLAS evictions occurring while the old TLAS is still deferred or
    /// retiring in `host::retire` keep protecting its referenced BLASes.
    ///
    /// Caller holds `tlas_map` (write) and follows the `tlas_map ->
    /// pending_replaced_tlases` lock order.
    fn record_replaced_tlas_locked(&self, old: &Arc<HostAs>) {
        if old.kind != AsKind::Tlas {
            return;
        }
        let mut pending = self.pending_replaced_tlases.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|w| w.strong_count() > 0);
        let ptr = Arc::as_ptr(old);
        if !pending.iter().any(|w| std::ptr::eq(w.as_ptr(), ptr)) {
            pending.push(Arc::downgrade(old));
        }
    }

    /// Publishes a wave of BLAS builds into `submitted_blas_map` and syncs
    /// `as_map` at submission time (strict host queue order). Displaced BLASes
    /// are handed to live and still-retiring TLAS graveyards while
    /// Publishes auto-compacted BLAS replacements strictly when the console VA
    /// still points to `expected_old`, preventing a stale async compaction from
    /// ever overwriting a newer BLAS built by the title at the same address.
    fn publish_compacted_blas_batch(&self, entries: Vec<(u64, Arc<HostAs>, Arc<HostAs>)>) {
        if entries.is_empty() {
            return;
        }
        let mut displaced: Vec<Arc<HostAs>> = Vec::new();
        let mut held_tlases: Vec<Arc<HostAs>> = Vec::new();
        let mut changed = false;
        {
            let mut rec = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            let mut map = self.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner());
            for (console_va, expected_old, entry) in entries {
                if !map.get(&console_va).is_some_and(|cur| Arc::ptr_eq(cur, &expected_old)) {
                    continue;
                }
                entry.submitted.store(true, Ordering::Release);
                entry.stamp();
                if rec.get(&console_va).is_some_and(|cur| Arc::ptr_eq(cur, &expected_old)) {
                    rec.insert(console_va, entry.clone());
                }
                changed = true;
                let gpu_va = entry.gpu_va;
                let in_bounds = entry.gpu_va_in_bounds();
                if let Some(old) = map.insert(console_va, entry) {
                    old.let_go.store(check::REPLACED, Ordering::Relaxed);
                    displaced.push(old);
                }
                if in_bounds {
                    self.table_delta
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .note_insert(console_va, gpu_va);
                } else {
                    let mut outside = Outside::default();
                    let _ = outside.look(gpu_va, 1, (0, 0));
                    outside.say(map.len());
                }
            }
            if !displaced.is_empty() {
                held_tlases = self.hold_for_live_tlases_locked(&displaced);
            }
            if changed {
                self.as_map_version.fetch_add(1, Ordering::Release);
            }
        }
        drop(held_tlases);
        drop(displaced);
    }

    /// `submitted_blas_map` stays write-locked so no TLAS build/resolve can race
    /// across the replacement boundary.
    fn publish_blas_batch(&self, entries: Vec<(u64, Arc<HostAs>)>) {
        if entries.is_empty() {
            return;
        }
        let mut displaced: Vec<Arc<HostAs>> = Vec::new();
        let mut held_tlases: Vec<Arc<HostAs>> = Vec::new();
        let mut published_vas: Vec<u64> = Vec::with_capacity(entries.len());
        let mut changed = false;
        {
            let mut rec = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            let mut map = self.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner());
            for (console_va, entry) in entries {
                entry.submitted.store(true, Ordering::Release);
                entry.stamp();
                if !rec.get(&console_va).is_some_and(|cur| Arc::ptr_eq(cur, &entry))
                    && let Some(old_rec) = rec.insert(console_va, entry.clone())
                    && old_rec.submitted.load(Ordering::Acquire)
                    && !Arc::ptr_eq(&old_rec, &entry)
                {
                    old_rec.let_go.store(check::REPLACED, Ordering::Relaxed);
                    displaced.push(old_rec);
                }
                if map.get(&console_va).is_some_and(|cur| Arc::ptr_eq(cur, &entry)) {
                    published_vas.push(console_va);
                    continue;
                }
                changed = true;
                published_vas.push(console_va);
                let gpu_va = entry.gpu_va;
                let in_bounds = entry.gpu_va_in_bounds();
                if let Some(old) = map.insert(console_va, entry) {
                    old.let_go.store(check::REPLACED, Ordering::Relaxed);
                    displaced.push(old);
                }
                if in_bounds {
                    self.table_delta
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .note_insert(console_va, gpu_va);
                } else {
                    let mut outside = Outside::default();
                    let _ = outside.look(gpu_va, 1, (0, 0));
                    outside.say(map.len());
                }
            }
            if !displaced.is_empty() {
                held_tlases = self.hold_for_live_tlases_locked(&displaced);
            }
            if changed {
                self.as_map_version.fetch_add(1, Ordering::Release);
            }
        }
        #[cfg(feature = "diagnostics")]
        let displaced_n = displaced.len();
        // Drop upgraded TLASes and unreferenced BLASes only after releasing all HWRT locks.
        drop(held_tlases);
        drop(displaced);
        if !published_vas.is_empty() {
            self.settle_awaited_tlases(&published_vas);
        }
        #[cfg(feature = "diagnostics")]
        crate::host::wbi_probe_host_detail("hwrt_publish_blas", || {
            format!("changed={changed} displaced={displaced_n}")
        });
    }

    /// Patches any TLAS remap-table metadata queued earlier in the same
    /// pre-submit `Host::submit` batch whose `awaited_vas` just became
    /// submitted in `submitted_blas_map`.
    ///
    /// Lock discipline: never holds `awaited_tlases` while locking
    /// `submitted_blas_map` / `blas_table` / `table_ring.state`.
    fn settle_awaited_tlases(&self, published_vas: &[u64]) {
        let current_sub = crate::host::submissions().0;
        let to_patch: Vec<(usize, Arc<TableRing>, Arc<AtomicBool>)> = {
            let mut awaited = self.awaited_tlases.lock().unwrap_or_else(|e| e.into_inner());
            if awaited.is_empty() {
                return;
            }
            let mut matched_entries = Vec::new();
            let mut remaining = Vec::with_capacity(awaited.len());
            for mut entry in awaited.drain(..) {
                let alive = entry.alive.load(Ordering::Acquire);
                let (matched, keep) = awaited_matches_publish(
                    entry.submit_seq,
                    current_sub,
                    alive,
                    &mut entry.awaited_vas,
                    published_vas,
                );
                if matched {
                    matched_entries.push((
                        entry.meta_addr,
                        entry.table_ring.clone(),
                        entry.alive.clone(),
                    ));
                }
                if keep {
                    remaining.push(entry);
                }
            }
            *awaited = remaining;
            matched_entries
        };
        if to_patch.is_empty() {
            return;
        }
        let sub_map = self
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for (meta_addr, table_ring, alive) in to_patch {
            if !alive.load(Ordering::Acquire) || crate::host::submissions().0 != current_sub {
                continue;
            }
            let (slot_byte_off, table_mask) = self.publish_blas_table_locked(&sub_map, &table_ring);
            let packed = u64::from(slot_byte_off) | (u64::from(table_mask) << 32);
            // SAFETY: `alive` is still true (the owning `HostList` has not reset)
            // and `submissions().0 == current_sub` guarantees this runs inside the
            // same pre-submit `run_deferred` batch before `ExecuteCommandLists`.
            unsafe {
                (meta_addr as *mut u64).write(packed);
            }
            STATS_AWAITED_SETTLED.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Inserts `gone` BLASes into the graveyard of every TLAS in `tlases` and
    /// every still-alive replaced/freed TLAS in `pending_replaced_tlases` whose
    /// `g_seen` readback may still name it:
    /// - if the TLAS's `g_seen` readback has landed (`referenced = Some(set)`),
    ///   only BLASes actually present in `set` are kept (preventing slow or
    ///   non-rebuilt TLASes from accumulating unrelated evicted BLASes);
    /// - if the readback is still in flight (`referenced = None`), BLASes are
    ///   held provisionally and pruned as soon as the fence-driven readback lands.
    ///
    /// Returns upgraded strong `Arc<HostAs>` handles from `pending_replaced_tlases`
    /// so callers drop them after releasing all `HwRtManager` locks.
    ///
    /// Never calls `active_tlas_views()` under lock; follows lock order
    /// `submitted_blas_map` (optional) `-> tlas_map -> pending_replaced_tlases -> HostAs::hold`.
    fn hold_for_tlas_set_locked<'a>(
        &self,
        tlases: impl IntoIterator<Item = &'a Arc<HostAs>>,
        gone: &[Arc<HostAs>],
    ) -> Vec<Arc<HostAs>> {
        if gone.is_empty() {
            return Vec::new();
        }
        let blases: Vec<&Arc<HostAs>> = gone.iter().filter(|e| e.kind == AsKind::Blas).collect();
        if blases.is_empty() {
            return Vec::new();
        }
        let add_to = |t: &Arc<HostAs>| {
            let mut hold = t.hold.lock().unwrap_or_else(|e| e.into_inner());
            for &b in &blases {
                if hold.referenced.as_ref().is_none_or(|set| set.contains(&b.gpu_va)) {
                    hold.graveyard.entry(b.gpu_va).or_insert_with(|| b.clone());
                }
            }
        };
        for t in tlases {
            add_to(t);
        }
        let mut upgraded = Vec::new();
        {
            let mut pending = self.pending_replaced_tlases.lock().unwrap_or_else(|e| e.into_inner());
            pending.retain(|w| {
                if let Some(t) = w.upgrade() {
                    upgraded.push(t);
                    true
                } else {
                    false
                }
            });
        }
        for t in &upgraded {
            add_to(t);
        }
        upgraded
    }

    /// Acquires `tlas_map.read()` (caller already holds `submitted_blas_map` if
    /// needed) and forwards `gone` to [`Self::hold_for_tlas_set_locked`].
    fn hold_for_live_tlases_locked(&self, gone: &[Arc<HostAs>]) -> Vec<Arc<HostAs>> {
        if gone.is_empty() || !gone.iter().any(|e| e.kind == AsKind::Blas) {
            return Vec::new();
        }
        let map = self.tlas_map.read().unwrap_or_else(|e| e.into_inner());
        self.hold_for_tlas_set_locked(map.values(), gone)
    }

    /// Convenience wrapper for callers that already hold no HWRT map locks.
    fn hold_for_tlases(&self, gone: Vec<Arc<HostAs>>) {
        let held = self.hold_for_live_tlases_locked(&gone);
        drop(held);
        // Those no TLAS holds retire their buffers here.
        drop(gone);
    }

    /// Publishes the current `console_blas_va -> host_blas_va` linear-probing
    /// hash table from an already-locked `submitted_blas_map` into `ring` at
    /// submit time and returns `(slot_byte_offset, table_mask)`.
    ///
    /// Fast path (~85–95% of TLAS builds): when `as_map_version` is unchanged
    /// since the last publication into `ring`, pins the active ring slot until
    /// this submission completes and returns immediately with zero hash rebuild
    /// and zero 128–256 KiB WC `memcpy`.
    ///
    /// Slow path: applies incremental O(k) BLAS inserts/updates via `table_delta`
    /// without clearing or walking `submitted_blas_map`, falling back to a full
    /// rebuild only on evictions, capacity changes, or probe/load-factor overflow.
    ///
    /// Lock order: caller holds `submitted_blas_map.read()`; acquires
    /// `blas_table -> ring.state -> table_delta` (leaf).
    fn publish_blas_table_locked(
        &self,
        map: &BTreeMap<u64, Arc<HostAs>>,
        ring: &TableRing,
    ) -> (u32, u32) {
        let _table_timer = PerfTimer::start(4);
        let ver = self.as_map_version.load(Ordering::Acquire);
        let (started, finished) = crate::host::submissions();
        let mut cached = self.blas_table.lock().unwrap_or_else(|e| e.into_inner());
        let mut rstate = ring.state.lock().unwrap_or_else(|e| e.into_inner());

        if rstate.last_version == ver
            && rstate.last_cap > 0
            && cached.version == ver
            && cached.cap == rstate.last_cap
            && cached.entries.len() == rstate.last_cap as usize
        {
            let slot = rstate.last_slot;
            rstate.slot_done_sub[slot] = rstate.slot_done_sub[slot].max(started);
            STATS[20].fetch_add(1, Ordering::Relaxed);
            let byte_off = (slot as u32) * ring.slot_cap * 16;
            return (byte_off, rstate.last_cap - 1);
        }

        let cap = tlas_table_cap_for(map.len(), cached.cap).min(ring.slot_cap);
        if cached.version != ver || cached.cap != cap || cached.entries.len() != cap as usize {
            let (needs_full, pending) = self
                .table_delta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let incremental_ok = !needs_full
                && cached.version != 0
                && cached.cap == cap
                && cached.entries.len() == cap as usize
                && cached.apply_incremental(&pending);
            if !incremental_ok {
                cached.rebuild_full(map, cap);
            }
            cached.version = ver;
        }

        // Select the next GPU-completed ring slot (strictly disjoint from any
        // in-flight submission still reading an older version from `ring`).
        let mut chosen = None;
        for step in 1..=TABLE_RING_SLOTS {
            let s = (rstate.last_slot + step) % TABLE_RING_SLOTS;
            if rstate.slot_done_sub[s] <= finished {
                chosen = Some(s);
                break;
            }
        }
        let slot = chosen.unwrap_or_else(|| {
            static RING_FULL_WARN: AtomicU64 = AtomicU64::new(0);
            if RING_FULL_WARN.fetch_add(1, Ordering::Relaxed) < 4 {
                tracing::warn!(
                    started,
                    finished,
                    "hwrt: all {TABLE_RING_SLOTS} BLAS table ring slots still in flight; reusing oldest"
                );
            }
            (0..TABLE_RING_SLOTS)
                .min_by_key(|&s| rstate.slot_done_sub[s])
                .unwrap_or(0)
        });

        let dst_elem = slot * (ring.slot_cap as usize);
        // SAFETY: `ring.ptr` is persistently mapped for `TABLE_RING_SLOTS * ring.slot_cap`
        // `[u64; 2]` entries, `cap <= ring.slot_cap`, and `rstate` serializes writes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                cached.entries.as_ptr(),
                ring.ptr.add(dst_elem),
                cap as usize,
            );
        }
        rstate.last_slot = slot;
        rstate.last_version = ver;
        rstate.last_cap = cap;
        rstate.slot_done_sub[slot] = started;
        STATS[21].fetch_add(1, Ordering::Relaxed);

        let byte_off = (slot as u32) * ring.slot_cap * 16;
        (byte_off, cap - 1)
    }

    /// Keeps the full builds among `builds` ([`HwRtManager::recipes`]); an update
    /// into another address takes its source's.
    fn keep_recipes(&self, builds: &[OwnedBuild]) {
        if idle_ms() == 0 {
            return;
        }
        let need_prune = {
            let mut recipes = self.recipes.lock().unwrap_or_else(|e| e.into_inner());
            for b in builds {
                if b.dest_va == 0 || b.is_tlas || b.geometries.is_empty() {
                    continue;
                }
                // Xbox build flags carry the PC bits; 0x20 is PERFORM_UPDATE.
                if b.flags & 0x20 == 0 {
                    recipes.insert(
                        b.dest_va,
                        OwnedBuild {
                            source_va: 0,
                            postbuild: Vec::new(),
                            ..b.clone()
                        },
                    );
                } else if b.source_va != 0
                    && b.source_va != b.dest_va
                    && !recipes.contains_key(&b.dest_va)
                    && let Some(mut r) = recipes.get(&b.source_va).cloned()
                {
                    r.dest_va = b.dest_va;
                    recipes.insert(b.dest_va, r);
                }
            }
            recipes.len() > 400_000
        };
        // Builds of addresses long gone: dropped when they pile up (respecting
        // lock order: read `submitted_blas_map` before locking `recipes`).
        if need_prune {
            let live: HashSet<u64> = self
                .submitted_blas_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .copied()
                .collect();
            let mut recipes = self.recipes.lock().unwrap_or_else(|e| e.into_inner());
            recipes.retain(|va, _| live.contains(va));
        }
    }

    /// The buffer the remap shader writes each instance's console & host BLAS
    /// address to (kept on `list`), plus a fence-driven readback slot and its
    /// [`SlotToken`] so every non-empty TLAS build can prune its graveyard once
    /// the GPU copy completes (and stamp liveness every [`SAMPLE_EVERY_MS`]).
    fn sample_target(
        &self,
        list: &HostList,
        tlas: &Arc<HostAs>,
        tlas_va: u64,
        n: u32,
        now: u64,
    ) -> Option<(ID3D12Resource, Option<(ID3D12Resource, Arc<SlotToken>)>)> {
        // A console and a host address an instance.
        let bytes = u64::from(n) * 16;
        let mut lv = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let need = bytes.max(256);
        if lv.seen.as_ref().is_none_or(|(_, cap)| *cap < need) {
            let alloc = need.next_power_of_two().max(64 << 10);
            let buf = create_default_buffer(
                &self.device,
                alloc,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                self.buf_init_state(),
                || format!("hwrt seen {alloc}"),
            )
            .ok()?;
            if let Some((old, _)) = lv.seen.replace((buf, alloc)) {
                retire_resource(old);
            }
        }
        let seen = lv.seen.as_ref()?.0.clone();
        list.keep(&seen);
        if n == 0 {
            return Some((seen, None));
        }
        let stamp = if idle_ms() > 0 {
            match lv.sampled.iter_mut().find(|(va, _)| *va == tlas_va) {
                Some((_, last)) if now.saturating_sub(*last) < SAMPLE_EVERY_MS => false,
                Some((_, last)) => {
                    *last = now;
                    true
                }
                None => {
                    if lv.sampled.len() >= 64 {
                        lv.sampled.remove(0);
                    }
                    lv.sampled.push((tlas_va, now));
                    true
                }
            }
        } else {
            false
        };
        let most = if check_on() { check::SLOTS } else { SAMPLE_SLOTS };
        let slot = if let Some(i) = lv.slots.iter().position(|s| s.n == 0 && s.cap >= bytes) {
            Some(i)
        } else {
            let cap = bytes.next_power_of_two().max(64 << 10);
            let free_small = lv.slots.iter().position(|s| s.n == 0);
            if free_small.is_none() && lv.slots.len() >= most {
                None
            } else if let Some((rb, ptr)) = create_readback(&self.device, cap) {
                let slot = SeenSlot {
                    rb,
                    ptr: ptr.cast::<u64>() as *const u64,
                    cap,
                    n: 0,
                    recorded_ms: 0,
                    tlas_va: 0,
                    tlas: Weak::new(),
                    token: None,
                    stamp: false,
                };
                if let Some(i) = free_small {
                    let old = std::mem::replace(&mut lv.slots[i], slot);
                    retire_resource(old.rb);
                    Some(i)
                } else {
                    lv.slots.push(slot);
                    Some(lv.slots.len() - 1)
                }
            } else {
                None
            }
        };
        let Some(i) = slot else {
            if check_on() {
                check::unsampled();
            }
            return Some((seen, None));
        };
        let token = SlotToken::new();
        let s = &mut lv.slots[i];
        s.n = n;
        s.recorded_ms = now;
        s.tlas_va = tlas_va;
        s.tlas = Arc::downgrade(tlas);
        s.token = Some(token.clone());
        s.stamp = stamp;
        // Sentinel overwritten by the card's copy (no BLAS lives at u64::MAX).
        // SAFETY: persistently mapped readback buffer of `cap >= n * 16` bytes;
        // fence-guarded by `SlotToken::submission` so no prior copy is in flight.
        unsafe { (s.ptr as *mut u64).add(n as usize * 2 - 1).write_volatile(u64::MAX) };
        list.keep(&s.rb);
        Some((seen, Some((s.rb.clone(), token))))
    }

    /// Reads fence-completed TLAS instance readbacks:
    /// - prunes each TLAS's `TlasHold::graveyard` to the exact BLAS set its
    ///   latest build emitted (skipping allocation for fast per-frame TLASes
    ///   whose `build_seq` has already moved on);
    /// - when `idle_ms() > 0`, stamps liveness and returns kept builds of
    ///   idle-evicted BLASes named again so they can be rebuilt before the TLAS;
    /// - runs periodic [`HwRtManager::sweep`].
    fn harvest(&self, now: u64) -> Vec<OwnedBuild> {
        let (_, finished) = crate::host::submissions();
        let mut named: Vec<(u64, u64)> = Vec::new();
        // `VICTORY_HW_RT_CHECK`: each build's TLAS, when, and the host BLAS it named.
        let mut checked: Vec<(u64, u64, Vec<u64>)> = Vec::new();
        // Completed builds ready to populate `TlasHold::referenced` and prune `graveyard`.
        let mut pruned_holds: Vec<Arc<HostAs>> = Vec::new();
        let mut to_prune: Vec<(Weak<HostAs>, u64, Vec<u64>)> = Vec::new();
        {
            let mut lv = self.live.lock().unwrap_or_else(|e| e.into_inner());
            for slot in lv.slots.iter_mut() {
                if slot.n == 0 {
                    continue;
                }
                let sub = slot
                    .token
                    .as_ref()
                    .map_or(u64::MAX, |t| t.submission.load(Ordering::Acquire));
                if sub == 0 {
                    // Still recording / not yet submitted.
                    continue;
                }
                if sub == u64::MAX {
                    // Recording was abandoned without submitting: recycle slot.
                    slot.n = 0;
                    slot.token = None;
                    slot.tlas = Weak::new();
                    continue;
                }
                if finished < sub {
                    // GPU has not finished executing this submission yet.
                    continue;
                }
                let (build_seq, build_us) = slot
                    .token
                    .as_ref()
                    .map_or((0, 0), |t| {
                        (
                            t.build_seq.load(Ordering::Relaxed),
                            t.build_us.load(Ordering::Relaxed),
                        )
                    });
                // SAFETY: persistently mapped readback buffer of `cap >= n * 16`
                // bytes; `finished >= sub` guarantees the GPU copy has completed.
                let vas = unsafe { std::slice::from_raw_parts(slot.ptr, slot.n as usize * 2) };
                let landed = vas[vas.len() - 1] != u64::MAX;
                if landed {
                    let zero_host_vas = vas
                        .chunks_exact(2)
                        .filter(|pair| pair[0] != 0 && pair[1] == 0)
                        .count() as u64;
                    if zero_host_vas > 0 {
                        STATS[19].fetch_add(zero_host_vas, Ordering::Relaxed);
                        static ZERO_HOST_LOGGED: AtomicU64 = AtomicU64::new(0);
                        let n = ZERO_HOST_LOGGED.fetch_add(1, Ordering::Relaxed) + 1;
                        if n <= 4 || n.is_power_of_two() {
                            tracing::warn!(
                                tlas = format_args!("{:#x}", slot.tlas_va),
                                zero_host_vas,
                                inst_count = slot.n,
                                "hwrt harvest: remap_pso emitted zero host_va for non-zero console BLAS VA"
                            );
                        }
                    }
                    if slot.stamp {
                        named.extend(vas.chunks_exact(2).map(|pair| (pair[0], slot.recorded_ms)));
                        STATS[18].fetch_add(1, Ordering::Relaxed);
                    }
                    // Only collect host BLAS VAs when either `check_on()` wants
                    // them or the TLAS is still on this exact build_seq (avoids
                    // per-frame allocations for fast rebuilt TLASes).
                    let want_prune = slot.tlas.upgrade().is_some_and(|t| {
                        let h = t.hold.lock().unwrap_or_else(|e| e.into_inner());
                        h.build_seq == build_seq && h.referenced.is_none()
                    });
                    if want_prune || check_on() {
                        let host: Vec<u64> = vas
                            .chunks_exact(2)
                            .map(|pair| pair[1])
                            .filter(|&va| va != 0)
                            .collect();
                        if check_on() && build_us != 0 {
                            checked.push((slot.tlas_va, build_us, host.clone()));
                        }
                        if want_prune {
                            to_prune.push((slot.tlas.clone(), build_seq, host));
                        }
                    }
                } else if check_on() {
                    check::unsampled();
                }
                slot.n = 0;
                slot.token = None;
                slot.tlas = Weak::new();
            }
        }
        for (weak_tlas, build_seq, host) in to_prune {
            if let Some(tlas) = weak_tlas.upgrade() {
                let set: HashSet<u64> = host.into_iter().collect();
                let mut hold = tlas.hold.lock().unwrap_or_else(|e| e.into_inner());
                if hold.build_seq == build_seq {
                    let keep_len = hold.graveyard.len();
                    if keep_len > 0 {
                        let mut removed = Vec::new();
                        hold.graveyard.retain(|va, entry| {
                            if set.contains(va) {
                                true
                            } else {
                                removed.push(entry.clone());
                                false
                            }
                        });
                        pruned_holds.extend(removed);
                    }
                    hold.referenced = Some(set);
                }
            }
        }
        drop(pruned_holds);
        for (tlas, build_us, host) in checked {
            check::named(tlas, build_us, host);
        }
        let mut rebuild = Vec::new();
        if !named.is_empty() && idle_ms() > 0 {
            // One per address, its newest stamp.
            named.sort_unstable_by_key(|&(va, t)| (va, std::cmp::Reverse(t)));
            named.dedup_by_key(|e| e.0);
            let mut missing = Vec::new();
            let mut known = 0u64;
            {
                let map = self.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
                for &(va, t) in &named {
                    if va == 0 {
                        continue;
                    }
                    match map.get(&va) {
                        Some(e) => {
                            e.seen_ms.fetch_max(t, Ordering::Relaxed);
                            known += 1;
                        }
                        None => missing.push(va),
                    }
                }
            }
            STATS[19].fetch_add(missing.len() as u64, Ordering::Relaxed);
            if known > 0 {
                let mut lv = self.live.lock().unwrap_or_else(|e| e.into_inner());
                if lv.first_ok_ms == 0 {
                    lv.first_ok_ms = now;
                }
                lv.last_ok_ms = now;
            }
            if !missing.is_empty() {
                let recipes = self.recipes.lock().unwrap_or_else(|e| e.into_inner());
                rebuild.extend(
                    missing
                        .iter()
                        .filter_map(|va| recipes.get(va).cloned())
                        .take(REBUILDS_PER_HARVEST),
                );
            }
        }
        self.sweep(now);
        rebuild
    }

    /// At most once a second: lets go of BLAS idle for [`idle_ms`] (only while
    /// sampling works and has run that long), into the graveyard of every TLAS
    /// in use whose referenced set may include them; TLAS no longer in use
    /// ([`tlas_in_use`]) let their graveyard go even when `idle_ms() == 0`.
    fn sweep(&self, now: u64) {
        let idle = idle_ms();
        let explicit = idle_ms_explicit();
        let (first_ok_ms, last_ok_ms) = {
            let mut lv = self.live.lock().unwrap_or_else(|e| e.into_inner());
            if now.saturating_sub(lv.last_sweep_ms) < 1000 {
                return;
            }
            lv.last_sweep_ms = now;
            (lv.first_ok_ms, lv.last_ok_ms)
        };
        let video = crate::host::host().and_then(|h| h.video_memory());
        let vram_budget = video.map(|[budget, ..]| budget);
        let vram_pressured = hwrt_vram_pressured(video);
        // BLAS buffers live in GPU VRAM (`D3D12_HEAP_TYPE_DEFAULT`), not host
        // RAM: gate VRAM pool/BVH shrinkage on actual VRAM pressure or critical
        // OS commit exhaustion instead of soft physical-RAM pressure (which is
        // permanent on 32 GiB PCs even with 4+ GiB free VRAM and caused 1 GiB
        // BLAS eviction storms / 350-508 ms `blas_prep_ms` while driving).
        let commit_critical = crate::residency::critical_commit();
        let pressured = vram_pressured || commit_critical;
        let finished = crate::host::submissions().1;
        let max_spares = usize::from(!pressured);
        let mut trimmed = BlasArena::trim(&BLAS_ARENA, finished, max_spares);
        trimmed.extend(BlasArena::trim(&UPDATE_ARENA, finished, max_spares));
        trimmed.extend(BlasArena::trim(&COMPACT_ARENA, finished, max_spares));
        if pressured {
            let (keep_build, keep_compact) = if commit_critical {
                (12 << 20, 4 << 20)
            } else {
                (24 << 20, 8 << 20)
            };
            trimmed.extend(
                BLAS_POOL
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .trim_ready(finished, keep_build),
            );
            trimmed.extend(
                COMPACT_POOL
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .trim_ready(finished, keep_compact),
            );
        }
        if !trimmed.is_empty() {
            retire_resources(trimmed);
        }
        let bvh_bytes = BVH_BYTES.load(Ordering::Relaxed);
        let (effective_idle, target_bvh) =
            effective_bvh_idle_ms_for_budget(idle, explicit, pressured, bvh_bytes, vram_budget);
        let over_bvh_headroom = explicit || bvh_bytes > target_bvh;
        let may_evict = effective_idle > 0
            && first_ok_ms != 0
            && now.saturating_sub(first_ok_ms) >= effective_idle
            && now.saturating_sub(last_ok_ms) <= 3000
            && over_bvh_headroom;
        let cutoff = now.saturating_sub(effective_idle);
        let mut gone: Vec<Arc<HostAs>> = Vec::new();
        let mut stale: Vec<Arc<HostAs>> = Vec::new();
        let mut held_tlases: Vec<Arc<HostAs>> = Vec::new();
        let mut traced: Vec<(u64, u64)> = Vec::new();
        // Query active descriptor heaps BEFORE locking any HWRT maps to avoid lock inversion.
        let heap_tlases = crate::descriptor::active_tlas_views();
        {
            let mut rec = may_evict.then(|| self.as_map.write().unwrap_or_else(|e| e.into_inner()));
            let mut sub = may_evict.then(|| self.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()));
            let mut map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            let mut evict_tlases: Vec<u64> = Vec::new();
            let mut oldest_tlas_age = 0u64;
            for (&va, t) in map.iter() {
                if check_on() {
                    traced.push((t.console_va, t.traced_us.load(Ordering::Relaxed)));
                }
                if !tlas_in_use(t, now, &heap_tlases) {
                    evict_tlases.push(va);
                } else {
                    oldest_tlas_age =
                        oldest_tlas_age.max(now.saturating_sub(t.seen_ms.load(Ordering::Relaxed)));
                }
            }
            for va in evict_tlases {
                if let Some(t) = map.remove(&va) {
                    TLAS_MAP_EPOCH.fetch_add(1, Ordering::Release);
                    // Evict stale TLAS from `tlas_map` instead of draining its graveyard while keeping a dangling TLAS VA; keep the graveyard attached on `t` until `retire(stale)` finishes GPU retirement.
                    t.let_go.store(check::STALE, Ordering::Relaxed);
                    {
                        let hold = t.hold.lock().unwrap_or_else(|e| e.into_inner());
                        for e in hold.graveyard.values() {
                            e.let_go.store(check::STALE, Ordering::Relaxed);
                        }
                    }
                    stale.push(t);
                }
            }
            if let (Some(rec), Some(sub)) = (rec.as_mut(), sub.as_mut())
                && (explicit || oldest_tlas_age < effective_idle)
            {
                let mut to_reclaim = if explicit {
                    u64::MAX
                } else {
                    bvh_bytes.saturating_sub(target_bvh)
                };
                let mut cold: Vec<(u64, u64, u64)> = sub
                    .iter()
                    .filter_map(|(&va, e)| {
                        let last = e.seen_ms.load(Ordering::Relaxed);
                        (last < cutoff).then_some((last, va, e.size))
                    })
                    .collect();
                if !explicit {
                    cold.sort_unstable_by_key(|&(last, ..)| last);
                }
                for (_, va, sz) in cold {
                    if to_reclaim == 0 {
                        break;
                    }
                    if let Some(entry) = sub.remove(&va) {
                        if rec.get(&va).is_some_and(|r| Arc::ptr_eq(r, &entry)) {
                            rec.remove(&va);
                        }
                        entry.let_go.store(check::IDLE, Ordering::Relaxed);
                        to_reclaim = to_reclaim.saturating_sub(sz);
                        gone.push(entry);
                    }
                }
                if !gone.is_empty() {
                    self.table_delta
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .note_evict();
                    self.as_map_version.fetch_add(1, Ordering::Release);
                }
            }
            if !gone.is_empty() {
                held_tlases = self.hold_for_tlas_set_locked(map.values(), &gone);
            }
        }
        drop(held_tlases);
        // Bound & sweep cached dynamic meshlet UPLOAD IBs (each list that used
        // one holds it until it ran) and cap `validated_ibs`.
        const IB_IDLE_MS: u64 = 60_000;
        const IB_MAX_ENTRIES: usize = 4096;
        const IB_MAX_BYTES: u64 = 32 << 20;
        let ibs_gone: Vec<Arc<DecodedIb>> = {
            let mut dropped = Vec::new();
            let mut ibs = self.decoded_ibs.write().unwrap_or_else(|e| e.into_inner());
            let mut live_bytes = 0u64;
            let mut survivors: Vec<((u64, u32, u32, bool), u64, u64)> = Vec::new();
            let ib_cutoff = now.saturating_sub(if idle > 0 { idle.min(IB_IDLE_MS) } else { IB_IDLE_MS });
            let keys: Vec<_> = ibs.keys().copied().collect();
            for k in keys {
                let Some(entry) = ibs.get(&k) else { continue };
                let last = entry.used_ms.load(Ordering::Relaxed);
                if Arc::strong_count(entry) == 1 && last < ib_cutoff {
                    if let Some(old) = ibs.remove(&k) {
                        dropped.push(old);
                    }
                } else {
                    live_bytes = live_bytes.saturating_add(entry.bytes);
                    if Arc::strong_count(entry) == 1 {
                        survivors.push((k, last, entry.bytes));
                    }
                }
            }
            if ibs.len() > IB_MAX_ENTRIES || live_bytes > IB_MAX_BYTES {
                survivors.sort_unstable_by_key(|&(_, last, _)| last);
                for (k, _, bytes) in survivors {
                    if ibs.len() <= IB_MAX_ENTRIES && live_bytes <= IB_MAX_BYTES {
                        break;
                    }
                    if let Some(old) = ibs.remove(&k) {
                        live_bytes = live_bytes.saturating_sub(bytes);
                        dropped.push(old);
                    }
                }
            }
            dropped
        };
        drop(ibs_gone);
        const MAX_VALIDATED_IBS: usize = 8192;
        if self
            .validated_ibs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
            > MAX_VALIDATED_IBS
        {
            self.validated_ibs
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        if !gone.is_empty() {
            STATS[16].fetch_add(gone.len() as u64, Ordering::Relaxed);
            let mut seen = HashSet::with_capacity(gone.len());
            let bytes: u64 = gone
                .iter()
                .filter(|e| seen.insert(e.gpu_va))
                .map(|e| e.size)
                .sum();
            STATS[14].fetch_add(bytes, Ordering::Relaxed);
        }
        // Released BLASes retire their buffers when their last holder drops; evicted
        // stale TLASes (with their graveyards still attached) go through `retire()`
        // so in-flight GPU work finishes before any referenced BLAS is reclaimed.
        drop(gone);
        if !stale.is_empty() {
            retire(stale);
        }
        if check_on() {
            check::traced(&traced);
            check::summary_now_and_then();
        }
        self.report_perf(now);
    }

    /// Every 5 s: emits a single structured `hwrt perf` summary covering the
    /// last window's CPU preparation timings and current AS residency.
    fn report_perf(&self, now: u64) {
        let prev = PERF_LAST_MS.load(Ordering::Relaxed);
        if prev == 0 {
            let _ = PERF_LAST_MS.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
            return;
        }
        if now.saturating_sub(prev) < 5000 {
            return;
        }
        if PERF_LAST_MS
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let blas_prep_us = PERF_US[0].swap(0, Ordering::Relaxed);
        let q24_us = PERF_US[1].swap(0, Ordering::Relaxed);
        let mib_us = PERF_US[2].swap(0, Ordering::Relaxed);
        let vq_us = PERF_US[3].swap(0, Ordering::Relaxed);
        let table_us = PERF_US[4].swap(0, Ordering::Relaxed);
        let tlas_us = PERF_US[5].swap(0, Ordering::Relaxed);

        let (live_as, live_mb, graveyard_as, graveyard_mb) = {
            let blas_map = self.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
            let tlas_map = self.tlas_map.read().unwrap_or_else(|e| e.into_inner());
            let mut seen = HashSet::with_capacity(blas_map.len() + tlas_map.len());
            let mut bytes = 0u64;
            for entry in blas_map.values().chain(tlas_map.values()) {
                if seen.insert(entry.gpu_va) {
                    bytes += entry.size;
                }
            }
            let mut gy_seen = HashSet::new();
            let mut gy_bytes = 0u64;
            for t in tlas_map.values() {
                let hold = t.hold.lock().unwrap_or_else(|e| e.into_inner());
                for entry in hold.graveyard.values() {
                    if !seen.contains(&entry.gpu_va) && gy_seen.insert(entry.gpu_va) {
                        gy_bytes += entry.size;
                    }
                }
            }
            HUD_LIVE_BYTES.store(bytes.saturating_add(gy_bytes), Ordering::Relaxed);
            HUD_LIVE_AS.store((blas_map.len() + tlas_map.len()) as u64, Ordering::Relaxed);
            (
                blas_map.len() + tlas_map.len(),
                bytes >> 20,
                gy_seen.len(),
                gy_bytes >> 20,
            )
        };
        tracing::info!(
            target: "victory_gpu::hwrt",
            blas_prep_ms = format_args!("{:.1}", blas_prep_us as f64 / 1000.0),
            q24_ms = format_args!("{:.1}", q24_us as f64 / 1000.0),
            mib_ms = format_args!("{:.1}", mib_us as f64 / 1000.0),
            vq_ms = format_args!("{:.1}", vq_us as f64 / 1000.0),
            table_ms = format_args!("{:.1}", table_us as f64 / 1000.0),
            tlas_ms = format_args!("{:.1}", tlas_us as f64 / 1000.0),
            live_as,
            live_mb,
            bvh_pool_mb = BVH_POOL_BYTES.load(Ordering::Relaxed) >> 20,
            graveyard_as,
            graveyard_mb,
            tbl_hits = STATS[20].load(Ordering::Relaxed),
            tbl_ups = STATS[21].load(Ordering::Relaxed),
            blas_pool_hits = STATS[22].load(Ordering::Relaxed),
            blas_arenas = STATS[26].load(Ordering::Relaxed),
            remap_missed = LAST_REMAP_MISSED.load(Ordering::Relaxed),
            "hwrt perf"
        );
    }

    /// Looks up or decodes a Rockstar meshlet index buffer (`IndexFormat == 53`)
    /// into a cached host `UPLOAD` buffer (in system RAM under `no_upload_hvv`),
    /// avoiding repeated CPU decodes on per-frame skinned BLAS updates.
    fn cached_meshlet_ib(
        &self,
        list: &HostList,
        ib_va: u64,
        icount: u32,
        vertex_count: u32,
        flip_winding: bool,
    ) -> Option<(u64, u32)> {
        let key = (ib_va & !3, icount, vertex_count, flip_winding);
        {
            let cache = self.decoded_ibs.read().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(&key) {
                list.keep(&entry.buffer);
                entry.used_ms.fetch_max(now_ms(), Ordering::Relaxed);
                return Some((entry.gpu_va, entry.icount));
            }
        }
        let mut bytes = Vec::new();
        let (_, decoded_icount) =
            decode_rockstar_meshlet_ib(ib_va, icount, vertex_count, flip_winding, &mut bytes)?;
        let width = (bytes.len() as u64).max(256).next_multiple_of(256);
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: plain committed UPLOAD buffer creation + one-shot fill + Unmap.
        let entry = unsafe {
            self.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_UPLOAD,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: width,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )
                .ok()?;
            let buffer = res?;
            crate::host::name(&buffer, || format!("hwrt meshlet ib {ib_va:#x} ({width}B)"));
            let mut ptr = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut ptr)).ok()?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            buffer.Unmap(0, None);
            let gpu_va = buffer.GetGPUVirtualAddress();
            DECODED_IB_BYTES.fetch_add(width, Ordering::Relaxed);
            Arc::new(DecodedIb {
                buffer,
                gpu_va,
                icount: decoded_icount,
                bytes: width,
                used_ms: AtomicU64::new(now_ms()),
            })
        };
        list.keep(&entry.buffer);
        let ret = (entry.gpu_va, entry.icount);
        let mut cache = self.decoded_ibs.write().unwrap_or_else(|e| e.into_inner());
        cache.insert(key, entry);
        STATS[9].fetch_add(1, Ordering::Relaxed);
        Some(ret)
    }

    fn emit_blas_wave(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        wave: &mut Vec<ReadyBlas<'_>>,
        wave_scratch: u64,
    ) {
        if wave.is_empty() {
            return;
        }
        let Some(scratch) = self.ensure_scratch(list, wave_scratch) else {
            wave.clear();
            return;
        };
        // SAFETY: live scratch buffer kept on `list`.
        let scratch_base = unsafe { scratch.GetGPUVirtualAddress() };
        let _marker_blas = crate::host::markers::scoped_list(&list.list, "HWRT:BLAS");
        let cm_span = if crate::cardmeter::pipelines() {
            crate::cardmeter::begin_named(&list.list, "hwrt_blas")
        } else {
            crate::cardmeter::Span::NONE
        };
        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };

        let mut kept_bufs: Vec<*mut std::ffi::c_void> = Vec::with_capacity(8);
        for r in wave.iter() {
            let dest_raw = r.dest_as.buffer.as_raw();
            if !kept_bufs.contains(&dest_raw) {
                kept_bufs.push(dest_raw);
                list.keep(&r.dest_as.buffer);
            }
            if let Some(ref src) = r.src_as {
                let src_raw = src.buffer.as_raw();
                if !kept_bufs.contains(&src_raw) {
                    kept_bufs.push(src_raw);
                    list.keep(&src.buffer);
                }
            }
            let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                Flags: r.flags,
                NumDescs: r.geoms.len() as u32,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    pGeometryDescs: r.geoms.as_ptr(),
                },
            };

            #[cfg(feature = "diagnostics")]
            list.gpu_breadcrumb(
                if r.is_refit {
                    "hwrt_refit"
                } else if r.is_rehydrate {
                    "hwrt_rehyd"
                } else {
                    "hwrt_blas"
                },
                if r.is_refit {
                    "refit"
                } else if r.is_rehydrate {
                    "rehydrate"
                } else {
                    "blas"
                },
                [
                    r.geoms.len() as u32,
                    r.dest_va as u32,
                    (r.dest_va >> 32) as u32,
                ],
            );

            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| {
                format!(
                    "{} dest={:#x} src={:#x} g={}",
                    if r.is_refit {
                        "hwrt_refit"
                    } else if r.is_rehydrate {
                        "hwrt_rehyd"
                    } else {
                        "hwrt_blas"
                    },
                    r.dest_va,
                    r.source_gpu_va,
                    r.geoms.len()
                )
            });

            // SAFETY: open list, live resources kept on `list`, disjoint scratch slices.
            unsafe {
                list4.BuildRaytracingAccelerationStructure(
                    &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                        DestAccelerationStructureData: r.dest_as.gpu_va,
                        Inputs: inputs,
                        SourceAccelerationStructureData: r.source_gpu_va,
                        ScratchAccelerationStructureData: scratch_base + r.scratch_off,
                    },
                    None,
                );
            }
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
        }
        // Complete all concurrent BLAS builds/refits in this wave. Under Enhanced
        // Barriers, emit stage-scoped per-buffer barriers so graphics/pixel
        // pipelines keep running; otherwise emit one legacy UAV barrier.
        if let Some(list7) = self.enhanced_list7(list) {
            let mut barriers: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(8);
            let mut seen_dest: Vec<*mut std::ffi::c_void> = Vec::with_capacity(8);
            // SAFETY: `scratch` and every `r.dest_as.buffer` stay live through `emit_buffer_barriers`.
            unsafe {
                barriers.push(buf_barrier(
                    &scratch,
                    D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                    D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                ));
                for r in wave.iter() {
                    let raw = r.dest_as.buffer.as_raw();
                    if !seen_dest.contains(&raw) {
                        seen_dest.push(raw);
                        barriers.push(buf_barrier(
                            &r.dest_as.buffer,
                            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                            SYNC_AS_READ,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                        ));
                    }
                }
                emit_buffer_barriers(&list7, &barriers);
            }
        } else if scoped_rt_barriers_enabled() {
            let mut res: Vec<&ID3D12Resource> = Vec::with_capacity(wave.len() + 1);
            res.push(&scratch);
            for r in wave.iter() {
                res.push(&r.dest_as.buffer);
            }
            // SAFETY: open list; `scratch` and every `r.dest_as.buffer` stay live through `ResourceBarrier`.
            unsafe {
                let barriers = legacy_uav_barriers(&res);
                list4.ResourceBarrier(&barriers);
            }
        } else {
            // SAFETY: open list.
            unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        }
        crate::cardmeter::end(&list.list, cm_span);
        STATS[11].fetch_add(1, Ordering::Relaxed);

        const ALLOW_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
        const ALLOW_COMPACT: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
        const INTERNAL_COMPACT_PB: [(u64, u32); 1] = [(0, 0)];
        let auto_compact_on = auto_compact_enabled();
        let mut builds = 0u64;
        let mut refits = 0u64;
        let mut fallbacks = 0u64;
        let mut pb_items: Vec<(u64, Option<Arc<HostAs>>, &[(u64, u32)])> = Vec::new();
        let mut published: Vec<(u64, Arc<HostAs>)> = Vec::with_capacity(wave.len());
        let mut auto_compact_new: Vec<(u64, Weak<HostAs>)> = Vec::new();
        for r in wave.drain(..) {
            if !r.postbuild.is_empty() {
                pb_items.push((r.dest_as.gpu_va, Some(r.dest_as.0.clone()), r.postbuild));
            }
            let has_title_compact_pb = r.postbuild.iter().any(|&(_, kind)| kind == 0);
            let allow_update = (r.dest_as.base_flags & ALLOW_UPDATE) != 0;
            let allow_compact = (r.dest_as.base_flags & ALLOW_COMPACT) != 0;
            if allow_compact
                && should_auto_compact_blas(allow_update, r.is_refit, has_title_compact_pb, auto_compact_on)
            {
                pb_items.push((r.dest_as.gpu_va, Some(r.dest_as.0.clone()), &INTERNAL_COMPACT_PB[..]));
                auto_compact_new.push((r.dest_va, Arc::downgrade(&r.dest_as.0)));
            }
            published.push((r.dest_va, r.dest_as.0.clone()));
            if r.is_refit {
                refits += 1;
            } else if r.was_update_req {
                fallbacks += 1;
            } else {
                builds += 1;
            }
        }
        if !pb_items.is_empty() {
            self.emit_postbuild_batch(list, list4, &pb_items);
        }
        if !auto_compact_new.is_empty() {
            let mut q = self.auto_compact_queue.lock().unwrap_or_else(|e| e.into_inner());
            const MAX_AUTO_COMPACT_QUEUE: usize = COMPACT_SLOTS;
            for item in auto_compact_new {
                if q.len() >= MAX_AUTO_COMPACT_QUEUE {
                    q.pop_front();
                }
                q.push_back(item);
            }
        }
        if !published.is_empty() {
            list.defer_host(move || {
                if let Some(mgr) = manager() {
                    mgr.publish_blas_batch(published.clone());
                }
            });
        }
        if builds > 0 {
            STATS[0].fetch_add(builds, Ordering::Relaxed);
        }
        if refits > 0 {
            STATS[1].fetch_add(refits, Ordering::Relaxed);
        }
        if fallbacks > 0 {
            STATS[10].fetch_add(fallbacks, Ordering::Relaxed);
        }
    }

    fn flush_blas_batch(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        stage: &mut Vec<u8>,
        prepared: &mut Vec<PreparedBlas<'_>>,
        input_bufs: &mut Vec<ID3D12Resource>,
        inputs_overflowed: &mut bool,
    ) {
        if prepared.is_empty() {
            stage.clear();
            input_bufs.clear();
            *inputs_overflowed = false;
            return;
        }
        let stage_base = if !stage.is_empty() {
            let bytes = std::mem::take(stage);
            // Round to power-of-two buckets (>= 64 KiB) so `HostList::plane_upload`
            // reuses `SPARE` chunks instead of churning odd-sized upload buffers.
            let alloc = (bytes.len() as u64).max(64 << 10).next_power_of_two();
            let Some(buf) = list.plane_upload(alloc, (0, 0), move |dst| {
                // SAFETY: `plane_upload` allocated `alloc >= bytes.len()` writable bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, bytes.len());
                }
            }) else {
                prepared.clear();
                input_bufs.clear();
                return;
            };
            list.keep(&buf);
            // SAFETY: live upload buffer kept on `list`.
            unsafe { buf.GetGPUVirtualAddress() }
        } else {
            0
        };

        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        let prepared_total = prepared.len();
        let scoped_on = scoped_blas_barrier_enabled();
        let mut pre_barrier_emitted = false;
        let mut emit_pre_barrier = |is_single_wave: bool, wave: &[ReadyBlas<'_>]| {
            if pre_barrier_emitted || wave.is_empty() {
                return;
            }
            pre_barrier_emitted = true;
            // Ensure prior skinning/compute/copy writes to VBs/IBs and prior BLAS
            // builds are visible to this batch.
            if let Some(list7) = self.enhanced_list7(list) {
                let mut as_bufs: Vec<ID3D12Resource> = Vec::new();
                if is_single_wave && prepared_total <= SCOPED_BLAS_MAX_BATCH && scoped_on {
                    for r in wave {
                        let d_raw = r.dest_as.buffer.as_raw();
                        if !as_bufs.iter().any(|b| b.as_raw() == d_raw) {
                            as_bufs.push(r.dest_as.buffer.clone());
                        }
                        if let Some(ref src) = r.src_as {
                            let s_raw = src.buffer.as_raw();
                            if !as_bufs.iter().any(|b| b.as_raw() == s_raw) {
                                as_bufs.push(src.buffer.clone());
                            }
                        }
                    }
                }
                if !*inputs_overflowed
                    && is_single_wave
                    && should_use_scoped_blas_barriers(
                        prepared_total,
                        input_bufs.len() + as_bufs.len(),
                        scoped_on,
                    )
                {
                    // Exact per-buffer barriers for small single-wave dynamic refits:
                    // preserves every Sync/Access bit on the exact VB/IB/AS buffers
                    // while allowing unrelated pixel/lighting draws to overlap on Ada SMs.
                    // SAFETY: all `input_bufs` and `as_bufs` are live and kept on `list`.
                    let shading = if list.is_compute {
                        D3D12_BARRIER_SYNC_COMPUTE_SHADING
                    } else {
                        D3D12_BARRIER_SYNC_ALL_SHADING
                    };
                    unsafe {
                        let mut barriers: Vec<D3D12_BUFFER_BARRIER> =
                            Vec::with_capacity(input_bufs.len() + as_bufs.len());
                        for buf in input_bufs.iter() {
                            barriers.push(buf_barrier(
                                buf,
                                shading | D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                                D3D12_BARRIER_ACCESS_COMMON,
                                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                            ));
                        }
                        for buf in &as_bufs {
                            barriers.push(buf_barrier(
                                buf,
                                SYNC_AS_READ,
                                D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                                D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                                ACCESS_AS_RW,
                            ));
                        }
                        emit_buffer_barriers(&list7, &barriers);
                    }
                } else {
                    // Stage-scoped global barrier: sync prior shading/copy/AS writes
                    // only into `BUILD_RAYTRACING_ACCELERATION_STRUCTURE` without
                    // stalling graphics/pixel pipelines.
                    let shading = if list.is_compute {
                        D3D12_BARRIER_SYNC_COMPUTE_SHADING
                    } else {
                        D3D12_BARRIER_SYNC_ALL_SHADING
                    };
                    // SAFETY: open list.
                    unsafe {
                        emit_global_barrier(
                            &list7,
                            D3D12_GLOBAL_BARRIER {
                                SyncBefore: shading
                                    | D3D12_BARRIER_SYNC_COPY
                                    | D3D12_BARRIER_SYNC_RAYTRACING
                                    | D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE
                                    | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                                SyncAfter: D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                                AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                                    | D3D12_BARRIER_ACCESS_COPY_DEST
                                    | ACCESS_AS_RW,
                                AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE
                                    | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                                    | ACCESS_AS_RW,
                            },
                        );
                    }
                }
            } else if scoped_rt_barriers_enabled() && !*inputs_overflowed && is_single_wave {
                let mut res: Vec<&ID3D12Resource> =
                    Vec::with_capacity(input_bufs.len() + wave.len() * 2);
                for b in input_bufs.iter() {
                    res.push(b);
                }
                for r in wave {
                    res.push(&r.dest_as.buffer);
                    if let Some(ref src) = r.src_as {
                        res.push(&src.buffer);
                    }
                }
                // SAFETY: open list; `input_bufs` and every `wave` AS buffer are live and kept on `list`.
                unsafe {
                    let barriers = legacy_uav_barriers(&res);
                    list4.ResourceBarrier(&barriers);
                }
            } else {
                // SAFETY: open list.
                unsafe { list4.ResourceBarrier(std::slice::from_ref(&uav_barrier)) };
            }
        };

        const ALLOW_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
        const ALLOW_COMPACT: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
        const PERFORM_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
        // Cap per-wave scratch at 32 MiB so huge static rehydrate bursts stay
        // VRAM-friendly while per-frame dynamic refit batches run in 1 wave.
        const MAX_WAVE_SCRATCH: u64 = 32 << 20;

        let refit_on = blas_refit_enabled();
        let mut wave: Vec<ReadyBlas<'_>> = Vec::with_capacity(prepared.len());
        let mut wave_scratch = 0u64;
        let mut built_in_batch: HashSet<u64> = HashSet::new();

        for pb in prepared.drain(..) {
            let mut host_geoms = pb.geoms;
            if stage_base != 0 {
                for (gi, kind) in pb.patches {
                    // SAFETY: patched entries are always `TRIANGLES` descriptors.
                    let tri = unsafe { &mut host_geoms[gi].Anonymous.Triangles };
                    match kind {
                        1 => tri.VertexBuffer.StartAddress += stage_base,
                        2 => tri.IndexBuffer += stage_base,
                        3 => tri.Transform3x4 += stage_base,
                        _ => {}
                    }
                }
            }
            // If the title requested PERFORM_UPDATE, ensure ALLOW_UPDATE is set
            // Compute canonical non-PERFORM_UPDATE base flags for this build/refit
            // so even a first-time fallback rebuild is refittable on subsequent frames.
            let mut cur_base_flags = blas_base_flags(pb.flags, pb.was_update_req);

            // Attempt a spec-compliant DXR 1.1 BLAS PERFORM_UPDATE refit when
            // source exists (and is already submitted or built earlier in this
            // batch), has ALLOW_UPDATE, identical base flags, and exact geometry
            // topology parity (zero-allocation check, no PrebuildInfo COM call).
            let refit_match: Option<(Arc<HostAs>, AsLease, i32, u64)> = if pb.was_update_req
                && refit_on
                && pb.source_va != 0
            {
                enum RefitPlan {
                    Ready(Arc<HostAs>, AsLease, i32, u64),
                    AllocDest(Arc<HostAs>),
                    None,
                }
                let plan = {
                    let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
                    match map.get(&pb.source_va) {
                        None => {
                            REFIT_FB_REASONS[0].fetch_add(1, Ordering::Relaxed);
                            RefitPlan::None
                        }
                        Some(src_entry) if src_entry.kind != AsKind::Blas => {
                            REFIT_FB_REASONS[0].fetch_add(1, Ordering::Relaxed);
                            RefitPlan::None
                        }
                        Some(src_entry)
                            if !(src_entry.submitted.load(Ordering::Acquire)
                                || built_in_batch.contains(&pb.source_va)) =>
                        {
                            REFIT_FB_REASONS[1].fetch_add(1, Ordering::Relaxed);
                            RefitPlan::None
                        }
                        Some(src_entry) if !src_entry.allow_update || src_entry.update_scratch == 0 => {
                            REFIT_FB_REASONS[2].fetch_add(1, Ordering::Relaxed);
                            RefitPlan::None
                        }
                        Some(src_entry)
                            if !blas_refit_flags_match(cur_base_flags, src_entry.base_flags) =>
                        {
                            REFIT_FB_REASONS[3].fetch_add(1, Ordering::Relaxed);
                            RefitPlan::None
                        }
                        Some(src_entry) if !geom_keys_match(&src_entry.geom_keys, &host_geoms) => {
                            REFIT_FB_REASONS[4].fetch_add(1, Ordering::Relaxed);
                            RefitPlan::None
                        }
                        Some(src_entry) => {
                            let uf = src_entry.base_flags | PERFORM_UPDATE;
                            let us = src_entry.update_scratch;
                            // If this dynamic BLAS lives in a sparse draining `UPDATE_ARENA`
                            // chunk, force an out-of-place DXR 1.1 refit into a fuller
                            // non-draining chunk at zero extra GPU cost.
                            let src_draining = src_entry.arena_kind == ArenaKind::Update
                                && src_entry
                                    .arena_slot
                                    .is_some_and(|(c, _)| c == UPDATE_DRAIN_CHUNK.load(Ordering::Relaxed));
                            if pb.dest_va == pb.source_va
                                && !src_draining
                                && let Some(lease) = AsLease::try_acquire_exclusive(src_entry)
                            {
                                RefitPlan::Ready(src_entry.clone(), lease, uf, us)
                            } else if let Some(dst_entry) = map.get(&pb.dest_va)
                                && dst_entry.kind == AsKind::Blas
                                && dst_entry.gpu_va != src_entry.gpu_va
                                && dst_entry.size >= src_entry.size
                                && dst_entry.allow_update == src_entry.allow_update
                                && dst_entry.base_flags == src_entry.base_flags
                                && dst_entry.update_scratch == src_entry.update_scratch
                                && dst_entry.geom_keys == src_entry.geom_keys
                                && let Some(lease) = AsLease::try_acquire_exclusive(dst_entry)
                            {
                                RefitPlan::Ready(src_entry.clone(), lease, uf, us)
                            } else {
                                RefitPlan::AllocDest(src_entry.clone())
                            }
                        }
                    }
                };
                match plan {
                    RefitPlan::Ready(src_as, dest_as, uf, us) => Some((src_as, dest_as, uf, us)),
                    RefitPlan::AllocDest(src_as) => {
                        let allocated = self
                            .alloc_or_reuse_blas(
                                pb.dest_va,
                                src_as.size,
                                src_as.allow_update,
                                src_as.base_flags,
                                src_as.update_scratch,
                                src_as.geom_keys.clone(),
                                src_as.num_descs,
                                true,
                            )
                            .map(|dest_as| {
                                let uf = src_as.base_flags | PERFORM_UPDATE;
                                let us = src_as.update_scratch;
                                (src_as, dest_as, uf, us)
                            });
                        if allocated.is_none() {
                            REFIT_FB_REASONS[5].fetch_add(1, Ordering::Relaxed);
                        }
                        allocated
                    }
                    RefitPlan::None => None,
                }
            } else {
                if pb.was_update_req && refit_on && pb.source_va == 0 {
                    REFIT_FB_REASONS[0].fetch_add(1, Ordering::Relaxed);
                }
                None
            };

            let (ready_flags, dest_as, src_as, source_gpu_va, scratch_need, is_refit) =
                if let Some((src_as, dest_as, update_flags, update_scratch)) = refit_match {
                    let src_va = src_as.gpu_va;
                    (
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(update_flags),
                        dest_as,
                        Some(src_as),
                        src_va,
                        update_scratch,
                        true,
                    )
                } else {
                    let allow_update = (cur_base_flags & ALLOW_UPDATE) != 0;
                    let has_title_compact_pb = pb.postbuild.iter().any(|&(_, kind)| kind == 0);
                    let already_live = self
                        .as_map
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains_key(&pb.dest_va);
                    if should_auto_compact_new_blas(
                        allow_update,
                        false,
                        has_title_compact_pb,
                        auto_compact_enabled(),
                        already_live,
                    ) {
                        cur_base_flags |= ALLOW_COMPACT;
                    }
                    let build_flags =
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(cur_base_flags);
                    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                        Flags: build_flags,
                        NumDescs: host_geoms.len() as u32,
                        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                            pGeometryDescs: host_geoms.as_ptr(),
                        },
                    };
                    let mut info =
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
                    // SAFETY: valid inputs and out pointer.
                    unsafe {
                        self.device5
                            .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info)
                    };
                    let update_scratch = if allow_update {
                        info.UpdateScratchDataSizeInBytes
                    } else {
                        0
                    };
                    let Some(dest_as) = self.alloc_or_reuse_blas_descs(
                        pb.dest_va,
                        info.ResultDataMaxSizeInBytes,
                        allow_update,
                        cur_base_flags,
                        update_scratch,
                        &host_geoms,
                        false,
                    ) else {
                        continue;
                    };
                    (
                        build_flags,
                        dest_as,
                        None,
                        0,
                        info.ScratchDataSizeInBytes,
                        false,
                    )
                };

            // Built or refitted by the title: in use.
            dest_as.stamp();
            built_in_batch.insert(pb.dest_va);
            let need_aligned = scratch_need.max(256).next_multiple_of(256);
            let dest_gpu = dest_as.gpu_va;
            let hazard = wave.iter().any(|w| {
                w.dest_as.gpu_va == dest_gpu
                    || (source_gpu_va != 0 && w.dest_as.gpu_va == source_gpu_va)
                    || (w.source_gpu_va != 0 && w.source_gpu_va == dest_gpu)
            });
            if !wave.is_empty() && (hazard || wave_scratch + need_aligned > MAX_WAVE_SCRATCH) {
                emit_pre_barrier(false, &wave);
                self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
                wave_scratch = 0;
            }
            let scratch_off = wave_scratch;
            wave_scratch += need_aligned;
            wave.push(ReadyBlas {
                dest_va: pb.dest_va,
                #[cfg(feature = "diagnostics")]
                is_rehydrate: pb.is_rehydrate,
                was_update_req: pb.was_update_req,
                is_refit,
                flags: ready_flags,
                geoms: host_geoms,
                dest_as,
                src_as,
                source_gpu_va,
                scratch_off,
                postbuild: pb.postbuild,
            });
        }
        emit_pre_barrier(true, &wave);
        self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
        input_bufs.clear();
    }

    fn inactive_triangle_geom(gflags: u32) -> D3D12_RAYTRACING_GEOMETRY_DESC {
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: 0,
                    IndexFormat: DXGI_FORMAT_UNKNOWN,
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    IndexCount: 0,
                    VertexCount: 0,
                    IndexBuffer: 0,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: 0,
                        StrideInBytes: 12,
                    },
                },
            },
        }
    }

    fn inactive_aabb_geom(gflags: u32) -> D3D12_RAYTRACING_GEOMETRY_DESC {
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                    AABBCount: 0,
                    AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: 0,
                        StrideInBytes: 24,
                    },
                },
            },
        }
    }

    fn execute_blas_batch(&self, list: &HostList, builds: &[OwnedBuild]) {
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return;
        };
        let started = std::time::Instant::now();

        // Parallel BLAS CPU pre-decode (dakisback2 Wave 2 `9e23162`):
        // When a streaming or rehydrate batch contains >= 4 CPU decode/scan
        // jobs (Quant24 VB, inline non-update Meshlet IB, or non-update
        // standard IB max-index validation), execute them in parallel across
        // the landing worker pool while preserving our strict `was_update_req`
        // IB caching boundary and `GeometryIndex()` inactive-descriptor parity.
        enum DecodeJob {
            Quant24 {
                build_i: usize,
                geom_i: usize,
                vb_va: u64,
                vcount: u32,
                stride: u64,
            },
            MeshletIb {
                build_i: usize,
                geom_i: usize,
                ib_va: u64,
                icount: u32,
                vertex_count: u32,
                flip_winding: bool,
            },
            StdIbMax {
                build_i: usize,
                geom_i: usize,
                ib_va: u64,
                icount: u32,
                is_u16: bool,
            },
        }
        impl DecodeJob {
            #[inline]
            fn key(&self) -> (usize, usize, u8) {
                match *self {
                    Self::Quant24 { build_i, geom_i, .. } => (build_i, geom_i, 0),
                    Self::MeshletIb { build_i, geom_i, .. }
                    | Self::StdIbMax { build_i, geom_i, .. } => (build_i, geom_i, 1),
                }
            }
        }
        enum DecodeOut {
            Quant24(Vec<u8>, [f32; 3], [f32; 3], u32, [f32; 3]),
            MeshletIb(Vec<u8>, u32),
            StdIbMax(Option<u32>),
            Failed,
        }
        let mut jobs: Vec<DecodeJob> = Vec::new();
        let mut outputs: Vec<Mutex<Option<DecodeOut>>> = Vec::new();
        if builds.len() >= 2 {
            for (build_i, b) in builds.iter().enumerate() {
                if b.dest_va == 0 || b.is_tlas {
                    continue;
                }
                let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
                let flags = pc_build_flags(b.flags, want_compaction, false);
                let was_update_req = (flags.0 as u32
                    & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32)
                    != 0;
                for (geom_i, g) in b.geometries.iter().enumerate() {
                    if let OwnedGeometry::Triangles {
                        index_format,
                        vertex_format,
                        index_count,
                        vertex_count,
                        index_buffer,
                        vertex_buffer,
                        vertex_stride,
                        ..
                    } = *g
                    {
                        if vertex_buffer == 0 || vertex_count == 0 {
                            continue;
                        }
                        let flip_winding = (vertex_stride & 0x8000) != 0;
                        let actual_stride = vertex_stride & 0x7FFF;
                        if vertex_format == ROCKSTAR_QUANT24_VFMT {
                            jobs.push(DecodeJob::Quant24 {
                                build_i,
                                geom_i,
                                vb_va: vertex_buffer,
                                vcount: vertex_count,
                                stride: actual_stride,
                            });
                        }
                        if index_format == ROCKSTAR_MESHLET_IFMT {
                            if !was_update_req && index_buffer != 0 && index_count >= 3 {
                                jobs.push(DecodeJob::MeshletIb {
                                    build_i,
                                    geom_i,
                                    ib_va: index_buffer,
                                    icount: index_count,
                                    vertex_count,
                                    flip_winding,
                                });
                            }
                        } else if !was_update_req && index_buffer != 0 && index_count >= 3 {
                            let ifmt = pc_index_format(index_format);
                            if matches!(ifmt, DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT) {
                                jobs.push(DecodeJob::StdIbMax {
                                    build_i,
                                    geom_i,
                                    ib_va: index_buffer,
                                    icount: (index_count / 3) * 3,
                                    is_u16: ifmt == DXGI_FORMAT_R16_UINT,
                                });
                            }
                        }
                    }
                }
            }
            if jobs.len() >= 4 {
                outputs = (0..jobs.len()).map(|_| Mutex::new(None)).collect();
                crate::land::each_under(jobs.len(), &|j| {
                    let res = match jobs[j] {
                        DecodeJob::Quant24 {
                            vb_va,
                            vcount,
                            stride,
                            ..
                        } => {
                            let mut buf = Vec::new();
                            match decode_rockstar_quant24_vb(vb_va, vcount, stride, &mut buf) {
                                Some((_, bias, scale, swizzle, first_pos)) => {
                                    DecodeOut::Quant24(buf, bias, scale, swizzle, first_pos)
                                }
                                None => DecodeOut::Failed,
                            }
                        }
                        DecodeJob::MeshletIb {
                            ib_va,
                            icount,
                            vertex_count,
                            flip_winding,
                            ..
                        } => {
                            let mut buf = Vec::new();
                            match decode_rockstar_meshlet_ib(
                                ib_va,
                                icount,
                                vertex_count,
                                flip_winding,
                                &mut buf,
                            ) {
                                Some((_, decoded_icount)) => {
                                    DecodeOut::MeshletIb(buf, decoded_icount)
                                }
                                None => DecodeOut::Failed,
                            }
                        }
                        DecodeJob::StdIbMax {
                            ib_va,
                            icount,
                            is_u16,
                            ..
                        } => DecodeOut::StdIbMax(scan_std_ib_max(ib_va, icount, is_u16)),
                    };
                    *outputs[j].lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                });
            } else {
                jobs.clear();
            }
        }
        let mut next_job = 0usize;
        let mut take_predecoded = |build_i: usize, geom_i: usize, slot: u8| -> Option<DecodeOut> {
            let want = (build_i, geom_i, slot);
            while next_job < jobs.len() && jobs[next_job].key() < want {
                next_job += 1;
            }
            if next_job < jobs.len() && jobs[next_job].key() == want {
                let out = outputs[next_job]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                next_job += 1;
                out
            } else {
                None
            }
        };

        let mut stage: Vec<u8> = Vec::new();
        let mut prepared: Vec<PreparedBlas<'_>> = Vec::with_capacity(builds.len().min(64));
        let mut input_bufs: Vec<ID3D12Resource> = Vec::new();
        let track_inputs = builds.len() <= SCOPED_BLAS_MAX_BATCH;
        let mut inputs_overflowed = !track_inputs;
        let track_input = |bufs: &mut Vec<ID3D12Resource>, overflowed: &mut bool, buf: &ID3D12Resource| {
            if !track_inputs || *overflowed {
                return;
            }
            let raw = buf.as_raw();
            if bufs.iter().any(|b| b.as_raw() == raw) {
                return;
            }
            if bufs.len() >= SCOPED_BLAS_MAX_BUFS {
                *overflowed = true;
                bufs.clear();
                return;
            }
            bufs.push(buf.clone());
        };

        for (build_i, b) in builds.iter().enumerate() {
            if b.dest_va == 0 || b.is_tlas {
                continue;
            }
            let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
            let mut flags = pc_build_flags(b.flags, want_compaction, false);
            let was_update_req = (flags.0 as u32
                & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32)
                != 0;
            // Clear PERFORM_UPDATE during geometry preparation; `flush_blas_batch`
            // re-enables it only when DXR 1.1 flag/topology parity is verified.
            flags.0 &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;

            let mut host_geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC> =
                Vec::with_capacity(b.geometries.len());
            let mut patches: Vec<(usize, u8)> = Vec::new();
            let mut any_active_geom = false;

            for (geom_i, g) in b.geometries.iter().enumerate() {
                match *g {
                    OwnedGeometry::Triangles {
                        flags: gflags,
                        transform3x4,
                        index_format,
                        vertex_format,
                        index_count,
                        vertex_count,
                        index_buffer,
                        vertex_buffer,
                        vertex_stride,
                    } => {
                        if vertex_buffer == 0 || vertex_count == 0 {
                            host_geoms.push(Self::inactive_triangle_geom(gflags));
                            continue;
                        }
                        // Bit 15 of StrideInBytes is Rockstar's winding-flip flag
                        // for meshlet index buffers (`LoadTriangles`: `s14 >> 15`).
                        let flip_winding = (vertex_stride & 0x8000) != 0;
                        let actual_stride = vertex_stride & 0x7FFF;

                        let (vfmt, host_vb, vstride, vb_staged) =
                            if vertex_format == ROCKSTAR_QUANT24_VFMT {
                                let decoded_q24 = match take_predecoded(build_i, geom_i, 0) {
                                    Some(DecodeOut::Quant24(
                                        buf,
                                        bias,
                                        scale,
                                        swizzle,
                                        first_pos,
                                    )) => {
                                        let vb_off = align_stage(&mut stage);
                                        stage.extend_from_slice(&buf);
                                        Some((vb_off, bias, scale, swizzle, first_pos))
                                    }
                                    Some(DecodeOut::Failed) => None,
                                    _ => decode_rockstar_quant24_vb(
                                        vertex_buffer,
                                        vertex_count,
                                        actual_stride,
                                        &mut stage,
                                    ),
                                };
                                let Some((vb_off, bias, scale, swizzle, first_pos)) = decoded_q24
                                else {
                                    static BAD_Q24: AtomicU64 = AtomicU64::new(0);
                                    if BAD_Q24.fetch_add(1, Ordering::Relaxed) < 16 {
                                        tracing::warn!(
                                            rehydrate = b.is_rehydrate,
                                            dest = format_args!("{:#x}", b.dest_va),
                                            vb = format_args!("{vertex_buffer:#x}"),
                                            vertex_count,
                                            actual_stride,
                                            "hwrt: failed to decode Rockstar quant24 VB; emitting inactive geometry"
                                        );
                                    }
                                    host_geoms.push(Self::inactive_triangle_geom(gflags));
                                    continue;
                                };
                                let qn = STATS[8].fetch_add(1, Ordering::Relaxed);
                                if qn < 6 {
                                    tracing::debug!(
                                        idx = qn,
                                        rehydrate = b.is_rehydrate,
                                        dest = format_args!("{:#x}", b.dest_va),
                                        vcount = vertex_count,
                                        swizzle,
                                        bias = ?bias,
                                        scale = ?scale,
                                        v0 = ?first_pos,
                                        "hwrt: decoded Rockstar quant24 3D vertex buffer"
                                    );
                                }
                                (DXGI_FORMAT_R32G32B32_FLOAT, vb_off, 12u64, true)
                            } else {
                                let vfmt = pc_vertex_format(vertex_format);
                                let Some(valign) = dxr_vertex_align(vfmt) else {
                                    static BAD_FMT: AtomicU64 = AtomicU64::new(0);
                                    if BAD_FMT.fetch_add(1, Ordering::Relaxed) < 16 {
                                        tracing::warn!(
                                            console_fmt = vertex_format,
                                            pc_fmt = vfmt.0,
                                            rehydrate = b.is_rehydrate,
                                            "hwrt: unsupported BLAS vertex format; emitting inactive geometry"
                                        );
                                    }
                                    host_geoms.push(Self::inactive_triangle_geom(gflags));
                                    continue;
                                };
                                let fmt_sz = format_bytes(vfmt);
                                let vstride = if actual_stride != 0 {
                                    actual_stride
                                } else {
                                    fmt_sz
                                };
                                let vbytes = u64::from(vertex_count.saturating_sub(1))
                                    .saturating_mul(vstride)
                                    .saturating_add(fmt_sz.max(vstride))
                                    .max(16);
                                let Some(sh) = crate::shadow::find(vertex_buffer, vbytes) else {
                                    note_inactive_geom("vb_no_shadow", b.dest_va, vertex_buffer);
                                    host_geoms.push(Self::inactive_triangle_geom(gflags));
                                    continue;
                                };
                                sh.refresh(list, vertex_buffer, vbytes);
                                list.keep(&sh.buffer);
                                track_input(&mut input_bufs, &mut inputs_overflowed, &sh.buffer);
                                let host_vb = sh.gpu(vertex_buffer);
                                if host_vb == 0
                                    || !host_vb.is_multiple_of(valign)
                                    || !vstride.is_multiple_of(valign)
                                {
                                    note_inactive_geom("vb_unaligned", b.dest_va, vertex_buffer);
                                    host_geoms.push(Self::inactive_triangle_geom(gflags));
                                    continue;
                                }
                                (vfmt, host_vb, vstride, false)
                            };

                        let (host_ib, icount, ifmt_eff, vcount_eff, ib_staged) =
                            if index_format == ROCKSTAR_MESHLET_IFMT {
                                if index_buffer == 0 || index_count < 3 {
                                    host_geoms.push(Self::inactive_triangle_geom(gflags));
                                    continue;
                                }
                                if was_update_req {
                                    // Dynamic/skinned BLASes undergoing PERFORM_UPDATE rebuild
                                    // with the same immutable meshlet IB: cache once.
                                    let Some((ib_gpu, decoded_icount)) = self.cached_meshlet_ib(
                                        list,
                                        index_buffer,
                                        index_count,
                                        vertex_count,
                                        flip_winding,
                                    ) else {
                                        static BAD_MIB: AtomicU64 = AtomicU64::new(0);
                                        if BAD_MIB.fetch_add(1, Ordering::Relaxed) < 16 {
                                            tracing::warn!(
                                                rehydrate = b.is_rehydrate,
                                                dest = format_args!("{:#x}", b.dest_va),
                                                ib = format_args!("{index_buffer:#x}"),
                                                index_count,
                                                vertex_count,
                                                "hwrt: failed to decode Rockstar meshlet IB; emitting inactive geometry"
                                            );
                                        }
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    };
                                    (ib_gpu, decoded_icount, DXGI_FORMAT_R16_UINT, vertex_count, false)
                                } else {
                                    // Static non-update BLASes and rehydrates can reuse
                                    // recycled streaming-arena VAs (`releases_evicting=0`):
                                    // decode inline into batch staging instead of caching by VA.
                                    let decoded_mib = match take_predecoded(build_i, geom_i, 1) {
                                        Some(DecodeOut::MeshletIb(buf, decoded_icount)) => {
                                            let ib_off = align_stage(&mut stage);
                                            stage.extend_from_slice(&buf);
                                            Some((ib_off, decoded_icount))
                                        }
                                        Some(DecodeOut::Failed) => None,
                                        _ => decode_rockstar_meshlet_ib(
                                            index_buffer,
                                            index_count,
                                            vertex_count,
                                            flip_winding,
                                            &mut stage,
                                        ),
                                    };
                                    let Some((ib_off, decoded_icount)) = decoded_mib else {
                                        static BAD_MIB: AtomicU64 = AtomicU64::new(0);
                                        if BAD_MIB.fetch_add(1, Ordering::Relaxed) < 16 {
                                            tracing::warn!(
                                                rehydrate = b.is_rehydrate,
                                                dest = format_args!("{:#x}", b.dest_va),
                                                ib = format_args!("{index_buffer:#x}"),
                                                index_count,
                                                vertex_count,
                                                "hwrt: failed to decode Rockstar meshlet IB; emitting inactive geometry"
                                            );
                                        }
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    };
                                    STATS[9].fetch_add(1, Ordering::Relaxed);
                                    (ib_off, decoded_icount, DXGI_FORMAT_R16_UINT, vertex_count, true)
                                }
                            } else {
                                let ifmt = pc_index_format(index_format);
                                if index_count > 0
                                    || (index_buffer != 0 && ifmt != DXGI_FORMAT_UNKNOWN)
                                {
                                    if index_buffer == 0
                                        || index_count < 3
                                        || !matches!(
                                            ifmt,
                                            DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT
                                        )
                                    {
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    }
                                    let icount = (index_count / 3) * 3;
                                    let isize = if ifmt == DXGI_FORMAT_R16_UINT { 2u64 } else { 4u64 };
                                    let ibytes = u64::from(icount).saturating_mul(isize).max(4);
                                    let Some(sh) = crate::shadow::find(index_buffer, ibytes) else {
                                        note_inactive_geom("ib_no_shadow", b.dest_va, index_buffer);
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    };
                                    sh.refresh(list, index_buffer, ibytes);
                                    list.keep(&sh.buffer);
                                    track_input(&mut input_bufs, &mut inputs_overflowed, &sh.buffer);
                                    let host_ib = sh.gpu(index_buffer);
                                    if host_ib == 0 || !host_ib.is_multiple_of(isize) {
                                        note_inactive_geom("ib_unaligned", b.dest_va, index_buffer);
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    }
                                    let mut eff_vc = vertex_count;
                                    // Guard against OOB indices in CPU-readable index buffers.
                                    // Shared terrain/patch pools sometimes pass a sub-patch
                                    // `vertex_count` smaller than `max_idx + 1`: expand the
                                    // vertex count when the same shadow buffer covers it.
                                    // Only DXR 1.1 updates (`was_update_req`) guarantee an
                                    // immutable index buffer; static rebuilds and rehydrates
                                    // can reuse recycled streaming-arena VAs without
                                    // `evict_range` firing (`releases_evicting=0`).
                                    let ib_key = (index_buffer, icount, ifmt.0);
                                    let cached_max = if was_update_req {
                                        self.validated_ibs
                                            .read()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .get(&ib_key)
                                            .copied()
                                    } else {
                                        None
                                    };
                                    let scanned_max = if let Some(m) = cached_max {
                                        Some(m)
                                    } else if let Some(DecodeOut::StdIbMax(m)) =
                                        take_predecoded(build_i, geom_i, 1)
                                    {
                                        m
                                    } else if let Some(m) = scan_std_ib_max(
                                        index_buffer,
                                        icount,
                                        ifmt == DXGI_FORMAT_R16_UINT,
                                    ) {
                                        if was_update_req {
                                            self.validated_ibs
                                                .write()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .insert(ib_key, m);
                                        }
                                        Some(m)
                                    } else {
                                        None
                                    };
                                    if let Some(max_idx) = scanned_max
                                        && max_idx >= vertex_count
                                    {
                                        let exp_vc = max_idx.saturating_add(1);
                                        let exp_bytes = u64::from(max_idx)
                                            .saturating_mul(vstride)
                                            .saturating_add(format_bytes(vfmt).max(vstride));
                                        if !vb_staged
                                            && let Some(sh_exp) =
                                                crate::shadow::find(vertex_buffer, exp_bytes)
                                            && sh_exp.gpu(vertex_buffer) == host_vb
                                        {
                                            sh_exp.refresh(list, vertex_buffer, exp_bytes);
                                            list.keep(&sh_exp.buffer);
                                            track_input(&mut input_bufs, &mut inputs_overflowed, &sh_exp.buffer);
                                            eff_vc = exp_vc;
                                        } else {
                                            static OOB_IB: AtomicU64 = AtomicU64::new(0);
                                            if OOB_IB.fetch_add(1, Ordering::Relaxed) < 16 {
                                                tracing::warn!(
                                                    rehydrate = b.is_rehydrate,
                                                    dest = format_args!("{:#x}", b.dest_va),
                                                    console_ifmt = index_format,
                                                    vertex_count,
                                                    icount,
                                                    max_idx,
                                                    "hwrt: BLAS standard IB has OOB index; emitting inactive geometry"
                                                );
                                            }
                                            host_geoms.push(Self::inactive_triangle_geom(gflags));
                                            continue;
                                        }
                                    }
                                    (host_ib, icount, ifmt, eff_vc, false)
                                } else {
                                    let vc = (vertex_count / 3) * 3;
                                    if vc < 3 {
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    }
                                    (0, 0, DXGI_FORMAT_UNKNOWN, vc, false)
                                }
                            };

                        let (host_tx, tx_staged) = if transform3x4 != 0 {
                            if let Some(sh) = crate::shadow::find(transform3x4, 48) {
                                sh.refresh(list, transform3x4, 48);
                                list.keep(&sh.buffer);
                                track_input(&mut input_bufs, &mut inputs_overflowed, &sh.buffer);
                                let tx = sh.gpu(transform3x4);
                                if tx.is_multiple_of(16) {
                                    (tx, false)
                                } else if title_readable(transform3x4, 48) {
                                    let mut tx_bytes = [0u8; 48];
                                    if title_has_soft(transform3x4, 48) {
                                        if !crate::host::read(transform3x4 as *const u8, tx_bytes.as_mut_ptr(), 48) {
                                            (0, false)
                                        } else {
                                            let tx_off = align_stage(&mut stage);
                                            stage.extend_from_slice(&tx_bytes);
                                            (tx_off, true)
                                        }
                                    } else {
                                        abi::mark_hwrt_read(transform3x4, 48);
                                        let tx_off = align_stage(&mut stage);
                                        // SAFETY: `title_readable(transform3x4, 48)` verified and not a soft view.
                                        let slice = unsafe {
                                            std::slice::from_raw_parts(transform3x4 as *const u8, 48)
                                        };
                                        stage.extend_from_slice(slice);
                                        (tx_off, true)
                                    }
                                } else {
                                    (0, false)
                                }
                            } else {
                                (0, false)
                            }
                        } else {
                            (0, false)
                        };

                        let gi = host_geoms.len();
                        if vb_staged {
                            patches.push((gi, 1));
                        }
                        if ib_staged {
                            patches.push((gi, 2));
                        }
                        if tx_staged {
                            patches.push((gi, 3));
                        }
                        any_active_geom = true;
                        host_geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
                            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                                    Transform3x4: host_tx,
                                    IndexFormat: ifmt_eff,
                                    VertexFormat: vfmt,
                                    IndexCount: icount,
                                    VertexCount: vcount_eff,
                                    IndexBuffer: host_ib,
                                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                        StartAddress: host_vb,
                                        StrideInBytes: vstride,
                                    },
                                },
                            },
                        });
                    }
                    OwnedGeometry::Aabbs {
                        flags: gflags,
                        count,
                        start_address,
                        stride,
                    } => {
                        if start_address == 0 || count == 0 || stride < 24 {
                            host_geoms.push(Self::inactive_aabb_geom(gflags));
                            continue;
                        }
                        let bytes = count.saturating_mul(stride);
                        let Some(sh) = crate::shadow::find(start_address, bytes) else {
                            host_geoms.push(Self::inactive_aabb_geom(gflags));
                            continue;
                        };
                        sh.refresh(list, start_address, bytes);
                        list.keep(&sh.buffer);
                        track_input(&mut input_bufs, &mut inputs_overflowed, &sh.buffer);
                        let host_aabb = sh.gpu(start_address);
                        if host_aabb == 0 || !host_aabb.is_multiple_of(8) {
                            host_geoms.push(Self::inactive_aabb_geom(gflags));
                            continue;
                        }
                        any_active_geom = true;
                        host_geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
                            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(gflags as i32),
                            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                                AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                                    AABBCount: count,
                                    AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                        StartAddress: host_aabb,
                                        StrideInBytes: stride,
                                    },
                                },
                            },
                        });
                    }
                }
            }

            if any_active_geom {
                debug_assert_eq!(host_geoms.len(), b.geometries.len());
                prepared.push(PreparedBlas {
                    dest_va: b.dest_va,
                    source_va: b.source_va,
                    #[cfg(feature = "diagnostics")]
                    is_rehydrate: b.is_rehydrate,
                    was_update_req,
                    flags,
                    geoms: host_geoms,
                    patches,
                    postbuild: &b.postbuild,
                });
                // Cap per-chunk staging buffer at 16 MiB so large initial rehydrate
                // batches stay friendly to upload-chunk pooling.
                if stage.len() >= (16 << 20) {
                    self.flush_blas_batch(list, &list4, &mut stage, &mut prepared, &mut input_bufs, &mut inputs_overflowed);
                    inputs_overflowed = !track_inputs;
                }
            }
        }
        self.flush_blas_batch(list, &list4, &mut stage, &mut prepared, &mut input_bufs, &mut inputs_overflowed);
        let us = started.elapsed().as_micros() as u64;
        STATS[12].fetch_add(us, Ordering::Relaxed);
        PERF_US[0].fetch_add(us, Ordering::Relaxed);
    }

    fn execute_build(
        &self,
        list: &HostList,
        state: &mut crate::draw::State,
        b: &OwnedBuild,
    ) {
        if !b.is_tlas {
            self.execute_blas_batch(list, std::slice::from_ref(b));
            return;
        }
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return;
        };
        if b.dest_va == 0 {
            return;
        }
        // Harvest fence-completed TLAS readbacks (pruning graveyards and
        // stamping liveness when `idle_ms() > 0`) and run periodic sweeps.
        let now = now_ms();
        let rebuild = self.harvest(now);
        if !rebuild.is_empty() {
            STATS[17].fetch_add(rebuild.len() as u64, Ordering::Relaxed);
            self.execute_blas_batch(list, &rebuild);
        }
        self.drain_auto_compact(list, &list4);
        self.defrag_sparse_arenas(list, &list4);
        let started = std::time::Instant::now();
        let want_compaction = b.postbuild.iter().any(|&(_, kind)| kind == 0);
        let mut flags = pc_build_flags(b.flags, want_compaction, true);
        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        {
            // --- TLAS BUILD ---
            // Always perform full TLAS rebuild (fast on RT cores, avoids stale
            // instance-count / source-mismatch hazards).
            flags.0 &= !D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
            let allow_update =
                (flags.0 & D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0) != 0;

            let n = b.num_descs;
            let has_instances = n > 0 && b.instance_descs_va != 0;
            let eff_n = if has_instances { n } else { 0 };

            // Resolve every fallible resource before recording any barrier or
            // dispatch on `list4` so an early return never leaves a shared
            // buffer in the wrong D3D12 state or drains a graveyard prematurely.
            let inst_prep = if has_instances {
                let ibytes = u64::from(n) * 64;
                let Some(src_shadow) = crate::shadow::find(b.instance_descs_va, ibytes) else {
                    tracing::warn!(
                        va = format_args!("{:#x}", b.instance_descs_va),
                        n,
                        "hwrt: TLAS InstanceDescs shadow not found"
                    );
                    return;
                };
                let Some(dst_inst_buf) = self.ensure_instances(list, ibytes) else {
                    return;
                };
                Some((ibytes, src_shadow, dst_inst_buf))
            } else {
                None
            };

            let (result_bytes, scratch_bytes) = self.tlas_prebuild_info(flags, eff_n);
            let Some(scratch) = self.ensure_scratch(list, scratch_bytes) else {
                return;
            };
            let tlas_n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            // Coprime stride (599) avoids aliasing with multi-TLAS-per-frame
            // workloads (e.g. 5 TLASes/frame where `600 % 5 == 0` sampled only
            // a single 1-instance TLAS forever).
            let want_log = tlas_n <= 5 || tlas_n.is_multiple_of(599);

            // Resolve TableRing and 8-byte submit-time metadata scratch BEFORE
            // allocating/replacing `tlas_map` so an early return never leaves
            // a stale TLAS or leaked slot behind.
            let ring_prep = if let Some((ibytes, src_shadow, dst_inst_buf)) = inst_prep {
                let approx_blas = self
                    .as_map
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .len()
                    .max(
                        self.submitted_blas_map
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .len(),
                    );
                let rec_cap = self.tlas_table_cap(approx_blas);
                let Some(table_ring) = self.ensure_table_ring(list, rec_cap) else {
                    return;
                };
                let Some((meta_gpu_va, meta_ptr)) = list.scratch(16) else {
                    return;
                };
                Some((
                    ibytes,
                    src_shadow,
                    dst_inst_buf,
                    table_ring,
                    meta_gpu_va,
                    meta_ptr as usize,
                ))
            } else {
                None
            };

            let Some((dest_as, is_new_tlas, replaced_tlas)) = self.alloc_or_reuse_tlas(
                b.dest_va,
                result_bytes,
                allow_update,
                flags.0,
                eff_n,
            ) else {
                return;
            };

            let list7 = self.enhanced_list7(list);
            let dest_arc = dest_as.0.clone();
            let dest_va = b.dest_va;
            let replaced_cell = Arc::new(Mutex::new(replaced_tlas));
            let mut host_inst_va = 0u64;
            let mut dst_inst_used: Option<ID3D12Resource> = None;

            if let Some((
                ibytes,
                src_shadow,
                dst_inst_buf,
                table_ring,
                meta_gpu_va,
                meta_addr,
            )) = ring_prep
            {
                // Allocate readback slot for fence-driven graveyard pruning & liveness.
                let target = self.sample_target(list, &dest_arc, dest_va, n, now);
                let sample_rb = target
                    .as_ref()
                    .and_then(|(_, pair)| pair.as_ref().map(|(rb, _)| rb.clone()));
                let slot_commit = target
                    .as_ref()
                    .and_then(|(_, pair)| pair.as_ref().map(|(_, tok)| SlotCommit::new(tok.clone())));

                // Snapshot-at-submit versioned BLAS remap table ring:
                // Updating `dest_as.hold` and publishing into `table_ring` under the
                // same `submitted_blas_map.read()` guard closes any race between
                // concurrent evictions and this build's graveyard boundary while
                // reusing unchanged ring slots with zero WC `memcpy` (85–95% hit rate).
                let ring_va = table_ring.gpu_va;
                #[cfg(feature = "diagnostics")]
                let ring_cap = table_ring.slot_cap;
                let dest_for_submit = dest_arc.clone();
                let replaced_for_submit = replaced_cell.clone();
                let awaited_alive = Arc::new(AtomicBool::new(true));
                let awaited_guard = AwaitedGuard(awaited_alive.clone());
                list.defer_host(move || {
                    let _keep_alive = &awaited_guard;
                    let Some(mgr) = manager() else { return };
                    let t0 = std::time::Instant::now();
                    let this_sub = crate::host::submissions().0;
                    let seq = mgr.tlas_build_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let build_us = crate::host::now_us();
                    let (old_graveyard, slot_byte_off, table_mask, awaited_vas) = {
                        // Lock order: `as_map -> submitted_blas_map -> tlas_map`.
                        let rec_map = mgr.as_map.read().unwrap_or_else(|e| e.into_inner());
                        let sub_map = mgr.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
                        let awaited_vas = collect_awaited_vas(&rec_map, &sub_map);
                        drop(rec_map);
                        let old = {
                            let mut hold = dest_for_submit.hold.lock().unwrap_or_else(|e| e.into_inner());
                            let old = std::mem::take(&mut hold.graveyard);
                            hold.build_seq = seq;
                            hold.referenced = None;
                            old
                        };
                        if let Some(ref sc) = slot_commit {
                            sc.commit(this_sub, seq, build_us);
                        }
                        let (off, mask) = mgr.publish_blas_table_locked(&sub_map, &table_ring);
                        (old, off, mask, awaited_vas)
                    };
                    let packed = u64::from(slot_byte_off) | (u64::from(table_mask) << 32);
                    // SAFETY: `meta_addr` is a 256-byte aligned 16-byte slice
                    // from `list.scratch(16)` owned by this `HostList` until
                    // `reset()` (which drops `deferred.copies` before returning
                    // scratch chunks).
                    unsafe {
                        (meta_addr as *mut u64).write(packed);
                    }
                    if !awaited_vas.is_empty() {
                        let mut awaited = mgr.awaited_tlases.lock().unwrap_or_else(|e| e.into_inner());
                        awaited.retain(|e| {
                            e.submit_seq == this_sub && e.alive.load(Ordering::Acquire)
                        });
                        awaited.push(AwaitedTlas {
                            submit_seq: this_sub,
                            meta_addr,
                            table_ring: table_ring.clone(),
                            awaited_vas,
                            alive: awaited_alive.clone(),
                        });
                    }
                    dest_for_submit.stamp();
                    if !old_graveyard.is_empty() {
                        for x in old_graveyard.values() {
                            x.let_go.store(check::NEXT_BUILD, Ordering::Relaxed);
                        }
                        retire(old_graveyard);
                    }
                    let old_tlas = replaced_for_submit.lock().unwrap_or_else(|e| e.into_inner()).take();
                    mgr.publish_tlas(dest_va, dest_for_submit.clone(), is_new_tlas, old_tlas);
                    if check_on() {
                        check::built(
                            dest_va,
                            build_us,
                            dest_for_submit.traced_us.load(Ordering::Relaxed),
                        );
                    }
                    let us = t0.elapsed().as_micros() as u64;
                    STATS[13].fetch_add(us, Ordering::Relaxed);
                    PERF_US[5].fetch_add(us, Ordering::Relaxed);
                });

                src_shadow.refresh(list, b.instance_descs_va, ibytes);
                list.keep(&src_shadow.buffer);
                let src_gpu = src_shadow.gpu(b.instance_descs_va);
                let src_bias = (src_gpu & 15) as u32;
                let src_aligned = src_gpu & !15;

                let stats_buf = {
                    let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    list.keep(&pool.stats);
                    pool.stats.clone()
                };

                // Run GPU instance-VA remapping compute shader right before TLAS build.
                // Bit 0: `g_stats` counters (only on log frames); bit 1: `g_seen`
                // per-instance `(console_va, host_va)` for graveyard pruning & liveness.
                let remap_flags = u32::from(want_log) | (u32::from(sample_rb.is_some()) << 1);
                let params: [u32; 4] = [n, 0, src_bias, remap_flags];
                // SAFETY: live buffers.
                let seen_va = unsafe {
                    match &target {
                        Some((seen, _)) => seen.GetGPUVirtualAddress(),
                        None => stats_buf.GetGPUVirtualAddress(),
                    }
                };
                #[cfg(feature = "diagnostics")]
                list.gpu_breadcrumb("hwrt_remap", "remap", [n, ring_cap, src_bias]);
                #[cfg(feature = "diagnostics")]
                let wbi_tok = list.wbi_begin(|| {
                    format!("hwrt_remap n={n} cap={ring_cap} dest={:#x}", b.dest_va)
                });
                // SAFETY: open list, live buffers kept on list, state clobber flagged below.
                unsafe {
                    if let Some(ref list7) = list7 {
                        // Sync prior shading/copy writes ONLY on `src_shadow.buffer` into remap CS
                        // (ring/meta are CPU-written upload/scratch buffers; `dst_inst_buf` already
                        // transitioned back to `COMPUTE_SHADING/UAV` after the prior TLAS build).
                        // Use `ACCESS_COMMON` (not `UAV | COPY_DEST`, which combines two write bits
                        // illegally on a `D3D12_BUFFER_BARRIER`).
                        let shading = if list.is_compute {
                            D3D12_BARRIER_SYNC_COMPUTE_SHADING
                        } else {
                            D3D12_BARRIER_SYNC_ALL_SHADING
                        };
                        let src_ready = buf_barrier(
                            &src_shadow.buffer,
                            shading | D3D12_BARRIER_SYNC_COPY,
                            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            D3D12_BARRIER_ACCESS_COMMON,
                            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                        );
                        emit_buffer_barriers(list7, &[src_ready]);
                    } else if scoped_rt_barriers_enabled() {
                        let barriers = legacy_uav_barriers(&[&src_shadow.buffer, &dst_inst_buf]);
                        list4.ResourceBarrier(&barriers);
                    } else {
                        list4.ResourceBarrier(std::slice::from_ref(&uav_barrier));
                    }
                    list4.SetComputeRootSignature(&self.remap_root);
                    list4.SetPipelineState(&self.remap_pso);
                    list4.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
                    list4.SetComputeRootShaderResourceView(1, src_aligned);
                    list4.SetComputeRootShaderResourceView(2, ring_va);
                    list4.SetComputeRootShaderResourceView(3, meta_gpu_va);
                    list4.SetComputeRootUnorderedAccessView(4, dst_inst_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(5, stats_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(6, seen_va);
                    list4.Dispatch(n.div_ceil(64), 1, 1);

                    if let Some(ref list7) = list7 {
                        let inst_to_build = buf_barrier(
                            &dst_inst_buf,
                            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                        );
                        // Synchronize prior TLAS reads/builds before overwriting
                        // `dest_as.buffer` in place (mirrors the 0-instance branch).
                        let sync_tlas = buf_barrier(
                            &dest_as.buffer,
                            SYNC_AS_READ,
                            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        );
                        if let (Some((seen, _)), Some(rb)) = (&target, &sample_rb) {
                            let seen_to_src = buf_barrier(
                                seen,
                                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                            );
                            emit_buffer_barriers(list7, &[inst_to_build, sync_tlas, seen_to_src]);
                            list4.CopyBufferRegion(rb, 0, seen, 0, u64::from(n) * 16);
                            let seen_to_uav = buf_barrier(
                                seen,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            );
                            emit_buffer_barriers(list7, &[seen_to_uav]);
                        } else {
                            emit_buffer_barriers(list7, &[inst_to_build, sync_tlas]);
                        }
                    } else {
                        let inst_to_read = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                Transition: std::mem::ManuallyDrop::new(
                                    D3D12_RESOURCE_TRANSITION_BARRIER {
                                        pResource: std::mem::transmute_copy(&dst_inst_buf),
                                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                        StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                    },
                                ),
                            },
                        };
                        if let (Some((seen, _)), Some(rb)) = (&target, &sample_rb) {
                            list4.ResourceBarrier(&[
                                inst_to_read,
                                transition(
                                    seen,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                                ),
                            ]);
                            list4.CopyBufferRegion(rb, 0, seen, 0, u64::from(n) * 16);
                            list4.ResourceBarrier(&[transition(
                                seen,
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            )]);
                        } else {
                            list4.ResourceBarrier(&[inst_to_read]);
                        }
                    }
                    host_inst_va = dst_inst_buf.GetGPUVirtualAddress();
                }
                #[cfg(feature = "diagnostics")]
                list.wbi_end(wbi_tok);
                state.clobber_compute();
                dst_inst_used = Some(dst_inst_buf);
            } else {
                // 0-instance TLAS build: still drain graveyard, advance build_seq,
                // mark `referenced = Some(empty)` (holds zero BLASes), and sync prior
                // traces before overwriting the TLAS buffer in place.
                let dest_for_submit = dest_arc.clone();
                list.defer_host(move || {
                    let Some(mgr) = manager() else { return };
                    let seq = mgr.tlas_build_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let build_us = crate::host::now_us();
                    let old_graveyard = {
                        let _sub_guard = mgr.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
                        let mut hold = dest_for_submit.hold.lock().unwrap_or_else(|e| e.into_inner());
                        let old = std::mem::take(&mut hold.graveyard);
                        hold.build_seq = seq;
                        hold.referenced = Some(HashSet::new());
                        old
                    };
                    dest_for_submit.stamp();
                    if !old_graveyard.is_empty() {
                        for x in old_graveyard.values() {
                            x.let_go.store(check::NEXT_BUILD, Ordering::Relaxed);
                        }
                        retire(old_graveyard);
                    }
                    let old_tlas = replaced_cell.lock().unwrap_or_else(|e| e.into_inner()).take();
                    mgr.publish_tlas(dest_va, dest_for_submit.clone(), is_new_tlas, old_tlas);
                    if check_on() {
                        check::built(
                            dest_va,
                            build_us,
                            dest_for_submit.traced_us.load(Ordering::Relaxed),
                        );
                    }
                });
                // SAFETY: open list; synchronize prior traces before in-place TLAS rebuild.
                unsafe {
                    if let Some(ref list7) = list7 {
                        let sync_tlas = buf_barrier(
                            &dest_as.buffer,
                            SYNC_AS_READ,
                            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        );
                        emit_buffer_barriers(list7, &[sync_tlas]);
                    } else if scoped_rt_barriers_enabled() {
                        let barriers = legacy_uav_barriers(&[&dest_as.buffer]);
                        list4.ResourceBarrier(&barriers);
                    } else {
                        list4.ResourceBarrier(std::slice::from_ref(&uav_barrier));
                    }
                }
            }

            let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                Flags: flags,
                NumDescs: eff_n,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    InstanceDescs: host_inst_va,
                },
            };
            list.keep(&dest_as.buffer);

            #[cfg(feature = "diagnostics")]
            list.gpu_breadcrumb(
                "hwrt_tlas",
                "tlas",
                [inputs.NumDescs, b.dest_va as u32, (b.dest_va >> 32) as u32],
            );
            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| {
                format!(
                    "hwrt_tlas n={eff_n} dest={:#x} host={:#x}",
                    b.dest_va, dest_as.gpu_va
                )
            });
            let _marker_tlas = crate::host::markers::scoped_list(&list.list, "HWRT:TLAS");
            let cm_tlas = if crate::cardmeter::pipelines() {
                crate::cardmeter::begin_named(&list.list, "hwrt_tlas")
            } else {
                crate::cardmeter::Span::NONE
            };
            // SAFETY: open list, live resources kept on list.
            unsafe {
                list4.BuildRaytracingAccelerationStructure(
                    &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                        DestAccelerationStructureData: dest_as.gpu_va,
                        Inputs: inputs,
                        SourceAccelerationStructureData: 0,
                        ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
                    },
                    None,
                );
            }
            list.bump_tlas_epoch();
            // SAFETY: open list, live resources kept on list.
            unsafe {
                if let Some(ref list7) = list7 {
                    let as_done = buf_barrier(
                        &dest_as.buffer,
                        D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        SYNC_AS_READ,
                        D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                    );
                    let scratch_done = buf_barrier(
                        &scratch,
                        D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    );
                    if let Some(ref dst_inst_buf) = dst_inst_used {
                        let inst_done = buf_barrier(
                            dst_inst_buf,
                            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        );
                        emit_buffer_barriers(list7, &[as_done, scratch_done, inst_done]);
                    } else {
                        emit_buffer_barriers(list7, &[as_done, scratch_done]);
                    }
                    // `as_done` already synchronizes `dest_as.buffer` to `SYNC_AS_READ`
                    // (which includes `EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO`)
                    // / `ACCESS_AS_RW`, so no legacy global UAV barrier is needed before
                    // `emit_postbuild_batch`.
                } else if let Some(ref dst_inst_buf) = dst_inst_used {
                    let inst_to_uav = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: std::mem::ManuallyDrop::new(
                                D3D12_RESOURCE_TRANSITION_BARRIER {
                                    pResource: std::mem::transmute_copy(dst_inst_buf),
                                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                    StateBefore: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                    StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                },
                            ),
                        },
                    };
                    if scoped_rt_barriers_enabled() {
                        let mut barriers = legacy_uav_barriers(&[&dest_as.buffer, &scratch]);
                        barriers.push(inst_to_uav);
                        list4.ResourceBarrier(&barriers);
                    } else {
                        list4.ResourceBarrier(&[uav_barrier, inst_to_uav]);
                    }
                } else if scoped_rt_barriers_enabled() {
                    let barriers = legacy_uav_barriers(&[&dest_as.buffer, &scratch]);
                    list4.ResourceBarrier(&barriers);
                } else {
                    list4.ResourceBarrier(&[uav_barrier]);
                }
            }
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
            crate::cardmeter::end(&list.list, cm_tlas);
            self.emit_postbuild_batch(list, &list4, &[(dest_as.gpu_va, None, &b.postbuild)]);
            let us = started.elapsed().as_micros() as u64;
            STATS[13].fetch_add(us, Ordering::Relaxed);
            PERF_US[5].fetch_add(us, Ordering::Relaxed);
            if want_log {
                let (remap_matched, remap_missed, first_missed_blas) = {
                    let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((ref rb, ptr)) = pool.stats_rb {
                        // Zero-stall read of the previously completed snapshot,
                        // then queue a fresh GPU copy of `pool.stats` for the next log.
                        // SAFETY: persistently mapped 256-byte readback buffer.
                        let words = unsafe { std::slice::from_raw_parts(ptr, 4) };
                        let matched = words[0];
                        let missed = words[1];
                        let miss_va = u64::from(words[2]) | (u64::from(words[3]) << 32);
                        list.keep(&pool.stats);
                        list.keep(rb);
                        if let Some(ref list7) = list7 {
                            // SAFETY: open list, buffers kept on list.
                            unsafe {
                                let to_src = buf_barrier(
                                    &pool.stats,
                                    D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                );
                                let to_uav = buf_barrier(
                                    &pool.stats,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                );
                                emit_buffer_barriers(list7, &[to_src]);
                                list4.CopyBufferRegion(rb, 0, &pool.stats, 0, 16);
                                emit_buffer_barriers(list7, &[to_uav]);
                            }
                        } else {
                            let to_src = D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    Transition: std::mem::ManuallyDrop::new(
                                        D3D12_RESOURCE_TRANSITION_BARRIER {
                                            pResource: unsafe { std::mem::transmute_copy(&pool.stats) },
                                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                            StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                        },
                                    ),
                                },
                            };
                            let to_uav = D3D12_RESOURCE_BARRIER {
                                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                    Transition: std::mem::ManuallyDrop::new(
                                        D3D12_RESOURCE_TRANSITION_BARRIER {
                                            pResource: unsafe { std::mem::transmute_copy(&pool.stats) },
                                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                            StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                                            StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                        },
                                    ),
                                },
                            };
                            // SAFETY: open list, buffers kept on list.
                            unsafe {
                                list4.ResourceBarrier(&[to_src]);
                                list4.CopyBufferRegion(rb, 0, &pool.stats, 0, 16);
                                list4.ResourceBarrier(&[to_uav]);
                            }
                        }
                        LAST_REMAP_MISSED.store(u64::from(missed), Ordering::Relaxed);
                        (matched, missed, miss_va)
                    } else {
                        (0, 0, 0)
                    }
                };
                // Live structures and their bytes on the card (a copy under another key
                // shares its source's buffer), plus unique BLASes pinned in graveyards.
                let (live, live_mb, live_update_mb, graveyard_as, graveyard_mb, ibs_mb) = {
                    let blas_map = self.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
                    let tlas_map = self.tlas_map.read().unwrap_or_else(|e| e.into_inner());
                    let mut seen = HashSet::with_capacity(blas_map.len() + tlas_map.len());
                    let (mut bytes, mut update_bytes) = (0u64, 0u64);
                    for entry in blas_map.values().chain(tlas_map.values()) {
                        if seen.insert(entry.gpu_va) {
                            bytes += entry.size;
                            if entry.allow_update {
                                update_bytes += entry.size;
                            }
                        }
                    }
                    let mut gy_seen = HashSet::new();
                    let mut gy_bytes = 0u64;
                    for t in tlas_map.values() {
                        let hold = t.hold.lock().unwrap_or_else(|e| e.into_inner());
                        for entry in hold.graveyard.values() {
                            if !seen.contains(&entry.gpu_va) && gy_seen.insert(entry.gpu_va) {
                                gy_bytes += entry.size;
                            }
                        }
                    }
                    (
                        blas_map.len() + tlas_map.len(),
                        bytes >> 20,
                        update_bytes >> 20,
                        gy_seen.len(),
                        gy_bytes >> 20,
                        DECODED_IB_BYTES.load(Ordering::Relaxed) >> 20,
                    )
                };
                let (s_ch, s_free, _) = BlasArena::stats(&BLAS_ARENA);
                let (u_ch, u_free, _) = BlasArena::stats(&UPDATE_ARENA);
                let (c_ch, c_free, _) = BlasArena::stats(&COMPACT_ARENA);
                let arena_free_mb = (s_free + u_free + c_free) >> 20;
                let fb_why: [u64; 6] = std::array::from_fn(|i| REFIT_FB_REASONS[i].load(Ordering::Relaxed));
                tracing::info!(
                    tlas_builds = tlas_n,
                    blas_builds = STATS[0].load(Ordering::Relaxed),
                    blas_refits = STATS[1].load(Ordering::Relaxed),
                    blas_update_fb = STATS[10].load(Ordering::Relaxed),
                    blas_fb_why = format_args!(
                        "no_src={}/not_sub={}/no_upd={}/flags={}/geom={}/alloc={}",
                        fb_why[0], fb_why[1], fb_why[2], fb_why[3], fb_why[4], fb_why[5]
                    ),
                    blas_waves = STATS[11].load(Ordering::Relaxed),
                    blas_prep_ms = STATS[12].load(Ordering::Relaxed) / 1000,
                    tlas_prep_ms = STATS[13].load(Ordering::Relaxed) / 1000,
                    tbl_hits = STATS[20].load(Ordering::Relaxed),
                    tbl_ups = STATS[21].load(Ordering::Relaxed),
                    blas_pool_hits = STATS[22].load(Ordering::Relaxed),
                    blas_pool_misses = STATS[23].load(Ordering::Relaxed),
                    blas_arenas = STATS[26].load(Ordering::Relaxed),
                    blas_arenas_s_u_c = format_args!("{s_ch}/{u_ch}/{c_ch}"),
                    arena_free_mb,
                    blas_arena_allocs = STATS[27].load(Ordering::Relaxed),
                    rehydrates = STATS[3].load(Ordering::Relaxed),
                    copies = STATS[4].load(Ordering::Relaxed),
                    compacted = STATS[24].load(Ordering::Relaxed),
                    compact_saved_mb = STATS[25].load(Ordering::Relaxed) >> 20,
                    evictions = STATS[5].load(Ordering::Relaxed),
                    tlas_hits = STATS[6].load(Ordering::Relaxed),
                    tlas_misses = STATS[7].load(Ordering::Relaxed),
                    q24_vbs = STATS[8].load(Ordering::Relaxed),
                    meshlet_ibs = STATS[9].load(Ordering::Relaxed),
                    remap_matched,
                    remap_missed,
                    awaited_settled = STATS_AWAITED_SETTLED.load(Ordering::Relaxed),
                    first_missed_blas = format_args!("{first_missed_blas:#x}"),
                    live_as = live,
                    live_mb,
                    live_update_mb,
                    bvh_pool_mb = BVH_POOL_BYTES.load(Ordering::Relaxed) >> 20,
                    graveyard_as,
                    graveyard_mb,
                    ibs_mb,
                    evicted_mb = STATS[14].load(Ordering::Relaxed) >> 20,
                    releases_evicting = STATS[15].load(Ordering::Relaxed),
                    idle_evictions = STATS[16].load(Ordering::Relaxed),
                    rebuilt = STATS[17].load(Ordering::Relaxed),
                    samples = STATS[18].load(Ordering::Relaxed),
                    sampled_missing = STATS[19].load(Ordering::Relaxed),
                    recipes = self.recipes.lock().unwrap_or_else(|e| e.into_inner()).len(),
                    instances = inputs.NumDescs,
                    dest_va = format_args!("{:#x}", b.dest_va),
                    "hwrt: built native DXR TLAS"
                );
            }
        }
    }

    /// Batches postbuild info queries across one or more acceleration structures
    /// at disjoint 16-byte offsets inside `pool.postbuild` (64 KiB = 4,096 slots)
    /// so an entire BLAS wave pays only one `UAV -> COPY_SOURCE` and one
    /// `COPY_SOURCE -> UAV` barrier instead of `2N` barriers. When `info_type == 0`
    /// (`COMPACTED_SIZE`) is emitted for an `ALLOW_COMPACTION` BLAS, also mirrors
    /// the 8-byte size into `pool.compact_rb` so a subsequent `COMPACT` copy can
    /// execute genuine hardware BLAS compaction.
    fn emit_postbuild_batch(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        items: &[(u64, Option<Arc<HostAs>>, &[(u64, u32)])],
    ) {
        const ALLOW_COMPACT: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
        struct Entry {
            as_gpu_va: u64,
            pc_type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_TYPE,
            bytes: u64,
            dest_va: u64,
            #[cfg(feature = "diagnostics")]
            info_type: u32,
            sh: Option<Arc<crate::shadow::Shadow>>,
            compact_slot: Option<usize>,
        }
        let want_compact = compact_enabled();
        let (pb_buf, compact_rb_buf) = {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            (
                pool.postbuild.clone(),
                want_compact.then(|| pool.compact_rb.as_ref().map(|(rb, _)| rb.clone())).flatten(),
            )
        };
        let mut entries: Vec<Entry> = Vec::new();
        let mut compact_commits: Vec<(Arc<HostAs>, u64)> = Vec::new();
        for (as_gpu_va, host_as, descs) in items {
            for &(dest_va, info_type) in *descs {
                if (dest_va == 0 && info_type != 0) || info_type == 0x10 {
                    continue;
                }
                let (pc_type, bytes) = match info_type {
                    0 => (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE, 8u64),
                    2 => (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_SERIALIZATION, 16u64),
                    3 => (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_CURRENT_SIZE, 8u64),
                    _ => continue,
                };
                let compact_slot = if info_type == 0
                    && compact_rb_buf.is_some()
                    && let Some(as_arc) = host_as.as_ref()
                    && as_arc.kind == AsKind::Blas
                    && (as_arc.base_flags & ALLOW_COMPACT) != 0
                {
                    let seq = self.compact_next.fetch_add(1, Ordering::AcqRel) + 1;
                    as_arc.compact_sub.store(0, Ordering::Release);
                    as_arc.compact_seq.store(seq, Ordering::Release);
                    compact_commits.push((as_arc.clone(), seq));
                    Some((seq as usize) & (COMPACT_SLOTS - 1))
                } else {
                    None
                };
                let sh = if dest_va != 0 {
                    crate::shadow::find(dest_va, bytes)
                } else {
                    None
                };
                if let Some(ref s) = sh {
                    s.refresh(list, dest_va, bytes);
                    list.keep(&s.buffer);
                } else if compact_slot.is_none() {
                    continue;
                }
                entries.push(Entry {
                    as_gpu_va: *as_gpu_va,
                    pc_type,
                    bytes,
                    dest_va,
                    #[cfg(feature = "diagnostics")]
                    info_type,
                    sh,
                    compact_slot,
                });
            }
        }
        if entries.is_empty() {
            return;
        }
        list.keep(&pb_buf);
        if let Some(ref cb) = compact_rb_buf
            && !compact_commits.is_empty()
        {
            list.keep(cb);
        }
        // SAFETY: live resource kept on `list`.
        let pb_base = unsafe { pb_buf.GetGPUVirtualAddress() };
        const SLOTS: usize = 65536 / 16;
        let list7 = self.enhanced_list7(list);
        let to_src = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: non-owning borrow inside `ManuallyDrop`; `pb_buf` outlives the barrier call.
                    pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                }),
            },
        };
        let to_uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: non-owning borrow inside `ManuallyDrop`; `pb_buf` outlives the barrier call.
                    pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                }),
            },
        };
        for chunk in entries.chunks(SLOTS) {
            #[cfg(feature = "diagnostics")]
            if let Some(first) = chunk.first() {
                list.gpu_breadcrumb(
                    "hwrt_postbuild",
                    "pb",
                    [first.info_type, chunk.len() as u32, first.dest_va as u32],
                );
            }
            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| format!("hwrt_pb_batch n={}", chunk.len()));
            // SAFETY: open list, live buffers kept on list; disjoint 16-byte slots inside `pb_buf`
            // and disjoint 8-byte slots inside `compact_rb_buf` (always `COPY_DEST`).
            unsafe {
                for (slot, e) in chunk.iter().enumerate() {
                    let pb_desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                        DestBuffer: pb_base + (slot as u64) * 16,
                        InfoType: e.pc_type,
                    };
                    list4.EmitRaytracingAccelerationStructurePostbuildInfo(&pb_desc, &[e.as_gpu_va]);
                }
                if let Some(ref l7) = list7 {
                    let pb_to_copy = buf_barrier(
                        &pb_buf,
                        D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    );
                    emit_buffer_barriers(l7, &[pb_to_copy]);
                } else {
                    list4.ResourceBarrier(std::slice::from_ref(&to_src));
                }
                for (slot, e) in chunk.iter().enumerate() {
                    if let Some(ref sh) = e.sh {
                        list4.CopyBufferRegion(
                            &sh.buffer,
                            sh.offset(e.dest_va),
                            &pb_buf,
                            (slot as u64) * 16,
                            e.bytes,
                        );
                    }
                    if let (Some(cslot), Some(cb)) = (e.compact_slot, compact_rb_buf.as_ref()) {
                        list4.CopyBufferRegion(
                            cb,
                            (cslot as u64) * 8,
                            &pb_buf,
                            (slot as u64) * 16,
                            8,
                        );
                    }
                }
                if let Some(ref l7) = list7 {
                    let pb_to_uav = buf_barrier(
                        &pb_buf,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    );
                    emit_buffer_barriers(l7, &[pb_to_uav]);
                } else {
                    list4.ResourceBarrier(std::slice::from_ref(&to_uav));
                }
            }
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
            for e in chunk {
                if let Some(ref sh) = e.sh {
                    sh.gpu_writes(list, e.dest_va, e.bytes);
                }
            }
        }
        if !compact_commits.is_empty() {
            list.defer_host(move || {
                let sub = crate::host::submissions().0;
                for (as_arc, seq) in &compact_commits {
                    if as_arc.compact_seq.load(Ordering::Acquire) == *seq {
                        as_arc.compact_sub.store(sub, Ordering::Release);
                    }
                }
            });
        }
    }

    /// Asynchronously compacts up to `MAX_AUTO_COMPACT_PER_FRAME` immutable
    /// static BLASes whose `compact_rb` postbuild size readback has completed
    /// on the GPU with `>= 10%` savings. Runs strictly after the uncompacted
    /// BLAS is already live (never defers builds or causes `remap_missed`), and
    /// swaps `submitted_blas_map` only if the console VA still points to the
    /// exact uncompacted BLAS, retiring the old one via `TlasHold::graveyard`.
    fn drain_auto_compact(&self, list: &HostList, list4: &ID3D12GraphicsCommandList4) {
        const MAX_AUTO_COMPACT_PER_FRAME: usize = 64;
        const ALLOW_COMPACT: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
        const ALLOW_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
        if !auto_compact_enabled() {
            return;
        }
        let rb_ptr = {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.compact_rb.as_ref().map(|(_, p)| *p)
        };
        let Some(ptr) = rb_ptr else {
            return;
        };
        let (_, finished) = crate::host::submissions();
        let next_seq = self.compact_next.load(Ordering::Acquire);
        let mut ready: Vec<(u64, Arc<HostAs>, u64, bool, u64, u64)> = Vec::new();
        {
            let mut q = self.auto_compact_queue.lock().unwrap_or_else(|e| e.into_inner());
            let mut inspected = 0usize;
            let limit = q.len();
            while ready.len() < MAX_AUTO_COMPACT_PER_FRAME && inspected < limit {
                let Some((console_va, weak)) = q.pop_front() else {
                    break;
                };
                inspected += 1;
                let Some(existing) = weak.upgrade() else {
                    continue;
                };
                if existing.kind != AsKind::Blas || (existing.base_flags & ALLOW_COMPACT) == 0 {
                    continue;
                }
                let seq = existing.compact_seq.load(Ordering::Acquire);
                let sub = existing.compact_sub.load(Ordering::Acquire);
                if seq == 0 || sub == 0 || finished < sub {
                    // Postbuild readback still in flight: keep queued for a later frame.
                    q.push_back((console_va, weak));
                    continue;
                }
                if next_seq.saturating_sub(seq) >= (COMPACT_SLOTS as u64 - 256) {
                    // Ring wrapped before we could compact: safely drop.
                    continue;
                }
                let slot = (seq as usize) & (COMPACT_SLOTS - 1);
                // SAFETY: `pool.compact_rb` is persistently mapped for the lifetime of
                // `HwRtManager`, `slot < COMPACT_SLOTS`, `finished >= sub` guarantees
                // GPU write completion, and the ring distance check prevents wraparound.
                let compacted = unsafe { std::ptr::read_volatile(ptr.add(slot)) };
                const MIN_AUTO_COMPACT_SAVINGS: u64 = 16 << 10;
                if compacted >= 256
                    && compacted <= existing.size
                    && compacted.saturating_mul(10) <= existing.size.saturating_mul(9)
                    && existing.size.saturating_sub(compacted.next_multiple_of(256))
                        >= MIN_AUTO_COMPACT_SAVINGS
                {
                    ready.push((console_va, existing, compacted, true, seq, sub));
                } else if existing.arena_kind == ArenaKind::Staging
                    && existing.arena_slot.is_some()
                    && BlasArena::stats(&BLAS_ARENA).0 >= 2
                {
                    // Keep `BLAS_ARENA` (staging) pure ephemeral once >1 chunk
                    // is live: promote non-shrinking static BLASes to
                    // `COMPACT_ARENA` via CLONE so extra staging chunks drain.
                    let sz = existing.size;
                    ready.push((console_va, existing, sz, false, seq, sub));
                }
            }
        }
        if ready.is_empty() {
            return;
        }
        let mut published: Vec<(u64, Arc<HostAs>, Arc<HostAs>)> = Vec::with_capacity(ready.len());
        let mut new_bufs: Vec<ID3D12Resource> = Vec::with_capacity(ready.len());
        let mut saved_bytes = 0u64;
        for (console_va, existing, target_size, do_compact, req_seq, req_sub) in ready {
            let Some(_lease) = AsLease::try_acquire_exclusive(&existing) else {
                continue;
            };
            if !compact_gen_matches(&existing, req_seq, req_sub) {
                continue;
            }
            let still_current = self
                .as_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&console_va)
                .is_some_and(|cur| Arc::ptr_eq(cur, &existing));
            if !still_current {
                continue;
            }
            let compact_need = target_size.next_multiple_of(256);
            let new_flags = existing.base_flags & !(ALLOW_COMPACT | ALLOW_UPDATE);
            let Some(new_as) = self.alloc_fresh_blas_inner(
                console_va,
                compact_need,
                false,
                new_flags,
                0,
                existing.geom_keys.clone(),
                existing.num_descs,
                true,
                false,
            ) else {
                continue;
            };
            list.keep(&existing.buffer);
            list.keep(&new_as.buffer);
            let copy_mode = if do_compact {
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT
            } else {
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE
            };
            // SAFETY: open `list4`, `existing` completed with `ALLOW_COMPACTION`
            // (or is a valid live BLAS for CLONE), `new_as.size >= target_size`,
            // and both buffers are kept alive on `list`.
            unsafe {
                list4.CopyRaytracingAccelerationStructure(
                    new_as.gpu_va,
                    existing.gpu_va,
                    copy_mode,
                );
            }
            saved_bytes += existing.size.saturating_sub(new_as.size);
            if !new_bufs.iter().any(|b| b.as_raw() == new_as.buffer.as_raw()) {
                new_bufs.push(new_as.buffer.clone());
            }
            published.push((console_va, existing, new_as.0.clone()));
        }
        if published.is_empty() {
            return;
        }
        if let Some(list7) = self.enhanced_list7(list) {
            // SAFETY: all `new_bufs` remain live across `buf_barrier` and `emit_buffer_barriers`.
            unsafe {
                let barriers: Vec<D3D12_BUFFER_BARRIER> = new_bufs
                    .iter()
                    .map(|buf| {
                        buf_barrier(
                            buf,
                            D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
                            SYNC_AS_READ,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                        )
                    })
                    .collect();
                emit_buffer_barriers(&list7, &barriers);
            }
        } else if scoped_rt_barriers_enabled() {
            let refs: Vec<&ID3D12Resource> = new_bufs.iter().collect();
            // SAFETY: open `list4`, all `new_bufs` live and kept on `list`.
            unsafe {
                let barriers = legacy_uav_barriers(&refs);
                list4.ResourceBarrier(&barriers);
            }
        } else {
            let uav_barrier = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                ..Default::default()
            };
            // SAFETY: open `list4`.
            unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        }
        let n = published.len() as u64;
        STATS[4].fetch_add(n, Ordering::Relaxed);
        STATS[24].fetch_add(n, Ordering::Relaxed);
        STATS[25].fetch_add(saved_bytes, Ordering::Relaxed);
        list.defer_host(move || {
            if let Some(mgr) = manager() {
                mgr.publish_compacted_blas_batch(published.clone());
            }
        });
    }

    /// Incrementally evacuates sparse (`>= 75%` free, `<= 2 MiB` live out of
    /// `8 MiB`) chunks in `COMPACT_ARENA` and `UPDATE_ARENA` using GPU
    /// `COPY_MODE_CLONE` (throttled to `<= 24` BLASes / `<= 2 MiB` per frame,
    /// `< 0.05 ms` GPU cost). Once a draining chunk's survivors swap out via
    /// [`Self::publish_compacted_blas_batch`] and retire, the empty `8 MiB`
    /// buffer is returned to DXGI.
    fn defrag_sparse_arenas(&self, list: &HostList, list4: &ID3D12GraphicsCommandList4) {
        if !blas_arena_enabled() {
            return;
        }
        const MIN_SPARSE_FREE_BYTES: u64 = BLAS_ARENA_BYTES / 2;
        const MAX_DEFRAG_PER_FRAME: usize = 24;
        const MAX_DEFRAG_BYTES_PER_FRAME: u64 = 2 << 20;

        // Always keep `UPDATE_DRAIN_CHUNK` fresh so active `PERFORM_UPDATE`
        // refits natively relocate out of sparse `UPDATE_ARENA` chunks for free.
        let update_victim = BlasArena::pick_draining_chunk(&UPDATE_ARENA, MIN_SPARSE_FREE_BYTES);
        UPDATE_DRAIN_CHUNK.store(update_victim.unwrap_or(usize::MAX), Ordering::Relaxed);

        let compact_victim = BlasArena::pick_draining_chunk(&COMPACT_ARENA, MIN_SPARSE_FREE_BYTES);
        let (target_kind, victim_chunk) = if let Some(c) = compact_victim {
            (ArenaKind::Compact, c)
        } else if let Some(u) = update_victim {
            (ArenaKind::Update, u)
        } else {
            return;
        };

        // Collect up to `MAX_DEFRAG_PER_FRAME` / `2 MiB` of exclusive, idle,
        // submitted survivors residing in `victim_chunk`.
        let mut victims: Vec<(u64, AsLease)> = Vec::new();
        let mut bytes_queued = 0u64;
        {
            let map = self
                .submitted_blas_map
                .read()
                .unwrap_or_else(|e| e.into_inner());
            for (&console_va, entry) in map.iter() {
                if victims.len() >= MAX_DEFRAG_PER_FRAME
                    || bytes_queued >= MAX_DEFRAG_BYTES_PER_FRAME
                {
                    break;
                }
                if entry.kind != AsKind::Blas
                    || entry.arena_kind != target_kind
                    || !entry.arena_slot.is_some_and(|(c, _)| c == victim_chunk)
                    || !entry.submitted.load(Ordering::Acquire)
                    || entry.shared_copy.load(Ordering::Acquire)
                {
                    continue;
                }
                if let Some(lease) = AsLease::try_acquire_exclusive(entry) {
                    bytes_queued = bytes_queued.saturating_add(entry.size);
                    victims.push((console_va, lease));
                }
            }
        }
        if victims.is_empty() {
            return;
        }

        let compact_dest = target_kind == ArenaKind::Compact;
        let mut published: Vec<(u64, Arc<HostAs>, Arc<HostAs>)> = Vec::with_capacity(victims.len());
        let mut new_bufs: Vec<ID3D12Resource> = Vec::with_capacity(victims.len());
        for (console_va, existing_lease) in victims {
            let existing = existing_lease.0.clone();
            let still_current = self
                .as_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&console_va)
                .is_some_and(|cur| Arc::ptr_eq(cur, &existing));
            if !still_current {
                continue;
            }
            let Some(new_as) = self.alloc_fresh_blas_inner(
                console_va,
                existing.size,
                existing.allow_update,
                existing.base_flags,
                existing.update_scratch,
                existing.geom_keys.clone(),
                existing.num_descs,
                compact_dest,
                false,
            ) else {
                continue;
            };
            list.keep(&existing.buffer);
            list.keep(&new_as.buffer);
            // SAFETY: open `list4`, `existing` is submitted and exclusively
            // leased (`recording_use == 1`), `new_as.size >= existing.size`,
            // `new_as` is in a non-draining chunk (`dst != src`), and both
            // buffers are kept alive on `list`.
            unsafe {
                list4.CopyRaytracingAccelerationStructure(
                    new_as.gpu_va,
                    existing.gpu_va,
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE,
                );
            }
            if !new_bufs.iter().any(|b| b.as_raw() == new_as.buffer.as_raw()) {
                new_bufs.push(new_as.buffer.clone());
            }
            published.push((console_va, existing, new_as.0.clone()));
            drop(existing_lease);
        }
        if published.is_empty() {
            return;
        }
        if let Some(list7) = self.enhanced_list7(list) {
            // SAFETY: all `new_bufs` remain live across `buf_barrier` and `emit_buffer_barriers`.
            unsafe {
                let barriers: Vec<D3D12_BUFFER_BARRIER> = new_bufs
                    .iter()
                    .map(|buf| {
                        buf_barrier(
                            buf,
                            D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
                            SYNC_AS_READ,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                        )
                    })
                    .collect();
                emit_buffer_barriers(&list7, &barriers);
            }
        } else if scoped_rt_barriers_enabled() {
            let refs: Vec<&ID3D12Resource> = new_bufs.iter().collect();
            // SAFETY: open `list4`, all `new_bufs` live and kept on `list`.
            unsafe {
                let barriers = legacy_uav_barriers(&refs);
                list4.ResourceBarrier(&barriers);
            }
        } else {
            let uav_barrier = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                ..Default::default()
            };
            // SAFETY: open `list4`.
            unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        }
        list.defer_host(move || {
            if let Some(mgr) = manager() {
                mgr.publish_compacted_blas_batch(published.clone());
            }
        });
    }

    fn execute_copy(&self, list: &HostList, dest: u64, src: u64, mode: u32) {
        if dest == 0 || src == 0 || dest == src {
            return;
        }
        // Hardware BLAS compaction when the title requests `COPY_MODE_COMPACT` (1)
        // and our `compact_rb` readback from `emit_postbuild_batch` has finished on
        // the GPU with >= 10% size savings. Compaction shrinks static BVH VRAM and
        // packs nodes tightly for RTX RT-core L1/L2 cache traversal.
        const COMPACT_MODE: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32;
        const ALLOW_COMPACT: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
        const ALLOW_UPDATE: i32 =
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
        if mode == COMPACT_MODE && compact_enabled() {
            let candidate = {
                let map = self.as_map.read().unwrap_or_else(|e| e.into_inner());
                map.get(&src).cloned()
            };
            if let Some(existing) = candidate
                && existing.kind == AsKind::Blas
                && (existing.base_flags & ALLOW_COMPACT) != 0
            {
                let seq = existing.compact_seq.load(Ordering::Acquire);
                let sub = existing.compact_sub.load(Ordering::Acquire);
                let (_, finished) = crate::host::submissions();
                if seq != 0
                    && sub != 0
                    && finished >= sub
                    && self.compact_next.load(Ordering::Acquire).saturating_sub(seq)
                        < (COMPACT_SLOTS as u64 - 256)
                {
                    let rb_ptr = {
                        let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                        pool.compact_rb.as_ref().map(|(_, p)| *p)
                    };
                    if let Some(ptr) = rb_ptr {
                        let slot = (seq as usize) & (COMPACT_SLOTS - 1);
                        // SAFETY: `pool.compact_rb` is persistently mapped for the lifetime of
                        // `HwRtManager`, `slot < COMPACT_SLOTS`, `finished >= sub` guarantees
                        // GPU write completion, and the ring distance check prevents wraparound.
                        let compacted = unsafe { std::ptr::read_volatile(ptr.add(slot)) };
                        if compacted >= 256
                            && compacted <= existing.size
                            && compacted.saturating_mul(10) <= existing.size.saturating_mul(9)
                            && let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>()
                            && let Some(_lease) = AsLease::try_acquire_exclusive(&existing)
                            && compact_gen_matches(&existing, seq, sub)
                        {
                            let compact_need = compacted.next_multiple_of(256);
                            let new_flags = existing.base_flags & !(ALLOW_COMPACT | ALLOW_UPDATE);
                            if let Some(new_as) = self.alloc_fresh_blas(
                                dest,
                                compact_need,
                                false,
                                new_flags,
                                0,
                                existing.geom_keys.clone(),
                                existing.num_descs,
                                true,
                            ) {
                                list.keep(&existing.buffer);
                                list.keep(&new_as.buffer);
                                #[cfg(feature = "diagnostics")]
                                let wbi_tok = list.wbi_begin(|| {
                                    format!(
                                        "hwrt_compact src={src:#x} dst={dest:#x} {}->{}",
                                        existing.size, new_as.size
                                    )
                                });
                                // SAFETY: open list4, `existing` was built with `ALLOW_COMPACTION`
                                // and completed (`finished >= sub`), `new_as.size >= compacted`,
                                // and both buffers are kept alive on `list`.
                                unsafe {
                                    list4.CopyRaytracingAccelerationStructure(
                                        new_as.gpu_va,
                                        existing.gpu_va,
                                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
                                    );
                                }
                                if let Some(list7) = self.enhanced_list7(list) {
                                    // SAFETY: `new_as.buffer` stays live through `emit_buffer_barriers`.
                                    unsafe {
                                        let barrier = buf_barrier(
                                            &new_as.buffer,
                                            D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
                                            SYNC_AS_READ,
                                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
                                        );
                                        emit_buffer_barriers(&list7, &[barrier]);
                                    }
                                } else {
                                    let uav_barrier = D3D12_RESOURCE_BARRIER {
                                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                            UAV: std::mem::ManuallyDrop::new(
                                                D3D12_RESOURCE_UAV_BARRIER {
                                                    // SAFETY: non-owning borrow; `new_as` outlives call.
                                                    pResource: unsafe {
                                                        std::mem::transmute_copy(&new_as.buffer)
                                                    },
                                                },
                                            ),
                                        },
                                    };
                                    // SAFETY: open list4, live resource.
                                    unsafe { list4.ResourceBarrier(&[uav_barrier]) };
                                }
                                #[cfg(feature = "diagnostics")]
                                list.wbi_end(wbi_tok);
                                STATS[4].fetch_add(1, Ordering::Relaxed);
                                STATS[24].fetch_add(1, Ordering::Relaxed);
                                STATS[25].fetch_add(
                                    existing.size.saturating_sub(new_as.size),
                                    Ordering::Relaxed,
                                );
                                let published = new_as.0.clone();
                                list.defer_host(move || {
                                    if let Some(mgr) = manager() {
                                        mgr.publish_blas_batch(vec![(dest, published.clone())]);
                                    }
                                });
                                if idle_ms() > 0 {
                                    let mut recipes =
                                        self.recipes.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(mut r) = recipes.get(&src).cloned() {
                                        r.dest_va = dest;
                                        recipes.insert(dest, r);
                                    }
                                }
                                return;
                            }
                        }
                    }
                }
            }
        }
        // Recording-time BLAS copy fallback: mark `shared_copy` so neither `src` nor
        // `dest` can be mutated in place later, and defer publication into
        // `submitted_blas_map` until submission order.
        let blas_src = {
            let mut map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&src).cloned() {
                existing.shared_copy.store(true, Ordering::Release);
                map.insert(dest, existing.clone());
                STATS[4].fetch_add(1, Ordering::Relaxed);
                Some(existing)
            } else {
                None
            }
        };
        if let Some(existing) = blas_src {
            list.keep(&existing.buffer);
            list.defer_host(move || {
                let Some(mgr) = manager() else { return };
                let mut held_tlases = Vec::new();
                let mut published_dest = false;
                let overwritten = {
                    let mut map = mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner());
                    let chosen = map
                        .get(&src)
                        .cloned()
                        .or_else(|| existing.submitted.load(Ordering::Acquire).then(|| existing.clone()));
                    if let Some(chosen) = chosen {
                        chosen.shared_copy.store(true, Ordering::Release);
                        let gpu_va = chosen.gpu_va;
                        let prev = map.insert(dest, chosen.clone());
                        mgr.table_delta
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .note_insert(dest, gpu_va);
                        mgr.as_map_version.fetch_add(1, Ordering::Release);
                        published_dest = true;
                        let old = prev.filter(|old| !Arc::ptr_eq(old, &chosen));
                        if let Some(ref old) = old {
                            old.let_go.store(check::REPLACED, Ordering::Relaxed);
                            held_tlases = mgr.hold_for_live_tlases_locked(std::slice::from_ref(old));
                        }
                        old
                    } else {
                        None
                    }
                };
                drop(held_tlases);
                drop(overwritten);
                if published_dest {
                    mgr.settle_awaited_tlases(std::slice::from_ref(&dest));
                }
            });
            if idle_ms() > 0 {
                let mut recipes = self.recipes.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(mut r) = recipes.get(&src).cloned() {
                    r.dest_va = dest;
                    recipes.insert(dest, r);
                }
            }
            return;
        }
        // TLAS copy (rare): alias in `tlas_map` and retire any overwritten TLAS
        // so its graveyard outlives in-flight traces.
        let overwritten_tlas = {
            let mut map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&src).cloned() {
                existing.shared_copy.store(true, Ordering::Release);
                list.keep(&existing.buffer);
                STATS[4].fetch_add(1, Ordering::Relaxed);
                let prev = map
                    .insert(dest, existing.clone())
                    .filter(|old| !Arc::ptr_eq(old, &existing));
                TLAS_MAP_EPOCH.fetch_add(1, Ordering::Release);
                if let Some(ref old) = prev {
                    self.record_replaced_tlas_locked(old);
                }
                prev
            } else {
                None
            }
        };
        if let Some(old) = overwritten_tlas {
            retire(old);
        }
    }
}

fn manager() -> Option<&'static HwRtManager> {
    static MGR: OnceLock<Option<HwRtManager>> = OnceLock::new();
    MGR.get_or_init(|| {
        let host = hardware_rt_host()
            .inspect_err(|reason| tracing::warn!(reason = *reason, "hwrt: hardware RT unavailable"))
            .ok()?;
        HwRtManager::new(&host.device)
            .inspect_err(|e| tracing::warn!(error = %e, "hwrt: failed to initialize DXR 1.1 manager"))
            .ok()
    })
    .as_ref()
}

// ---------------------------------------------------------------------------
// Public API for `victory-hle` (`XboxBvhBuilder.dll`) and `victory-gpu`
// ---------------------------------------------------------------------------

/// `XboxBvhBuilder::GetRaytracingAccelerationStructurePrebuildInfo`.
pub fn prebuild_info(
    inputs: *const XboxBuildInputs,
    _stream_desc: *const u8,
    out: *mut XboxPrebuildInfo,
) {
    if out.is_null() {
        return;
    }
    // SAFETY: checked non-null out pointer.
    let out = unsafe { &mut *out };
    *out = XboxPrebuildInfo {
        result_data_max_size: 256,
        scratch_data_size: 256,
        update_scratch_data_size: 256,
    };
    if inputs.is_null() {
        return;
    }
    let Some(mgr) = manager() else { return };
    // SAFETY: checked non-null inputs.
    let inp = unsafe { inputs.read_unaligned() };
    let mut host_geoms = Vec::new();
    let host_inputs = if inp.kind == 0 {
        D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: pc_build_flags(inp.flags, false, true),
            NumDescs: inp.num_descs,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        }
    } else {
        // SAFETY: title passed valid geometry descriptors for `num_descs`.
        let geoms = unsafe { read_geometries(&inp) };
        host_geoms.reserve(geoms.len());
        for g in geoms {
            match g {
                OwnedGeometry::Triangles {
                    flags,
                    transform3x4,
                    index_format,
                    vertex_format,
                    index_count,
                    vertex_count,
                    vertex_stride,
                    ..
                } => {
                    let vfmt = pc_vertex_format(vertex_format);
                    if dxr_vertex_align(vfmt).is_none() || vertex_count == 0 {
                        continue;
                    }
                    let ifmt_raw = pc_index_format(index_format);
                    let (ifmt, icount) = if index_count > 0 {
                        if !matches!(ifmt_raw, DXGI_FORMAT_R16_UINT | DXGI_FORMAT_R32_UINT) {
                            continue;
                        }
                        (ifmt_raw, (index_count / 3) * 3)
                    } else {
                        (DXGI_FORMAT_UNKNOWN, 0)
                    };
                    host_geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
                        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                                // Only non-zero vs zero matters for prebuild sizing.
                                Transform3x4: if transform3x4 != 0 { 16 } else { 0 },
                                IndexFormat: ifmt,
                                VertexFormat: vfmt,
                                IndexCount: icount,
                                VertexCount: vertex_count,
                                IndexBuffer: 0,
                                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                    StartAddress: 0,
                                    StrideInBytes: if vertex_format == ROCKSTAR_QUANT24_VFMT {
                                        12
                                    } else {
                                        (vertex_stride & 0x7FFF).max(format_bytes(vfmt))
                                    },
                                },
                            },
                        },
                    });
                }
                OwnedGeometry::Aabbs {
                    flags,
                    count,
                    stride,
                    ..
                } => {
                    if count == 0 || stride < 24 {
                        continue;
                    }
                    host_geoms.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
                        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32),
                        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                            AABBs: D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                                AABBCount: count,
                                AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                                    StartAddress: 0,
                                    StrideInBytes: stride,
                                },
                            },
                        },
                    });
                }
            }
        }
        if host_geoms.is_empty() {
            return;
        }
        D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: pc_build_flags(inp.flags, false, false),
            NumDescs: host_geoms.len() as u32,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: host_geoms.as_ptr(),
            },
        }
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid inputs and out pointer.
    unsafe { mgr.device5.GetRaytracingAccelerationStructurePrebuildInfo(&host_inputs, &mut info) };
    // Return aligned sizes; keep title scratch tiny since host manages its own VRAM scratch.
    out.result_data_max_size = info.ResultDataMaxSizeInBytes.max(256).next_multiple_of(256);
    out.scratch_data_size = 256;
    out.update_scratch_data_size = 256;
}

/// `XboxBvhBuilder::BuildRaytracingAccelerationStructureBatched2X`.
pub fn build_batched2(list: This, num_descs: u32, descs: *const XboxBatchedBuildDesc2) {
    if list.is_null() || descs.is_null() || num_descs == 0 {
        return;
    }
    let mut builds = Vec::with_capacity(num_descs as usize);
    for i in 0..num_descs as usize {
        // SAFETY: title passed `num_descs` descriptors.
        let d = unsafe { descs.add(i).read_unaligned() };
        let is_tlas = d.desc.inputs.kind == 0;
        // SAFETY: valid geometry array when BLAS.
        let geometries = unsafe { read_geometries(&d.desc.inputs) };
        let mut postbuild = Vec::new();
        if d.num_postbuild_info_descs > 0 && !d.postbuild_info_descs.is_null() {
            for j in 0..d.num_postbuild_info_descs as usize {
                // SAFETY: title passed `num_postbuild_info_descs` descriptors.
                let p = unsafe { d.postbuild_info_descs.add(j).read_unaligned() };
                postbuild.push((p.dest_buffer, p.info_type));
            }
        }
        builds.push(OwnedBuild {
            dest_va: d.desc.dest_va,
            source_va: d.desc.source_va,
            is_tlas,
            is_rehydrate: false,
            flags: d.desc.inputs.flags,
            num_descs: d.desc.inputs.num_descs,
            instance_descs_va: if is_tlas { d.desc.inputs.descs } else { 0 },
            geometries,
            postbuild,
        });
    }
    crate::list::record_hwrt(list, HwRtOp::Build(builds));
}

/// `XboxBvhBuilder::BuildRaytracingAccelerationStructure`.
pub fn build_single(
    list: This,
    desc: *const XboxBuildDesc,
    num_postbuild: u32,
    postbuild: *const XboxPostbuildDesc,
) {
    if list.is_null() || desc.is_null() {
        return;
    }
    // SAFETY: checked non-null.
    let d = unsafe { desc.read_unaligned() };
    let batched = XboxBatchedBuildDesc2 {
        desc: d,
        num_postbuild_info_descs: num_postbuild,
        _pad: 0,
        postbuild_info_descs: postbuild,
        stream_desc: [0, 0],
    };
    build_batched2(list, 1, &batched);
}

/// `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatched2X` (and `BatchedX`).
pub fn rehydrate_batched2(
    list: This,
    num_descs: u32,
    descs: *const XboxBuildDesc,
    _src_vas: *const u64,
) -> HRESULT {
    if list.is_null() || (num_descs > 0 && descs.is_null()) {
        return E_INVALIDARG;
    }
    if num_descs == 0 {
        return S_OK;
    }
    let mut builds = Vec::with_capacity(num_descs as usize);
    for i in 0..num_descs as usize {
        // SAFETY: title passed `num_descs` descriptors.
        let d = unsafe { descs.add(i).read_unaligned() };
        // SAFETY: rehydration descriptors contain full `D3D12_RAYTRACING_GEOMETRY_DESC` buffers!
        let geometries = unsafe { read_geometries(&d.inputs) };
        builds.push(OwnedBuild {
            dest_va: d.dest_va,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: true,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: d.inputs.num_descs,
            instance_descs_va: 0,
            geometries,
            postbuild: Vec::new(),
        });
    }
    STATS[3].fetch_add(u64::from(num_descs), Ordering::Relaxed);
    crate::list::record_hwrt(list, HwRtOp::Build(builds));
    S_OK
}

/// `XboxBvhBuilder::CopyRaytracingAccelerationStructure`.
pub fn copy_as(list: This, dest_va: u64, src_va: u64, mode: u32) {
    if list.is_null() || dest_va == 0 || src_va == 0 {
        return;
    }
    crate::list::record_hwrt(
        list,
        HwRtOp::Copy {
            dest: dest_va,
            src: src_va,
            mode,
        },
    );
}

/// Executes a recorded `HwRtOp` on a real `HostList` (called directly or by `list::thin`).
pub(crate) fn execute_op(list: &HostList, state: &mut crate::draw::State, op: HwRtOp) {
    let Some(mgr) = manager() else { return };
    match op {
        HwRtOp::Build(builds) => {
            let mut i = 0;
            while i < builds.len() {
                if builds[i].is_tlas {
                    mgr.execute_build(list, state, &builds[i]);
                    i += 1;
                } else {
                    let start = i;
                    while i < builds.len() && !builds[i].is_tlas {
                        i += 1;
                    }
                    mgr.keep_recipes(&builds[start..i]);
                    mgr.execute_blas_batch(list, &builds[start..i]);
                }
            }
        }
        HwRtOp::Copy { dest, src, mode } => mgr.execute_copy(list, dest, src, mode),
    }
}

/// Monotonic epoch bumped on every `tlas_map` insert/remove/evict so `draw::State`
/// can safely cache `(console_va -> host_tlas_gpu_va)` per command list without
/// locking `tlas_map` on repeated HWRT draws.
static TLAS_MAP_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) fn tlas_map_epoch() -> u64 {
    TLAS_MAP_EPOCH.load(Ordering::Acquire)
}

/// Returns the host DXR TLAS GPU VA for `console_tlas_va` (keeping its buffer
/// alive on `list`), or the valid empty dummy TLAS if not built yet.
pub(crate) fn tlas_gpu_va(list: &HostList, console_tlas_va: u64) -> u64 {
    let Some(mgr) = manager() else { return 0 };
    if console_tlas_va != 0 {
        let map = mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&console_tlas_va) {
            STATS[6].fetch_add(1, Ordering::Relaxed);
            entry.traced_us.fetch_max(crate::host::now_us(), Ordering::Relaxed);
            list.keep_resource(&entry.buffer);
            return entry.gpu_va;
        }
        STATS[7].fetch_add(1, Ordering::Relaxed);
    }
    list.keep_resource(&mgr.empty_tlas.buffer);
    mgr.empty_tlas.gpu_va
}

/// Returns `(host_tlas_gpu_va, kept_resource)` for a host descriptor heap SRV.
pub(crate) fn tlas_for_descriptor(console_tlas_va: u64) -> Option<(u64, ID3D12Resource)> {
    let mgr = manager()?;
    if console_tlas_va != 0 {
        let map = mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&console_tlas_va) {
            STATS[6].fetch_add(1, Ordering::Relaxed);
            entry.traced_us.fetch_max(crate::host::now_us(), Ordering::Relaxed);
            return Some((entry.gpu_va, entry.buffer.clone()));
        }
        STATS[7].fetch_add(1, Ordering::Relaxed);
    }
    Some((mgr.empty_tlas.gpu_va, mgr.empty_tlas.buffer.clone()))
}

/// Whether the title releasing a buffer lets go of the acceleration structures
/// and decoded index buffers kept for the memory it covered
/// (`VICTORY_HW_RT_EVICT=0`: kept, as before 2026-11-30).
fn evict_on_release() -> bool {
    crate::toggled!("VICTORY_HW_RT_EVICT")
}

/// The title released a buffer resource over `[at, at + len)` (see `Resource`'s
/// drop): the structures built into it are gone with it.
///
/// 2026-11-30: before this only memory the title gave back with `xmem` evicted
/// anything, and the title never gives its streaming memory back: in a drive
/// the host structures of everything passed stayed (20k, 17 GB of a 16 GB card
/// in use after 15 minutes, textures waiting for room and DLSS refused). The
/// same hook as maren-halv/VIctory-DXR's `evict_range` (`shadow::unregister`).
pub(crate) fn title_buffer_released(at: usize, len: usize) {
    if requested() && evict_on_release() {
        title_memory_freed(at, len);
    }
}

/// Evicts any host acceleration structures keyed inside `[at, at + len)` when
/// the title frees or unmaps that memory.
pub(crate) fn title_memory_freed(at: usize, len: usize) {
    if len == 0 || !requested() {
        return;
    }
    let Some(mgr) = manager() else { return };
    let lo = at as u64;
    let hi = lo.saturating_add(len as u64);
    // Most releases cover nothing of ours: look under the read locks first.
    let any_rec = mgr
        .as_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range(lo..hi)
        .next()
        .is_some();
    let any_sub = mgr
        .submitted_blas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range(lo..hi)
        .next()
        .is_some();
    let any_tlas = mgr
        .tlas_map
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range(lo..hi)
        .next()
        .is_some();
    let any_ib = mgr
        .decoded_ibs
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range((lo, 0, 0, false)..(hi, 0, 0, false))
        .next()
        .is_some();
    let any_vib = mgr
        .validated_ibs
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .range((lo, 0, i32::MIN)..(hi, 0, i32::MIN))
        .next()
        .is_some();
    if !(any_rec || any_sub || any_tlas || any_ib || any_vib) {
        // Still drop any stale recipes for freed memory if idle eviction is on.
        if idle_ms() > 0 {
            let mut recipes = mgr.recipes.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<u64> = recipes.range(lo..hi).map(|(&va, _)| va).collect();
            for va in keys {
                recipes.remove(&va);
            }
        }
        return;
    }
    STATS[15].fetch_add(1, Ordering::Relaxed);
    // Dropped after the locks (each `HostAs` and `DecodedIb` retires its buffer).
    let mut gone_blas: Vec<Arc<HostAs>> = Vec::new();
    let mut gone_tlas: Vec<Arc<HostAs>> = Vec::new();
    let mut gone_ibs: Vec<Arc<DecodedIb>> = Vec::new();
    let mut seen_blas = HashSet::new();
    let mut blas_gone = false;
    if any_rec {
        let mut map = mgr.as_map.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<u64> = map.range(lo..hi).map(|(&va, _)| va).collect();
        for va in keys {
            if let Some(entry) = map.remove(&va)
                && entry.submitted.load(Ordering::Acquire)
                && seen_blas.insert(entry.gpu_va)
            {
                entry.let_go.store(check::TITLE, Ordering::Relaxed);
                gone_blas.push(entry);
            }
        }
    }
    if any_sub {
        let mut map = mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<u64> = map.range(lo..hi).map(|(&va, _)| va).collect();
        for va in keys {
            if let Some(entry) = map.remove(&va) {
                blas_gone = true;
                entry.let_go.store(check::TITLE, Ordering::Relaxed);
                if seen_blas.insert(entry.gpu_va) {
                    gone_blas.push(entry);
                }
            }
        }
        if blas_gone {
            mgr.table_delta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .note_evict();
            mgr.as_map_version.fetch_add(1, Ordering::Release);
        }
    }
    if any_tlas {
        let mut map = mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<u64> = map.range(lo..hi).map(|(&va, _)| va).collect();
        for va in keys {
            if let Some(entry) = map.remove(&va) {
                TLAS_MAP_EPOCH.fetch_add(1, Ordering::Release);
                entry.let_go.store(check::TITLE, Ordering::Relaxed);
                mgr.record_replaced_tlas_locked(&entry);
                gone_tlas.push(entry);
            }
        }
    }
    if any_ib {
        let mut ibs = mgr.decoded_ibs.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<_> = ibs
            .range((lo, 0, 0, false)..(hi, 0, 0, false))
            .map(|(&k, _)| k)
            .collect();
        gone_ibs.extend(keys.iter().filter_map(|k| ibs.remove(k)));
    }
    if any_vib {
        let mut vibs = mgr.validated_ibs.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<_> = vibs
            .range((lo, 0, i32::MIN)..(hi, 0, i32::MIN))
            .map(|(&k, _)| k)
            .collect();
        for k in keys {
            vibs.remove(&k);
        }
    }
    if idle_ms() > 0 {
        let mut recipes = mgr.recipes.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<u64> = recipes.range(lo..hi).map(|(&va, _)| va).collect();
        for va in keys {
            recipes.remove(&va);
        }
    }
    let total_gone = gone_blas.len() + gone_tlas.len();
    if total_gone > 0 {
        STATS[5].fetch_add(total_gone as u64, Ordering::Relaxed);
        // Bytes let go: a structure copied under another key keeps its buffer.
        let bytes: u64 = gone_blas
            .iter()
            .chain(gone_tlas.iter())
            .filter(|&entry| Arc::strong_count(entry) == 1)
            .map(|entry| entry.size)
            .sum();
        STATS[14].fetch_add(bytes, Ordering::Relaxed);
    }
    // A TLAS built before the release may still name these BLASes until rebuilt.
    mgr.hold_for_tlases(gone_blas);
    // Keep evicted TLASes (and their graveyards) alive past in-flight submissions.
    if !gone_tlas.is_empty() {
        retire(gone_tlas);
    }
    drop(gone_ibs);
}

/// Whether a let-go BLAS named again is looked for (`VICTORY_HW_RT_CHECK=1`,
/// off unless asked for): see [`check`].
fn check_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| requested() && crate::asked_for!("VICTORY_HW_RT_CHECK"))
}

/// What [`check`] has found so far, for the report of a removed device (empty
/// with the check off).
pub(crate) fn check_summary() -> String {
    if check_on() { check::summary() } else { String::new() }
}

/// `VICTORY_HW_RT_CHECK=1`: whether a BLAS we let go is still named by a TLAS
/// the title goes on tracing, found on the PC as the run goes instead of by
/// running without letting go (`VICTORY_HW_RT_EVICT=0 VICTORY_HW_RT_IDLE_S=0`)
/// until the device is lost or the card's memory runs out.
///
/// Why (memory-rt runs of 2026-11-30 and 12-01, RTX 4090 D): four removed
/// devices 3 to 20 minutes in, no page fault and no breadcrumb in the
/// device-removed data, no timeout in the system's log, while the structures
/// were let go 3,000 to 12,000 times and one TLAS was traced 1.47 million
/// times. A trace through a TLAS whose build named a BLAS whose memory went
/// since walks freed memory on the RT cores.
///
/// How: every TLAS build has the host address the remap shader wrote for each
/// instance copied back (16 bytes an instance beside the console address the
/// liveness sampling reads), so what a build named is what the card was given,
/// not what the table offered. Every BLAS leaves a tombstone when its last
/// holder lets it go (its buffer is retired past the submissions running then),
/// with why: idle, the title released its buffer, outgrown, a stale TLAS's
/// graveyard, or held by the next build's list. Each list that binds a TLAS
/// for tracing stamps the TLAS ([`tlas_gpu_va`]; a descriptor-heap view only
/// when the descriptor is written). Two findings, each logged as an error:
/// - a build named a BLAS let go before the build was recorded (the table or
///   the remap is wrong: the card builds over freed memory);
/// - a build named a BLAS, the BLAS was let go, and the TLAS was bound for
///   tracing again before its next build: by how long after (`lag_ms`). The
///   buffer outlives the drop by the submissions then running and about two
///   frames (`retire_resource`, `bury_lag`); a lag past that is a trace into
///   freed memory.
///
/// shortcut: times are when lists are recorded, which threads of ours do out
/// of the card's order; a short lag is a near miss to weigh, not a proof.
mod check;

#[cfg(test)]
#[path = "../tests/unit/hwrt/check_tests.rs"]
mod check_tests;

#[cfg(test)]
#[path = "../tests/unit/hwrt.rs"]
mod tests;
