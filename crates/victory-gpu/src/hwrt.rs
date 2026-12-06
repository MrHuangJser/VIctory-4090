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
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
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

/// Whether `CopyRaytracingAccelerationStructure(..., COMPACT)` executes real
/// hardware BLAS compaction using GPU postbuild `COMPACTED_SIZE` readbacks
/// (on by default; set `VICTORY_HW_RT_COMPACT=0` to fall back to aliasing).
fn compact_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_COMPACT").is_none_or(|v| v != "0"))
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

/// Whether hardware RT is both requested and active on the host GPU.
pub(crate) fn active() -> bool {
    requested() && manager().is_some()
}

// ---------------------------------------------------------------------------
// Xbox GDK / D3D12 DXR ABI structs (verified against XboxBvhBuilder.dll)
// ---------------------------------------------------------------------------

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBuildInputs {
    /// 0 = TOP_LEVEL, 1 = BOTTOM_LEVEL.
    pub kind: u32,
    pub flags: u32,
    pub num_descs: u32,
    /// 0 = ARRAY, 1 = ARRAY_OF_POINTERS.
    pub descs_layout: u32,
    /// `InstanceDescs` (GPU VA) for TLAS, or `pGeometryDescs` / `ppGeometryDescs` for BLAS.
    pub descs: u64,
}
const _: () = assert!(size_of::<XboxBuildInputs>() == 0x18);

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (56 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxGeometryDesc {
    /// 0 = TRIANGLES, 1 = PROCEDURAL_PRIMITIVE_AABBS.
    pub kind: u32,
    pub flags: u32,
    /// Triangles or AABBs payload (48 bytes).
    pub data: [u64; 6],
}
const _: () = assert!(size_of::<XboxGeometryDesc>() == 0x38);

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBuildDesc {
    pub dest_va: u64,
    pub inputs: XboxBuildInputs,
    pub source_va: u64,
    pub scratch_va: u64,
}
const _: () = assert!(size_of::<XboxBuildDesc>() == 0x30);

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxPostbuildDesc {
    pub dest_buffer: u64,
    pub info_type: u32,
    pub _pad: u32,
}
const _: () = assert!(size_of::<XboxPostbuildDesc>() == 0x10);

/// `D3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2` (80 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XboxBatchedBuildDesc2 {
    pub desc: XboxBuildDesc,
    pub num_postbuild_info_descs: u32,
    pub _pad: u32,
    pub postbuild_info_descs: *const XboxPostbuildDesc,
    pub stream_desc: [u64; 2],
}
const _: () = assert!(size_of::<XboxBatchedBuildDesc2>() == 0x50);

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XboxPrebuildInfo {
    pub result_data_max_size: u64,
    pub scratch_data_size: u64,
    pub update_scratch_data_size: u64,
}
const _: () = assert!(size_of::<XboxPrebuildInfo>() == 0x18);

// ---------------------------------------------------------------------------
// Owned recording ops (safe across `VICTORY_THIN=1` worker threads)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) enum OwnedGeometry {
    Triangles {
        flags: u32,
        transform3x4: u64,
        index_format: u32,
        vertex_format: u32,
        index_count: u32,
        vertex_count: u32,
        index_buffer: u64,
        vertex_buffer: u64,
        vertex_stride: u64,
    },
    Aabbs {
        flags: u32,
        count: u64,
        start_address: u64,
        stride: u64,
    },
}

#[derive(Clone)]
pub(crate) struct OwnedBuild {
    pub dest_va: u64,
    pub source_va: u64,
    pub is_tlas: bool,
    pub is_rehydrate: bool,
    pub flags: u32,
    pub num_descs: u32,
    pub instance_descs_va: u64,
    pub geometries: Vec<OwnedGeometry>,
    pub postbuild: Vec<(u64, u32)>,
}

pub(crate) enum HwRtOp {
    Build(Vec<OwnedBuild>),
    Copy { dest: u64, src: u64, mode: u32 },
}

/// Converts a slice of `XboxGeometryDesc` (array or array-of-pointers) into
/// owned geometry descriptions.
///
/// # Safety
/// `inputs` must point to valid geometry descriptors for `inputs.num_descs`.
unsafe fn read_geometries(inputs: &XboxBuildInputs) -> Vec<OwnedGeometry> {
    if inputs.kind != 1 || inputs.num_descs == 0 || inputs.descs == 0 {
        return Vec::new();
    }
    let n = inputs.num_descs as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let g = if inputs.descs_layout == 1 {
            // SAFETY: ARRAY_OF_POINTERS layout.
            let ptr = unsafe { *(inputs.descs as *const *const XboxGeometryDesc).add(i) };
            if ptr.is_null() {
                continue;
            }
            // SAFETY: non-null geometry descriptor pointer.
            unsafe { ptr.read_unaligned() }
        } else {
            // SAFETY: contiguous ARRAY layout.
            unsafe { (inputs.descs as *const XboxGeometryDesc).add(i).read_unaligned() }
        };
        if g.kind == 0 {
            let transform3x4 = g.data[0];
            let index_format = g.data[1] as u32;
            let vertex_format = (g.data[1] >> 32) as u32;
            let index_count = g.data[2] as u32;
            let vertex_count = (g.data[2] >> 32) as u32;
            let index_buffer = g.data[3];
            let vertex_buffer = g.data[4];
            let vertex_stride = g.data[5];
            out.push(OwnedGeometry::Triangles {
                flags: g.flags & 0x3,
                transform3x4,
                index_format,
                vertex_format,
                index_count,
                vertex_count,
                index_buffer,
                vertex_buffer,
                vertex_stride,
            });
        } else {
            out.push(OwnedGeometry::Aabbs {
                flags: g.flags & 0x3,
                count: g.data[0],
                start_address: g.data[1],
                stride: g.data[2],
            });
        }
    }
    out
}

/// Whether `pc_build_flags` tunes DXR preference bits (`PREFER_FAST_TRACE` on
/// static BLASes & TLASes, `PREFER_FAST_BUILD` on dynamic updatable BLASes).
/// Off by default; `VICTORY_HW_RT_TUNE_FLAGS=1` opts in for A/B testing.
fn tune_flags_enabled() -> bool {
    crate::asked_for!("VICTORY_HW_RT_TUNE_FLAGS")
}

/// Pure helper for [`pc_build_flags`] so flag-tuning parity can be unit tested.
fn pc_build_flags_with(
    flags: u32,
    want_compaction: bool,
    is_tlas: bool,
    tune: bool,
) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS {
    // PC bits: ALLOW_UPDATE(0x1) | ALLOW_COMPACTION(0x2) | PREFER_FAST_TRACE(0x4)
    //        | PREFER_FAST_BUILD(0x8) | MINIMIZE_MEMORY(0x10) | PERFORM_UPDATE(0x20)
    const ALLOW_UPDATE: u32 = 0x1;
    const PREFER_FAST_TRACE: u32 = 0x4;
    const PREFER_FAST_BUILD: u32 = 0x8;
    const PERFORM_UPDATE: u32 = 0x20;
    let mut f = flags & 0x3F;
    if want_compaction {
        f |= D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0 as u32;
    }
    if tune {
        if is_tlas {
            // TLAS is small (~1,200 instances) and traversed by millions of rays/frame.
            f = (f & !PREFER_FAST_BUILD) | PREFER_FAST_TRACE;
        } else if (f & (ALLOW_UPDATE | PERFORM_UPDATE)) != 0 {
            // Dynamic/skinned BLASes refit ~54 times/frame; deterministic across
            // initial ALLOW_UPDATE build and subsequent PERFORM_UPDATE refits.
            f = (f & !PREFER_FAST_TRACE) | PREFER_FAST_BUILD;
        } else {
            // Immutable static BLASes are built once and traced every frame.
            f = (f & !PREFER_FAST_BUILD) | PREFER_FAST_TRACE;
        }
    } else if (f & PREFER_FAST_TRACE) != 0 && (f & PREFER_FAST_BUILD) != 0 {
        // D3D12 forbids both PREFER_FAST_TRACE and PREFER_FAST_BUILD together.
        f &= !PREFER_FAST_BUILD;
    }
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(f as i32)
}

/// Masks console build flags to PC-valid `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS`.
fn pc_build_flags(
    flags: u32,
    want_compaction: bool,
    is_tlas: bool,
) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS {
    pc_build_flags_with(flags, want_compaction, is_tlas, tune_flags_enabled())
}

/// The title's own XboxBvhBuilder input formats (as its builder's
/// `LoadTriangles` reads them):
/// - `IndexFormat == 53` (`DXGI_FORMAT_R16_TYPELESS`): meshlet-compressed index buffer.
/// - `VertexFormat == 16` (`DXGI_FORMAT_R32G32_FLOAT`): 24-24-16 quantized 3D
///   positions (8 bytes/vertex) with a 32-byte `(bias.xyz, swizzle, scale.xyz)`
///   header at `VertexBuffer.StartAddress - 0x20`.
const ROCKSTAR_MESHLET_IFMT: u32 = 53;
const ROCKSTAR_QUANT24_VFMT: u32 = 16;

fn pc_vertex_format(console_fmt: u32) -> DXGI_FORMAT {
    match crate::resource::pc_format(console_fmt) {
        // D3D12 DXR forbids 4-component float32 and typeless vertex formats;
        // XYZ layout is identical to R32G32B32_FLOAT (and XY to R32G32_FLOAT)
        // with the original stride. Rockstar quant24 (16) is decoded to float3.
        1 | 2 | 5 | ROCKSTAR_QUANT24_VFMT => DXGI_FORMAT_R32G32B32_FLOAT,
        15 => DXGI_FORMAT_R32G32_FLOAT,
        f => DXGI_FORMAT(f as i32),
    }
}

/// Returns the required byte alignment for a DXR 1.1 supported `VertexFormat`,
/// or `None` if `fmt` is not a valid DXR triangle vertex format.
fn dxr_vertex_align(fmt: DXGI_FORMAT) -> Option<u64> {
    match fmt {
        DXGI_FORMAT_R32G32B32_FLOAT
        | DXGI_FORMAT_R32G32_FLOAT
        | DXGI_FORMAT_R10G10B10A2_UNORM => Some(4),
        DXGI_FORMAT_R16G16B16A16_FLOAT
        | DXGI_FORMAT_R16G16_FLOAT
        | DXGI_FORMAT_R16G16B16A16_SNORM
        | DXGI_FORMAT_R16G16_SNORM
        | DXGI_FORMAT_R16G16B16A16_UNORM
        | DXGI_FORMAT_R16G16_UNORM => Some(2),
        DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8_UNORM
        | DXGI_FORMAT_R8G8B8A8_SNORM
        | DXGI_FORMAT_R8G8_SNORM => Some(1),
        _ => None,
    }
}

fn pc_index_format(console_fmt: u32) -> DXGI_FORMAT {
    match crate::resource::pc_format(console_fmt) {
        0 => DXGI_FORMAT_UNKNOWN,
        39 | 42 => DXGI_FORMAT_R32_UINT,
        ROCKSTAR_MESHLET_IFMT | 57 => DXGI_FORMAT_R16_UINT,
        other => DXGI_FORMAT(other as i32),
    }
}

fn format_bytes(fmt: DXGI_FORMAT) -> u64 {
    crate::resource::element(fmt.0 as u32).map_or(12, |(b, _)| b)
}

/// Monotonic epoch bumped whenever title virtual memory is unmapped, remapped,
/// or freed, invalidating per-thread [`readable_len`] committed-region caches.
static READABLE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Invalidates cached [`readable_len`] VirtualQuery extents across all threads.
#[inline]
pub(crate) fn invalidate_readable_cache() {
    READABLE_EPOCH.fetch_add(1, Ordering::Release);
}

#[cfg(not(test))]
const READABLE_CACHE_SLOTS: usize = 16;

#[cfg(not(test))]
struct ReadableCache {
    epoch: u64,
    next: usize,
    /// Verified committed, CPU-readable `[base, end)` extents.
    spans: [(u64, u64); READABLE_CACHE_SLOTS],
}

#[cfg(not(test))]
impl ReadableCache {
    const fn new() -> Self {
        Self {
            epoch: 0,
            next: 0,
            spans: [(0, 0); READABLE_CACHE_SLOTS],
        }
    }

    #[inline]
    fn sync(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.next = 0;
            self.spans = [(0, 0); READABLE_CACHE_SLOTS];
        }
    }

    #[inline]
    fn span_end(&self, addr: u64) -> Option<u64> {
        for &(base, end) in &self.spans {
            if addr >= base && addr < end {
                return Some(end);
            }
        }
        None
    }

    #[inline]
    fn insert(&mut self, base: u64, end: u64) {
        for slot in &mut self.spans {
            if slot.0 <= base && slot.1 >= end && slot.1 > slot.0 {
                return;
            }
            if base <= slot.0 && end >= slot.1 && slot.1 > slot.0 {
                *slot = (base, end);
                return;
            }
        }
        self.spans[self.next] = (base, end);
        self.next = (self.next + 1) & (READABLE_CACHE_SLOTS - 1);
    }
}

#[cfg(not(test))]
thread_local! {
    static READABLE_CACHE: std::cell::RefCell<ReadableCache> = const {
        std::cell::RefCell::new(ReadableCache::new())
    };
}

/// Returns how many contiguous committed, CPU-readable bytes exist starting at
/// `addr` (capped at `max_bytes`).
fn readable_len(addr: u64, max_bytes: u64) -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct MemBasicInfo {
        base_address: usize,
        allocation_base: usize,
        allocation_protect: u32,
        partition_id: u16,
        _pad: u16,
        region_size: usize,
        state: u32,
        protect: u32,
        ty: u32,
        _pad2: u32,
    }
    unsafe extern "system" {
        fn VirtualQuery(
            address: *const std::ffi::c_void,
            buffer: *mut MemBasicInfo,
            length: usize,
        ) -> usize;
    }
    const MEM_COMMIT: u32 = 0x1000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_GUARD: u32 = 0x100;

    if addr == 0 || max_bytes == 0 {
        return 0;
    }
    let end = addr.saturating_add(max_bytes);
    #[cfg(not(test))]
    let epoch_before = READABLE_EPOCH.load(Ordering::Acquire);
    #[cfg(not(test))]
    let mut cur = READABLE_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.sync(epoch_before);
        let mut pos = addr;
        while pos < end {
            match cache.span_end(pos) {
                Some(span_end) if span_end > pos => pos = span_end.min(end),
                _ => break,
            }
        }
        pos
    });
    #[cfg(test)]
    let mut cur = addr;
    if cur >= end {
        return max_bytes;
    }
    let _vq_timer = PerfTimer::start(3);
    // Views the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`) are
    // placeholders to Windows until touched. When soft-view hooks are active,
    // treat soft runs as readable directly in the books (our geometry readers
    // fetch them via `host::read` -> `soft_read`) instead of forcing
    // `watch::materialize` (`MapViewOfFile3` + `UnmapViewOfFile` VAD churn).
    let rem = end.saturating_sub(cur);
    let soft_runs = if crate::watch::soft().is_some() {
        if let (Ok(at), Ok(len)) = (usize::try_from(cur), usize::try_from(rem))
            && at.checked_add(len).is_some()
        {
            crate::watch::soft_runs(at, len)
        } else {
            Vec::new()
        }
    } else {
        crate::watch::materialize(cur as usize, rem as usize);
        Vec::new()
    };
    if !soft_runs.is_empty() {
        let mut s_idx = 0usize;
        while cur < end {
            if s_idx < soft_runs.len() {
                let (s_at, s_len) = soft_runs[s_idx];
                let s_end = (s_at.saturating_add(s_len)) as u64;
                if (s_at as u64) <= cur {
                    cur = cur.max(s_end).min(end);
                    s_idx += 1;
                    continue;
                }
            }
            let gap_end = if s_idx < soft_runs.len() {
                (soft_runs[s_idx].0 as u64).min(end)
            } else {
                end
            };
            let gap_rem = gap_end.saturating_sub(cur);
            if let (Ok(at), Ok(len)) = (usize::try_from(cur), usize::try_from(gap_rem))
                && at.checked_add(len).is_some()
                && let Some(shown) = crate::inplace::shown_bytes(at, len)
                && shown > 0
            {
                cur = cur.saturating_add(shown).min(gap_end);
                if cur >= gap_end {
                    continue;
                }
            }
            if crate::safecopy::on() {
                const OS_PAGE: u64 = 4096;
                let mut ok_gap = true;
                while cur < gap_end {
                    let mut byte = 0u8;
                    // SAFETY: `safecopy::on()` installed the VEH handler; a fault exits cleanly.
                    let ok = unsafe { crate::safecopy::copy(&mut byte, cur as *const u8, 1) };
                    if !ok {
                        ok_gap = false;
                        break;
                    }
                    let next = (cur & !(OS_PAGE - 1)).saturating_add(OS_PAGE);
                    if next <= cur {
                        cur = gap_end;
                        break;
                    }
                    cur = next.min(gap_end);
                }
                if !ok_gap {
                    break;
                }
            } else {
                break;
            }
        }
        return cur.saturating_sub(addr);
    }
    // Lock-free fast path for committed mapped title views (`MAPPED_VIEWS`
    // bitmap in `inplace.rs`), avoiding `VirtualQuery` kernel transitions on
    // every meshlet IB / quant24 VB decode and `sweep_unused` probe.
    if let (Ok(at), Ok(len)) = (usize::try_from(cur), usize::try_from(rem))
        && at.checked_add(len).is_some()
        && let Some(shown) = crate::inplace::shown_bytes(at, len)
        && shown > 0
    {
        cur = cur.saturating_add(shown).min(end);
        if cur >= end {
            return max_bytes;
        }
    }
    // Avoid `VirtualQuery` in title big pools: on Windows, `VirtualQuery` walks
    // page tables to the region's end under the process VAD lock (2-10 ms/call,
    // spiking `vq_ms` to 1.9 s / 5 s during open-world streaming). Probing 1 byte
    // per 4 KiB page via SEH-guarded `safecopy::copy` stays in user space with
    // zero syscalls and zero VAD lock contention.
    if crate::safecopy::on() {
        const OS_PAGE: u64 = 4096;
        #[cfg(not(test))]
        let probe_start = cur;
        while cur < end {
            let mut byte = 0u8;
            // SAFETY: `safecopy::on()` installed the VEH handler; a fault on an
            // unmapped, `PAGE_NOACCESS`, or `PAGE_GUARD` page exits cleanly via
            // `safecopy::failing_exit` returning `false`.
            let ok = unsafe { crate::safecopy::copy(&mut byte, cur as *const u8, 1) };
            if !ok {
                break;
            }
            let next = (cur & !(OS_PAGE - 1)).saturating_add(OS_PAGE);
            if next <= cur {
                cur = end;
                break;
            }
            cur = next.min(end);
        }
        #[cfg(not(test))]
        if cur > probe_start && READABLE_EPOCH.load(Ordering::Acquire) == epoch_before {
            let cache_lo = probe_start & !(OS_PAGE - 1);
            let cache_hi = if cur == end {
                (end.saturating_sub(1) & !(OS_PAGE - 1)).saturating_add(OS_PAGE)
            } else {
                cur & !(OS_PAGE - 1)
            };
            if cache_hi > cache_lo {
                READABLE_CACHE.with(|c| {
                    let mut cache = c.borrow_mut();
                    cache.sync(epoch_before);
                    cache.insert(cache_lo, cache_hi);
                });
            }
        }
        return cur.saturating_sub(addr);
    }
    while cur < end {
        let mut mbi = MemBasicInfo::default();
        // SAFETY: plain VirtualQuery on a process VA.
        let got = unsafe { VirtualQuery(cur as *const std::ffi::c_void, &mut mbi, size_of::<MemBasicInfo>()) };
        if got == 0 || mbi.state != MEM_COMMIT {
            break;
        }
        if (mbi.protect & 0xFF) == PAGE_NOACCESS || (mbi.protect & PAGE_GUARD) != 0 {
            break;
        }
        let next = (mbi.base_address as u64).saturating_add(mbi.region_size as u64);
        if next <= cur {
            break;
        }
        #[cfg(not(test))]
        if READABLE_EPOCH.load(Ordering::Acquire) == epoch_before {
            READABLE_CACHE.with(|c| {
                let mut cache = c.borrow_mut();
                cache.sync(epoch_before);
                cache.insert(mbi.base_address as u64, next);
            });
        }
        cur = next.min(end);
    }
    cur.saturating_sub(addr)
}

fn title_readable(addr: u64, len: u64) -> bool {
    len > 0 && readable_len(addr, len) >= len
}

/// Whether `[addr, addr + len)` overlaps a `VICTORY_SOFT_VIEWS` range that
/// must be read through `host::read` (`soft_read`) instead of raw pointer deref.
#[inline]
fn title_has_soft(addr: u64, len: u64) -> bool {
    crate::watch::soft().is_some()
        && usize::try_from(addr).ok().zip(usize::try_from(len).ok()).is_some_and(|(at, n)| {
            n > 0 && at.checked_add(n).is_some() && !crate::watch::soft_runs(at, n).is_empty()
        })
}

/// Copies `[addr, addr + len)` from title memory (including soft views) into
/// `dst`, returning `true` when all `len` bytes were read cleanly.
#[inline]
fn read_title_into(addr: u64, len: usize, dst: &mut Vec<u8>) -> bool {
    dst.resize(len, 0);
    if len == 0 {
        return true;
    }
    crate::host::read(addr as *const u8, dst.as_mut_ptr(), len)
}

#[inline]
fn align_stage(stage: &mut Vec<u8>) -> u64 {
    let rem = stage.len() & 15;
    if rem != 0 {
        stage.resize(stage.len() + (16 - rem), 0);
    }
    stage.len() as u64
}

/// Decodes a Rockstar meshlet-compressed index buffer (`IndexFormat == 53`,
/// `DXGI_FORMAT_R16_TYPELESS`) into standard `DXGI_FORMAT_R16_UINT` indices
/// appended into `stage`.
///
/// Format (verified against `XboxBvhBuilder.dll::LoadTriangles`):
/// - `[0..4]`: `num_meshlets = w0 & 0x1FFFF`
/// - `[4..8]`: `num_packed_tris = w1`
/// - `[12 .. 12 + num_meshlets*16]`: 16-byte meshlet headers;
///   `base_vi = ((m0 << 2) & 0x10000) | (m1 & 0xFFFF)`
/// - `[packed_tris_off .. packed_tris_off + num_packed_tris*4]`: 4-byte packed
///   triangles `(i0_loc:7, i1_loc:7, i2_loc:7, meshlet_id:11)`
/// - `[vertex_indices_off ..]`: `u16` vertex indices referenced by `base_vi + i_loc`
fn decode_rockstar_meshlet_ib(
    ib_va: u64,
    icount: u32,
    vertex_count: u32,
    flip_winding: bool,
    stage: &mut Vec<u8>,
) -> Option<(u64, u32)> {
    let _mib_timer = PerfTimer::start(2);
    let ib = ib_va & !3;
    let req_tris = icount / 3;
    if ib == 0 || req_tris == 0 || vertex_count == 0 || !title_readable(ib, 12) {
        return None;
    }
    let mut hdr = [0u8; 12];
    if title_has_soft(ib, 12) {
        if !crate::host::read(ib as *const u8, hdr.as_mut_ptr(), 12) {
            return None;
        }
    } else {
        // SAFETY: `title_readable(ib, 12)` verified and not a soft view.
        unsafe { std::ptr::copy_nonoverlapping(ib as *const u8, hdr.as_mut_ptr(), 12) };
    }
    let w0 = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
    let num_meshlets = w0 & 0x1_FFFF;
    let num_packed_tris = w1;
    let tris = req_tris.min(num_packed_tris);
    if num_meshlets == 0 || tris == 0 {
        return None;
    }
    let packed_tris_off = 12u64.checked_add(u64::from(num_meshlets) * 16)?;
    let vertex_indices_off = packed_tris_off.checked_add(u64::from(num_packed_tris) * 4)?;
    if !title_readable(ib, vertex_indices_off) {
        return None;
    }
    let vi_addr = ib.checked_add(vertex_indices_off)?;
    thread_local! {
        static SOFT_HEAD: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        static SOFT_VI: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let head_soft = title_has_soft(ib, vertex_indices_off);
    let head_len = usize::try_from(vertex_indices_off).ok()?;
    if head_soft && !SOFT_HEAD.with_borrow_mut(|buf| read_title_into(ib, head_len, buf)) {
        return None;
    }
    let base_ptr: *const u8 = if head_soft {
        SOFT_HEAD.with_borrow(|buf| buf.as_ptr())
    } else {
        ib as *const u8
    };
    // Scan the already-verified meshlet headers (`[12, packed_tris_off)`) for the
    // tight upper bound on `base_vi` instead of probing 256 KiB unconditionally
    // past the end of small meshlet index buffers.
    let mut max_base_vi = 0u32;
    for m in 0..num_meshlets as usize {
        // SAFETY: `base_ptr` covers `vertex_indices_off` bytes (either TLS copy or readable title memory).
        let (m0, m1) = unsafe {
            let mp = base_ptr.add(12 + m * 16).cast::<u32>();
            (mp.read_unaligned(), mp.add(1).read_unaligned())
        };
        let base_vi = ((m0 << 2) & 0x1_0000) | (m1 & 0xFFFF);
        if base_vi > max_base_vi {
            max_base_vi = base_vi;
        }
    }
    let need_vi_bytes = u64::from(max_base_vi + 0x7F + 1) * 2;
    let max_vi_u16s = readable_len(vi_addr, need_vi_bytes) / 2;
    if max_vi_u16s == 0 {
        return None;
    }
    let vi_bytes = max_vi_u16s * 2;
    let vi_soft = title_has_soft(vi_addr, vi_bytes);
    let vi_len = usize::try_from(vi_bytes).ok()?;
    if vi_soft && !SOFT_VI.with_borrow_mut(|buf| read_title_into(vi_addr, vi_len, buf)) {
        return None;
    }

    let stage_off = align_stage(stage);
    stage.reserve((tris as usize) * 6);
    // SAFETY: `packed_tris_off <= vertex_indices_off` which `base_ptr` spans.
    let packed_ptr = unsafe { base_ptr.add(packed_tris_off as usize).cast::<u32>() };
    let vi_ptr: *const u16 = if vi_soft {
        SOFT_VI.with_borrow(|buf| buf.as_ptr().cast::<u16>())
    } else {
        vi_addr as *const u16
    };
    let mut bad_tris = 0u32;

    for t in 0..tris as usize {
        // SAFETY: `title_readable(ib, vertex_indices_off)` covers all packed tris.
        let packed = unsafe { packed_ptr.add(t).read_unaligned() };
        let i0_loc = packed & 0x7F;
        let i1_loc = (packed >> 7) & 0x7F;
        let i2_loc = (packed >> 14) & 0x7F;
        let meshlet_id = (packed >> 21) & 0x7FF;
        if meshlet_id >= num_meshlets {
            bad_tris += 1;
            stage.extend_from_slice(&[0u8; 6]);
            continue;
        }
        let m_off = 12usize + (meshlet_id as usize) * 16;
        // SAFETY: `meshlet_id < num_meshlets` is inside `[12, packed_tris_off)`.
        let (m0, m1) = unsafe {
            let mp = base_ptr.add(m_off).cast::<u32>();
            (mp.read_unaligned(), mp.add(1).read_unaligned())
        };
        let base_vi = ((m0 << 2) & 0x1_0000) | (m1 & 0xFFFF);
        let max_loc = i0_loc.max(i1_loc).max(i2_loc);
        if u64::from(base_vi + max_loc) >= max_vi_u16s {
            bad_tris += 1;
            stage.extend_from_slice(&[0u8; 6]);
            continue;
        }
        // SAFETY: `base_vi + max_loc < max_vi_u16s` verified by `readable_len`.
        let (mut v0, v1, mut v2) = unsafe {
            (
                vi_ptr.add((base_vi + i0_loc) as usize).read_unaligned(),
                vi_ptr.add((base_vi + i1_loc) as usize).read_unaligned(),
                vi_ptr.add((base_vi + i2_loc) as usize).read_unaligned(),
            )
        };
        if flip_winding {
            std::mem::swap(&mut v0, &mut v2);
        }
        if u32::from(v0) >= vertex_count
            || u32::from(v1) >= vertex_count
            || u32::from(v2) >= vertex_count
        {
            bad_tris += 1;
            stage.extend_from_slice(&[0u8; 6]);
            continue;
        }
        stage.extend_from_slice(&v0.to_le_bytes());
        stage.extend_from_slice(&v1.to_le_bytes());
        stage.extend_from_slice(&v2.to_le_bytes());
    }
    if bad_tris > 0 {
        static BAD_MESHLET: AtomicU64 = AtomicU64::new(0);
        if BAD_MESHLET.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                ib = format_args!("{ib_va:#x}"),
                tris,
                bad_tris,
                num_meshlets,
                vertex_count,
                "hwrt: meshlet IB had out-of-range triangles (degenerated)"
            );
        }
    }
    Some((stage_off, tris * 3))
}

/// Decodes a Rockstar 24-24-16 quantized 3D vertex buffer (`VertexFormat == 16`,
/// `DXGI_FORMAT_R32G32_FLOAT`, 8 bytes/vertex) into standard
/// `DXGI_FORMAT_R32G32B32_FLOAT` (`stride = 12`) appended into `stage`.
///
/// Quantization header lives at `vb_va - 0x20` (`XboxBvhBuilder.dll` binds
/// `vb_va - 0x80` and reads `+0x60` and `+0x70`):
/// - `vb - 0x20`: `bias: [f32; 3]`, `swizzle: u32` (`0`, `1`, `2`)
/// - `vb - 0x10`: `scale: [f32; 3]`
fn decode_rockstar_quant24_vb(
    vb_va: u64,
    vcount: u32,
    stride: u64,
    stage: &mut Vec<u8>,
) -> Option<(u64, [f32; 3], [f32; 3], u32, [f32; 3])> {
    let _q24_timer = PerfTimer::start(1);
    let actual_stride = (stride & 0x7FFF).max(8);
    if vb_va < 0x20 || vcount == 0 || !title_readable(vb_va - 0x20, 0x20) {
        return None;
    }
    let vbytes = u64::from(vcount.saturating_sub(1))
        .checked_mul(actual_stride)?
        .checked_add(8)?;
    if !title_readable(vb_va, vbytes) {
        return None;
    }
    thread_local! {
        static SOFT_VB: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let total_vb = 0x20u64.checked_add(vbytes)?;
    let vb_soft = title_has_soft(vb_va - 0x20, total_vb);
    if vb_soft {
        let total_len = usize::try_from(total_vb).ok()?;
        if !SOFT_VB.with_borrow_mut(|buf| read_title_into(vb_va - 0x20, total_len, buf)) {
            return None;
        }
    }
    let (hdr_ptr, src_base): (*const u32, *const u8) = if vb_soft {
        SOFT_VB.with_borrow(|buf| {
            // SAFETY: `total_len >= 0x20`.
            (buf.as_ptr().cast::<u32>(), unsafe { buf.as_ptr().add(0x20) })
        })
    } else {
        ((vb_va - 0x20) as *const u32, vb_va as *const u8)
    };
    // SAFETY: `hdr_ptr` covers `0x20` bytes (either TLS copy or `title_readable`).
    let (bias, swizzle, scale) = unsafe {
        let h = hdr_ptr;
        (
            [
                f32::from_bits(h.read_unaligned()),
                f32::from_bits(h.add(1).read_unaligned()),
                f32::from_bits(h.add(2).read_unaligned()),
            ],
            h.add(3).read_unaligned(),
            [
                f32::from_bits(h.add(4).read_unaligned()),
                f32::from_bits(h.add(5).read_unaligned()),
                f32::from_bits(h.add(6).read_unaligned()),
            ],
        )
    };
    if !bias.iter().all(|f| f.is_finite()) || !scale.iter().all(|f| f.is_finite()) {
        return None;
    }

    let stage_off = align_stage(stage);
    let out_start = stage.len();
    let out_bytes = (vcount as usize).checked_mul(12)?;
    stage.reserve(out_bytes);
    let new_len = out_start + out_bytes;
    let dst_base = stage.as_mut_ptr();
    let stride_usize = actual_stride as usize;
    let (b0, b1, b2) = (bias[0], bias[1], bias[2]);
    let (s0, s1, s2) = (scale[0], scale[1], scale[2]);

    #[inline(always)]
    unsafe fn write_pos(dst: *mut u8, p: [f32; 3]) {
        // SAFETY: caller ensures `dst` has 12 writable bytes.
        unsafe {
            dst.cast::<[u8; 4]>().write(p[0].to_le_bytes());
            dst.add(4).cast::<[u8; 4]>().write(p[1].to_le_bytes());
            dst.add(8).cast::<[u8; 4]>().write(p[2].to_le_bytes());
        }
    }

    match swizzle {
        0 => {
            for i in 0..vcount as usize {
                // SAFETY: `title_readable(vb_va, vbytes)` verified.
                let (w0, w1) = unsafe {
                    let p = src_base.add(i * stride_usize).cast::<u32>();
                    (p.read_unaligned(), p.add(1).read_unaligned())
                };
                let q0 = w0 >> 8;
                let q1 = ((w1 & 0xFFFF) << 8) | (w0 & 0xFF);
                let q2 = w1 >> 16;
                let pos = [s2.mul_add(q2 as f32, b2), s1.mul_add(q1 as f32, b1), s0.mul_add(q0 as f32, b0)];
                // SAFETY: `stage` reserved `out_start + vcount * 12` writable bytes.
                unsafe { write_pos(dst_base.add(out_start + i * 12), pos) };
            }
        }
        1 => {
            for i in 0..vcount as usize {
                // SAFETY: `title_readable(vb_va, vbytes)` verified.
                let (w0, w1) = unsafe {
                    let p = src_base.add(i * stride_usize).cast::<u32>();
                    (p.read_unaligned(), p.add(1).read_unaligned())
                };
                let q0 = w0 >> 8;
                let q1 = ((w1 & 0xFFFF) << 8) | (w0 & 0xFF);
                let q2 = w1 >> 16;
                let pos = [s1.mul_add(q1 as f32, b1), s2.mul_add(q2 as f32, b2), s0.mul_add(q0 as f32, b0)];
                // SAFETY: `stage` reserved `out_start + vcount * 12` writable bytes.
                unsafe { write_pos(dst_base.add(out_start + i * 12), pos) };
            }
        }
        _ => {
            for i in 0..vcount as usize {
                // SAFETY: `title_readable(vb_va, vbytes)` verified.
                let (w0, w1) = unsafe {
                    let p = src_base.add(i * stride_usize).cast::<u32>();
                    (p.read_unaligned(), p.add(1).read_unaligned())
                };
                let q0 = w0 >> 8;
                let q1 = ((w1 & 0xFFFF) << 8) | (w0 & 0xFF);
                let q2 = w1 >> 16;
                let pos = [s0.mul_add(q0 as f32, b0), s1.mul_add(q1 as f32, b1), s2.mul_add(q2 as f32, b2)];
                // SAFETY: `stage` reserved `out_start + vcount * 12` writable bytes.
                unsafe { write_pos(dst_base.add(out_start + i * 12), pos) };
            }
        }
    }
    // SAFETY: every vertex `0..vcount` wrote 12 bytes to `out_start + i * 12`.
    unsafe { stage.set_len(new_len) };
    let first = &stage[out_start..out_start + 12];
    let first_pos = [
        f32::from_le_bytes(first[0..4].try_into().unwrap()),
        f32::from_le_bytes(first[4..8].try_into().unwrap()),
        f32::from_le_bytes(first[8..12].try_into().unwrap()),
    ];
    Some((stage_off, bias, scale, swizzle, first_pos))
}

/// Scans a CPU-readable standard `R16_UINT` / `R32_UINT` index buffer for its
/// maximum vertex index (used by parallel BLAS pre-decode and inline fallback).
fn scan_std_ib_max(ib_va: u64, icount: u32, is_u16: bool) -> Option<u32> {
    let isize = if is_u16 { 2u64 } else { 4u64 };
    let ibytes = u64::from(icount).saturating_mul(isize).max(4);
    if !title_readable(ib_va, ibytes) {
        return None;
    }
    if title_has_soft(ib_va, ibytes) {
        thread_local! {
            static SOFT_IB: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let len = usize::try_from(ibytes).ok()?;
        return SOFT_IB.with_borrow_mut(|buf| {
            if !read_title_into(ib_va, len, buf) {
                return None;
            }
            if is_u16 {
                Some(
                    buf[..(icount as usize) * 2]
                        .chunks_exact(2)
                        .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
                        .max()
                        .unwrap_or(0),
                )
            } else {
                Some(
                    buf[..(icount as usize) * 4]
                        .chunks_exact(4)
                        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                        .max()
                        .unwrap_or(0),
                )
            }
        });
    }
    if is_u16 {
        // SAFETY: `title_readable` verified `ibytes`.
        Some(
            unsafe { std::slice::from_raw_parts(ib_va as *const u16, icount as usize) }
                .iter()
                .copied()
                .max()
                .map_or(0, u32::from),
        )
    } else {
        // SAFETY: `title_readable` verified `ibytes`.
        Some(
            unsafe { std::slice::from_raw_parts(ib_va as *const u32, icount as usize) }
                .iter()
                .copied()
                .max()
                .unwrap_or(0),
        )
    }
}

// ---------------------------------------------------------------------------
// GPU instance-VA remap compute shader (`console_blas_va -> host_blas_va`)
// ---------------------------------------------------------------------------

/// Remaps `D3D12_RAYTRACING_INSTANCE_DESC::AccelerationStructure` (+0x38)
/// from console BLAS GPU VA to host DXR BLAS GPU VA via a versioned
/// [`TableRing`] linear-probing hash table (`g_table` + 8-byte submit-time
/// `g_meta = (slot_byte_off, table_mask)`). Missing/zero BLASes get
/// `InstanceMask = 0` and VA = 0 so hardware traversal cleanly skips them
/// without page faulting.
///
/// `flags` bit 0: update `g_stats` matched/missed counters (only on log frames).
/// `flags` bit 1: write `(console_va, host_va)` into `g_seen` for fence-driven
/// graveyard pruning, liveness sampling, and `VICTORY_HW_RT_CHECK`.
const REMAP_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), SRV(t2), UAV(u0), UAV(u1), UAV(u2)"

cbuffer Params : register(b0) {
    uint num_instances;
    uint _reserved;
    uint src_bias;
    uint flags;
};
ByteAddressBuffer g_src : register(t0);
ByteAddressBuffer g_table : register(t1);
ByteAddressBuffer g_meta : register(t2);
RWByteAddressBuffer g_dst : register(u0);
RWByteAddressBuffer g_stats : register(u1);
RWByteAddressBuffer g_seen : register(u2);

uint hash_u64(uint lo, uint hi) {
    uint h = lo ^ (hi * 0x9e3779b9u);
    h ^= h >> 16;
    h *= 0x85ebca6bu;
    h ^= h >> 13;
    h *= 0xc2b2ae35u;
    h ^= h >> 16;
    return h;
}

groupshared uint gs_matched;

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void remap(uint3 tid : SV_DispatchThreadID, uint gtid : SV_GroupIndex) {
    bool record_stats = (flags & 1u) != 0u;
    if (record_stats) {
        if (gtid == 0) {
            gs_matched = 0;
        }
        GroupMemoryBarrierWithGroupSync();
    }

    uint idx = tid.x;
    if (idx < num_instances) {
        uint2 meta = g_meta.Load2(0);
        uint table_base = meta.x;
        uint table_mask = meta.y;
        uint src_off = src_bias + idx * 64;
        uint dst_off = idx * 64;

        uint4 d0 = g_src.Load4(src_off + 0);
        uint4 d1 = g_src.Load4(src_off + 16);
        uint4 d2 = g_src.Load4(src_off + 32);
        uint4 d3 = g_src.Load4(src_off + 48);

        uint c_lo = d3.z;
        uint c_hi = d3.w;
        uint h_lo = 0;
        uint h_hi = 0;
        bool found = false;

        if ((c_lo | c_hi) != 0) {
            uint slot = hash_u64(c_lo, c_hi) & table_mask;
            // Probe up to 64 slots (table load factor <= 0.75).
            [loop]
            for (uint step = 0; step < 64; ++step) {
                uint probe = (slot + step) & table_mask;
                uint4 entry = g_table.Load4(table_base + probe * 16);
                if ((entry.x | entry.y) == 0) {
                    break;
                }
                if (entry.x == c_lo && entry.y == c_hi) {
                    h_lo = entry.z;
                    h_hi = entry.w;
                    found = true;
                    break;
                }
            }
        }

        if ((flags & 2u) != 0u) {
            g_seen.Store4(idx * 16, uint4(c_lo, c_hi, h_lo, h_hi));
        }

        if (found) {
            d3.z = h_lo;
            d3.w = h_hi;
            if (record_stats) {
                uint dummy;
                InterlockedAdd(gs_matched, 1, dummy);
            }
        } else {
            // Mask off InstanceMask (high 8 bits of dword 12 = d3.x) and clear VA.
            d3.x &= 0x00FFFFFFu;
            d3.z = 0;
            d3.w = 0;
            if (record_stats && (c_lo | c_hi) != 0) {
                uint prev;
                g_stats.InterlockedAdd(4, 1, prev);
                if (prev == 0) {
                    g_stats.Store2(8, uint2(c_lo, c_hi));
                }
            }
        }

        g_dst.Store4(dst_off + 0, d0);
        g_dst.Store4(dst_off + 16, d1);
        g_dst.Store4(dst_off + 32, d2);
        g_dst.Store4(dst_off + 48, d3);
    }

    if (record_stats) {
        GroupMemoryBarrierWithGroupSync();
        if (gtid == 0 && gs_matched != 0) {
            uint dummy;
            g_stats.InterlockedAdd(0, gs_matched, dummy);
        }
    }
}
"#;

/// Pure hysteresis capacity selector for the TLAS BLAS-remap hash table.
fn tlas_table_cap_for(approx_blas: usize, cached_cap: u32) -> u32 {
    let needed = approx_blas.saturating_add(256).saturating_mul(2);
    let min_cap = needed
        .checked_next_power_of_two()
        .unwrap_or(1 << 20)
        .clamp(4096, 1 << 20) as u32;
    if cached_cap >= min_cap && cached_cap <= min_cap.saturating_mul(2) {
        cached_cap
    } else {
        min_cap
    }
}

#[inline]
fn hash_u64(va: u64) -> u32 {
    let lo = va as u32;
    let hi = (va >> 32) as u32;
    let mut h = lo ^ hi.wrapping_mul(0x9e37_79b9);
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

// ---------------------------------------------------------------------------
// Host DXR Acceleration Structure Manager
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AsKind {
    Blas,
    Tlas,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum GeomKey {
    Triangles {
        flags: i32,
        has_transform: bool,
        index_format: i32,
        vertex_format: i32,
        index_count: u32,
        vertex_count: u32,
        /// Require identical host IB VA so index topology cannot change under
        /// a DXR 1.1 `PERFORM_UPDATE` refit.
        index_buffer: u64,
    },
    Aabbs {
        flags: i32,
        count: u64,
    },
}

fn geom_keys_from_descs(geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> Vec<GeomKey> {
    geoms
        .iter()
        .map(|g| {
            if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                // SAFETY: `Type == TRIANGLES`.
                let tri = unsafe { &g.Anonymous.Triangles };
                GeomKey::Triangles {
                    flags: g.Flags.0,
                    has_transform: tri.Transform3x4 != 0,
                    index_format: tri.IndexFormat.0,
                    vertex_format: tri.VertexFormat.0,
                    index_count: tri.IndexCount,
                    vertex_count: tri.VertexCount,
                    index_buffer: tri.IndexBuffer,
                }
            } else {
                // SAFETY: `Type == PROCEDURAL_PRIMITIVE_AABBS`.
                let aabb = unsafe { &g.Anonymous.AABBs };
                GeomKey::Aabbs {
                    flags: g.Flags.0,
                    count: aabb.AABBCount,
                }
            }
        })
        .collect()
}

/// Zero-allocation parity check between a cached BLAS's [`GeomKey`] slice and
/// incoming DXR geometry descriptors (hot path for every per-frame BLAS refit).
fn geom_keys_match(keys: &[GeomKey], geoms: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> bool {
    if keys.len() != geoms.len() {
        return false;
    }
    keys.iter().zip(geoms).all(|(k, g)| {
        if g.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            // SAFETY: `Type == TRIANGLES`.
            let tri = unsafe { &g.Anonymous.Triangles };
            matches!(
                *k,
                GeomKey::Triangles {
                    flags,
                    has_transform,
                    index_format,
                    vertex_format,
                    index_count,
                    vertex_count,
                    index_buffer,
                } if flags == g.Flags.0
                    && has_transform == (tri.Transform3x4 != 0)
                    && index_format == tri.IndexFormat.0
                    && vertex_format == tri.VertexFormat.0
                    && index_count == tri.IndexCount
                    && vertex_count == tri.VertexCount
                    && index_buffer == tri.IndexBuffer
            )
        } else {
            // SAFETY: `Type == PROCEDURAL_PRIMITIVE_AABBS`.
            let aabb = unsafe { &g.Anonymous.AABBs };
            matches!(
                *k,
                GeomKey::Aabbs { flags, count }
                    if flags == g.Flags.0 && count == aabb.AABBCount
            )
        }
    })
}

/// Monotonic instance-count bucket for caching TLAS `PrebuildInfo` sizing.
#[inline]
fn tlas_prebuild_bucket(n: u32) -> u32 {
    if n == 0 {
        0
    } else if n <= 256 {
        n.checked_next_multiple_of(64).unwrap_or(n)
    } else {
        n.checked_next_multiple_of(256).unwrap_or(n)
    }
}

struct PreparedBlas<'a> {
    dest_va: u64,
    source_va: u64,
    #[cfg(feature = "diagnostics")]
    is_rehydrate: bool,
    was_update_req: bool,
    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    patches: Vec<(usize, u8)>,
    postbuild: &'a [(u64, u32)],
}

struct ReadyBlas<'a> {
    dest_va: u64,
    #[cfg(feature = "diagnostics")]
    is_rehydrate: bool,
    was_update_req: bool,
    is_refit: bool,
    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    geoms: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    dest_as: AsLease,
    src_as: Option<Arc<HostAs>>,
    source_gpu_va: u64,
    scratch_off: u64,
    postbuild: &'a [(u64, u32)],
}

/// Per-TLAS retention state for evicted/replaced BLASes:
/// - `build_seq`: submission-ordered sequence number of the TLAS's latest build.
/// - `referenced`: once that build's `g_seen` readback lands (fence-driven),
///   the exact set of host BLAS GPU VAs that build emitted (`None` while the
///   readback is in flight or when the build could not be sampled).
/// - `graveyard`: BLASes removed from the submitted map that this TLAS's latest
///   build may still reference, deduplicated by host GPU VA.
#[derive(Default)]
struct TlasHold {
    build_seq: u64,
    referenced: Option<HashSet<u64>>,
    graveyard: HashMap<u64, Arc<HostAs>>,
}

struct HostAs {
    kind: AsKind,
    buffer: ID3D12Resource,
    gpu_va: u64,
    size: u64,
    allow_update: bool,
    base_flags: i32,
    update_scratch: u64,
    geom_keys: Vec<GeomKey>,
    num_descs: u32,
    /// [`now_ms`] when it was last built, refitted or (BLAS) named by a sampled
    /// TLAS on the card ([`HwRtManager::harvest`]); a TLAS: when it was last built.
    seen_ms: AtomicU64,
    /// TLAS only: exact referenced BLAS set and graveyard for structures let go
    /// while this TLAS's last build may still name them.
    hold: Mutex<TlasHold>,
    /// The console address it was made for (`VICTORY_HW_RT_CHECK` reports).
    console_va: u64,
    /// Why it left the map ([`check`]'s reasons; 0: it did not, or otherwise).
    let_go: AtomicU8,
    /// TLAS only: [`crate::host::now_us`] of the last list that binds it for
    /// tracing ([`tlas_in_use`], `VICTORY_HW_RT_CHECK`).
    traced_us: AtomicU64,
    /// True once a list that built (or pre-initialised) this buffer has been
    /// submitted in host queue order: prevents unbuilt buffers from being
    /// refitted across lists or published to earlier frames' TLAS builds.
    submitted: AtomicBool,
    /// True once `execute_copy` aliased this `HostAs` under another key:
    /// immutable thereafter so in-place rebuilds/refits allocate a fresh buffer.
    shared_copy: AtomicBool,
    /// Active command-list recordings writing into this buffer (`AsLease`).
    recording_use: AtomicU32,
    /// Non-zero ring sequence assigned when `emit_postbuild_batch` copied this
    /// BLAS's `COMPACTED_SIZE` into `pool.compact_rb` (`slot = seq & (COMPACT_SLOTS - 1)`).
    compact_seq: AtomicU64,
    /// Host submission number of the command list that emitted the `compact_seq`
    /// readback copy (`0` until submitted; safe to read once `finished >= compact_sub`).
    compact_sub: AtomicU64,
}

impl HostAs {
    fn stamp(&self) {
        self.seen_ms.fetch_max(now_ms(), Ordering::Relaxed);
    }

    /// Whether a recording thread may reuse this buffer in place (caller must
    /// hold the exclusive write lock on its owning map).
    fn can_reuse_in_place(&self) -> bool {
        !self.shared_copy.load(Ordering::Acquire) && self.recording_use.load(Ordering::Acquire) == 0
    }
}

/// RAII lease marking a `HostAs` as actively being recorded into by one worker
/// thread so concurrent `VICTORY_THIN=1` translators never alias in-place writes.
struct AsLease(Arc<HostAs>);

impl AsLease {
    fn acquire(entry: Arc<HostAs>) -> Self {
        entry.recording_use.fetch_add(1, Ordering::AcqRel);
        Self(entry)
    }
}

impl std::ops::Deref for AsLease {
    type Target = HostAs;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for AsLease {
    fn drop(&mut self) {
        self.0.recording_use.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Milliseconds since the first call: the clock of [`HostAs::seen_ms`].
fn now_ms() -> u64 {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// A BLAS no sampled TLAS named and nothing built or refitted for this long is let
/// go (its build kept, so it is built again if a TLAS names it later);
/// `VICTORY_HW_RT_IDLE_S`, default 300 s (5 min, matching dakisback2 f2617c2 to
/// avoid dangling BLASes inside long-lived secondary TLASes and `remap_missed`
/// dropouts), 0: never (and no idle eviction).
fn idle_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_HW_RT_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(300)
            .saturating_mul(1000)
    })
}

/// Whether `VICTORY_HW_RT_IDLE_S` was explicitly set by the caller (bypassing
/// the default 1–1.5 GiB BVH headroom gate in [`HwRtManager::sweep`]).
fn idle_ms_explicit() -> bool {
    static SET: OnceLock<bool> = OnceLock::new();
    *SET.get_or_init(|| {
        std::env::var("VICTORY_HW_RT_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some()
    })
}

/// How often each TLAS (by its address) stamps BLAS liveness from its copied
/// instance table (`g_seen`). The GPU copy itself is fence-driven via
/// [`crate::host::submissions`] rather than a wall-clock delay.
const SAMPLE_EVERY_MS: u64 = 150;
/// Readback buffers in flight at most (a sample is skipped when all are busy).
const SAMPLE_SLOTS: usize = 32;
/// A TLAS neither built, bound for tracing nor live in any descriptor heap for
/// this long is evicted from `tlas_map` and retired with its graveyard intact.
const STALE_TLAS_MS: u64 = 60_000;
/// Minimum TLAS host buffer allocation (1 MiB) so per-frame instance count
/// fluctuations rarely trigger TLAS buffer reallocation.
const MIN_TLAS_BYTES: u64 = 1 << 20;

/// Whether `t` (a TLAS) was built or bound for tracing in the last
/// [`STALE_TLAS_MS`] (`now`: [`now_ms`]), or is currently bound in a live
/// shader-visible descriptor heap (`heap_tlases`).
fn tlas_in_use(t: &HostAs, now: u64, heap_tlases: &HashSet<u64>) -> bool {
    if heap_tlases.contains(&t.console_va) {
        return true;
    }
    let traced = t.traced_us.load(Ordering::Relaxed);
    now.saturating_sub(t.seen_ms.load(Ordering::Relaxed)) <= STALE_TLAS_MS
        || (traced != 0 && crate::host::now_us().saturating_sub(traced) <= STALE_TLAS_MS * 1000)
}
/// Structures built again from kept builds per harvest at most.
const REBUILDS_PER_HARVEST: usize = 256;

/// Shared state linking a recorded [`SeenSlot`] to its list's submission.
struct SlotToken {
    /// Host submission number once submitted (`0`: still recording;
    /// `u64::MAX`: list abandoned without submitting).
    submission: AtomicU64,
    /// Submission-ordered TLAS build sequence number assigned at submit.
    build_seq: AtomicU64,
    /// [`crate::host::now_us`] at submission (for `VICTORY_HW_RT_CHECK`).
    build_us: AtomicU64,
}

impl SlotToken {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            submission: AtomicU64::new(0),
            build_seq: AtomicU64::new(0),
            build_us: AtomicU64::new(0),
        })
    }
}

/// Held by the TLAS list's submit callback: marks the [`SeenSlot`] submitted
/// with its host submission number, or abandoned on drop if the list is never
/// submitted (preventing readback slot leaks).
struct SlotCommit {
    token: Arc<SlotToken>,
    committed: AtomicBool,
}

impl SlotCommit {
    fn new(token: Arc<SlotToken>) -> Self {
        Self {
            token,
            committed: AtomicBool::new(false),
        }
    }

    fn commit(&self, submission: u64, build_seq: u64, build_us: u64) {
        self.token.build_seq.store(build_seq, Ordering::Relaxed);
        self.token.build_us.store(build_us, Ordering::Relaxed);
        self.token.submission.store(submission, Ordering::Release);
        self.committed.store(true, Ordering::Release);
    }
}

impl Drop for SlotCommit {
    fn drop(&mut self) {
        if !self.committed.load(Ordering::Acquire) {
            self.token.submission.store(u64::MAX, Ordering::Release);
        }
    }
}

/// One sampled TLAS build's instance BLAS addresses on their way back.
struct SeenSlot {
    rb: ID3D12Resource,
    ptr: *const u64,
    cap: u64,
    /// Instances copied (0: the slot is free).
    n: u32,
    recorded_ms: u64,
    /// The TLAS (console address) and weak ref to the host TLAS built.
    tlas_va: u64,
    tlas: Weak<HostAs>,
    /// Fence/submission state from the list's submit callback.
    token: Option<Arc<SlotToken>>,
    /// Due a liveness sample ([`SAMPLE_EVERY_MS`]): its addresses stamp what they
    /// name. Others still prune `TlasHold::graveyard` and feed `VICTORY_HW_RT_CHECK`.
    stamp: bool,
}

/// The liveness sampling's buffers and clocks ([`HwRtManager::harvest`]).
#[derive(Default)]
struct Liveness {
    /// Where the remap shader writes the console and host BLAS address of every
    /// instance when sampling (UAV state between lists).
    seen: Option<(ID3D12Resource, u64)>,
    slots: Vec<SeenSlot>,
    /// TLAS address and when it was last liveness-stamped.
    sampled: Vec<(u64, u64)>,
    /// The first and the last harvest that named a structure we have (0: none
    /// yet): nothing is let go for being idle unless sampling works.
    first_ok_ms: u64,
    last_ok_ms: u64,
    last_sweep_ms: u64,
}

// SAFETY: D3D12 resources are free-threaded; the mapped pointers are only read
// under the `Mutex`.
unsafe impl Send for Liveness {}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HostAs {}
// SAFETY: as above.
unsafe impl Sync for HostAs {}

/// Largest BLAS buffer pooled for reuse; larger BLASes remain dedicated.
const BLAS_POOL_MAX_ITEM: u64 = 16 << 20;
/// Minimum BLAS pool bucket size (matches D3D12 64 KiB default-heap alignment).
const BLAS_POOL_MIN_ITEM: u64 = 64 << 10;
/// Maximum idle VRAM retained in [`BLAS_POOL`] when VRAM is not pressured.
const BLAS_POOL_MAX_BYTES: u64 = 256 << 20;
/// Minimum submission lag before a dropped BLAS buffer may be overwritten or
/// released from [`BLAS_POOL`] (~3 frames of submissions).
const BLAS_POOL_REUSE_LAG: u64 = 64;

fn blas_alloc_size(need: u64) -> u64 {
    if need <= BLAS_POOL_MIN_ITEM {
        return BLAS_POOL_MIN_ITEM;
    }
    if need <= 128 << 10 {
        return 128 << 10;
    }
    if need <= BLAS_POOL_MAX_ITEM {
        // 64 KiB-aligned half-step buckets (192K, 256K, 384K, 512K, 768K, 1M, ...)
        // keep committed D3D12 default buffers page-aligned while cutting internal
        // slack and letting 40-50% BLAS compactions drop into smaller buckets.
        let p = need.next_power_of_two();
        let mid = p - (p >> 2);
        if need <= mid { mid } else { p }
    } else {
        need.next_multiple_of(BLAS_POOL_MIN_ITEM)
    }
}

fn blas_poolable(size: u64) -> bool {
    (BLAS_POOL_MIN_ITEM..=BLAS_POOL_MAX_ITEM).contains(&size) && size == blas_alloc_size(size)
}

struct PooledBlas {
    ready_sub: u64,
    size: u64,
    buffer: ID3D12Resource,
    gpu_va: u64,
}

// SAFETY: D3D12 resources are free-threaded; accessed under `BLAS_POOL` mutex.
unsafe impl Send for PooledBlas {}

struct BlasPool {
    buckets: BTreeMap<u64, VecDeque<PooledBlas>>,
    bytes: u64,
    last_ready_sub: u64,
}

impl BlasPool {
    const fn new() -> Self {
        Self {
            buckets: BTreeMap::new(),
            bytes: 0,
            last_ready_sub: 0,
        }
    }

    fn take(&mut self, size: u64, finished: u64) -> Option<(ID3D12Resource, u64, u64)> {
        // Exact bucket first, then fall back to the smallest ready half-step
        // bucket up to `2 * size` so finer 64 KiB buckets never fragment reuse.
        let max_size = size.saturating_mul(2).min(BLAS_POOL_MAX_ITEM);
        for (_, q) in self.buckets.range_mut(size..=max_size) {
            if q.front().is_some_and(|e| e.ready_sub <= finished) {
                let entry = q.pop_front()?;
                self.bytes = self.bytes.saturating_sub(entry.size);
                BVH_POOL_BYTES.fetch_sub(entry.size, Ordering::Relaxed);
                return Some((entry.buffer, entry.gpu_va, entry.size));
            }
        }
        None
    }

    fn give(&mut self, mut entry: PooledBlas, cap: u64) -> Vec<ID3D12Resource> {
        let mut evicted = Vec::new();
        // Clamp `ready_sub` monotonically so shrinking `queue::queued()` never
        // orders a newer entry ahead of an older one in any bucket queue.
        entry.ready_sub = entry.ready_sub.max(self.last_ready_sub);
        self.last_ready_sub = entry.ready_sub;
        let sz = entry.size;
        self.bytes = self.bytes.saturating_add(sz);
        BVH_POOL_BYTES.fetch_add(sz, Ordering::Relaxed);
        self.buckets.entry(sz).or_default().push_back(entry);
        while self.bytes > cap {
            let oldest_bucket = self
                .buckets
                .iter()
                .filter_map(|(&bsize, q)| q.front().map(|e| (e.ready_sub, bsize)))
                .min_by_key(|&(sub, _)| sub)
                .map(|(_, bsize)| bsize);
            let Some(bsize) = oldest_bucket else {
                break;
            };
            if let Some(q) = self.buckets.get_mut(&bsize)
                && let Some(old) = q.pop_front()
            {
                self.bytes = self.bytes.saturating_sub(old.size);
                BVH_POOL_BYTES.fetch_sub(old.size, Ordering::Relaxed);
                evicted.push(old.buffer);
            }
        }
        evicted
    }

    fn trim_ready(&mut self, finished: u64, target_bytes: u64) -> Vec<ID3D12Resource> {
        let mut dropped = Vec::new();
        if self.bytes <= target_bytes {
            return dropped;
        }
        for q in self.buckets.values_mut() {
            while self.bytes > target_bytes && q.front().is_some_and(|e| e.ready_sub <= finished) {
                if let Some(old) = q.pop_front() {
                    self.bytes = self.bytes.saturating_sub(old.size);
                    BVH_POOL_BYTES.fetch_sub(old.size, Ordering::Relaxed);
                    dropped.push(old.buffer);
                }
            }
        }
        dropped
    }
}

static BLAS_POOL: Mutex<BlasPool> = Mutex::new(BlasPool::new());
static BVH_BYTES: AtomicU64 = AtomicU64::new(0);
static BVH_POOL_BYTES: AtomicU64 = AtomicU64::new(0);
static DECODED_IB_BYTES: AtomicU64 = AtomicU64::new(0);

impl Drop for HostAs {
    fn drop(&mut self) {
        BVH_BYTES.fetch_sub(self.size, Ordering::Relaxed);
        if self.kind == AsKind::Blas && check_on() && self.submitted.load(Ordering::Acquire) {
            check::buried(self.gpu_va, self.console_va, self.size, self.let_go.load(Ordering::Relaxed));
        }
        if self.kind == AsKind::Blas && blas_poolable(self.size) {
            let (started, _) = crate::host::submissions();
            let lag = crate::host::bury_lag().max(BLAS_POOL_REUSE_LAG);
            let ready_sub = started
                .saturating_add(crate::queue::queued())
                .saturating_add(lag);
            let entry = PooledBlas {
                ready_sub,
                size: self.size,
                buffer: self.buffer.clone(),
                gpu_va: self.gpu_va,
            };
            let evicted = BLAS_POOL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .give(entry, BLAS_POOL_MAX_BYTES);
            if !evicted.is_empty() {
                retire_resources(evicted);
            }
            return;
        }
        // Defer GPU resource release past in-flight submissions.
        retire_resource(self.buffer.clone());
    }
}

/// Number of versioned BLAS remap hash-table slots inside one persistent
/// [`TableRing`] upload buffer (`64` comfortably exceeds max in-flight relay
/// submissions so concurrent GPU flights never alias table memory).
const TABLE_RING_SLOTS: usize = 64;
/// Minimum entries per ring slot (`16,384 × 16 B = 256 KiB/slot`, `16 MiB` total
/// in host RAM, covering up to 12,288 live BLASes with zero ring resizes).
const TABLE_RING_MIN_CAP: u32 = 16_384;

struct RingState {
    last_version: u64,
    last_cap: u32,
    last_slot: usize,
    slot_done_sub: [u64; TABLE_RING_SLOTS],
}

impl Default for RingState {
    fn default() -> Self {
        Self {
            last_version: 0,
            last_cap: 0,
            last_slot: TABLE_RING_SLOTS - 1,
            slot_done_sub: [0; TABLE_RING_SLOTS],
        }
    }
}

/// Persistent versioned GPU upload ring holding up to [`TABLE_RING_SLOTS`]
/// `console_va -> host_va` BLAS remap hash tables. Unchanged `as_map_version`
/// TLAS builds reuse the already-resident ring slot with zero `plane_upload`
/// allocation and zero 128–256 KiB WC `memcpy`.
struct TableRing {
    buffer: ID3D12Resource,
    gpu_va: u64,
    ptr: *mut [u64; 2],
    slot_cap: u32,
    state: Mutex<RingState>,
}

// SAFETY: `ID3D12Resource` is free-threaded, `ptr` is persistently mapped for
// the lifetime of `buffer`, and CPU writes to ring slots are serialized under
// `HwRtManager::blas_table` -> `TableRing::state` and gated on GPU completion.
unsafe impl Send for TableRing {}
// SAFETY: as above.
unsafe impl Sync for TableRing {}

/// Number of 8-byte `COMPACTED_SIZE` readback slots in `ScratchPool::compact_rb`
/// (`16,384 × 8 B = 128 KiB`, power of two for bitmask indexing).
const COMPACT_SLOTS: usize = 16_384;

struct ScratchPool {
    scratch: Option<(ID3D12Resource, u64)>,
    instances: Option<(ID3D12Resource, u64)>,
    table_ring: Option<Arc<TableRing>>,
    postbuild: ID3D12Resource,
    compact_rb: Option<(ID3D12Resource, *const u64)>,
    stats: ID3D12Resource,
    stats_rb: Option<(ID3D12Resource, *const u32)>,
}

// SAFETY: D3D12 resources and persistently mapped readback pointer are
// free-threaded; accessed under `Mutex`.
unsafe impl Send for ScratchPool {}

/// CPU-cached linear-probing BLAS remap hash table (`console_va -> host_va`).
/// Updated incrementally in O(1) on BLAS inserts/replacements and rebuilt in
/// full only on evictions or capacity changes, then published once per version
/// into [`TableRing`].
#[derive(Default)]
struct CachedBlasTable {
    version: u64,
    cap: u32,
    inserted: usize,
    entries: Vec<[u64; 2]>,
}

impl CachedBlasTable {
    fn rebuild_full(&mut self, map: &BTreeMap<u64, Arc<HostAs>>, cap: u32) {
        self.rebuild_from_pairs(
            map.iter()
                .filter(|&(&c_va, e)| e.kind == AsKind::Blas && c_va != 0)
                .map(|(&c_va, e)| (c_va, e.gpu_va)),
            cap,
        );
    }

    fn rebuild_from_pairs(&mut self, pairs: impl IntoIterator<Item = (u64, u64)>, cap: u32) {
        self.entries.resize(cap as usize, [0, 0]);
        self.entries.fill([0, 0]);
        self.inserted = 0;
        let mask = (cap - 1) as usize;
        let limit = (cap as usize * 3) / 4;
        for (c_va, gpu_va) in pairs {
            if c_va == 0 {
                continue;
            }
            if self.inserted >= limit {
                break;
            }
            let mut slot = (hash_u64(c_va) as usize) & mask;
            for _ in 0..64 {
                let k = self.entries[slot][0];
                if k == 0 {
                    self.entries[slot] = [c_va, gpu_va];
                    self.inserted += 1;
                    break;
                }
                if k == c_va {
                    self.entries[slot][1] = gpu_va;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        self.cap = cap;
    }

    /// Incrementally inserts or updates `(console_va, host_gpu_va)` entries
    /// without clearing or walking `submitted_blas_map`. Returns `false` if
    /// load factor or the 64-probe limit would be exceeded.
    fn apply_incremental(&mut self, pending: &[(u64, u64)]) -> bool {
        if self.cap == 0 || self.entries.len() != self.cap as usize {
            return false;
        }
        let mask = (self.cap - 1) as usize;
        let limit = (self.cap as usize * 3) / 4;
        for &(c_va, gpu_va) in pending {
            if c_va == 0 {
                continue;
            }
            let mut slot = (hash_u64(c_va) as usize) & mask;
            let mut placed = false;
            for _ in 0..64 {
                let k = self.entries[slot][0];
                if k == c_va {
                    self.entries[slot][1] = gpu_va;
                    placed = true;
                    break;
                }
                if k == 0 {
                    if self.inserted >= limit {
                        return false;
                    }
                    self.entries[slot] = [c_va, gpu_va];
                    self.inserted += 1;
                    placed = true;
                    break;
                }
                slot = (slot + 1) & mask;
            }
            if !placed {
                return false;
            }
        }
        true
    }
}

/// Pending incremental mutations to [`CachedBlasTable`], updated strictly as a
/// leaf lock under `submitted_blas_map` so `(submitted_blas_map, table_delta,
/// as_map_version)` stays strictly linearizable with zero lock-order cycles.
#[derive(Default)]
struct TableDelta {
    needs_full: bool,
    pending: Vec<(u64, u64)>,
}

impl TableDelta {
    #[inline]
    fn note_insert(&mut self, console_va: u64, gpu_va: u64) {
        if self.needs_full || console_va == 0 {
            return;
        }
        if self.pending.len() >= 1024 {
            self.needs_full = true;
            self.pending.clear();
            return;
        }
        self.pending.push((console_va, gpu_va));
    }

    #[inline]
    fn note_evict(&mut self) {
        self.needs_full = true;
        self.pending.clear();
    }

    #[inline]
    fn take(&mut self) -> (bool, Vec<(u64, u64)>) {
        let full = std::mem::replace(&mut self.needs_full, false);
        let pending = std::mem::take(&mut self.pending);
        (full, pending)
    }
}

struct DecodedIb {
    buffer: ID3D12Resource,
    gpu_va: u64,
    icount: u32,
    bytes: u64,
    /// [`now_ms`] of its last use: one unused for [`idle_ms`] is let go (`sweep`).
    used_ms: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for DecodedIb {}
// SAFETY: as above.
unsafe impl Sync for DecodedIb {}

impl Drop for DecodedIb {
    fn drop(&mut self) {
        DECODED_IB_BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
        retire_resource(self.buffer.clone());
    }
}

struct InitQueue {
    queue: ID3D12CommandQueue,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList4,
    fence: ID3D12Fence,
    event: HANDLE,
    value: u64,
    scratch: ID3D12Resource,
}

// SAFETY: D3D12 objects are free-threaded; the event handle and command
// allocator are only accessed while holding `HwRtManager::init_queue`.
unsafe impl Send for InitQueue {}

impl Drop for InitQueue {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            // SAFETY: owned Win32 event created by `CreateEventW` in `InitQueue::new`.
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }
}

impl InitQueue {
    fn new(device: &ID3D12Device, device5: &ID3D12Device5) -> windows::core::Result<Self> {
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
        let scratch = create_default_buffer(
            device,
            info.ScratchDataSizeInBytes.max(256),
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "hwrt init scratch".into(),
        )?;
        // SAFETY: persistent COMPUTE queue/list/fence/event created once at HwRtManager init.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                ..Default::default()
            })?;
            let alloc: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
            let list: ID3D12GraphicsCommandList4 =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &alloc, None)?;
            crate::host::name(&list, || "hwrt init list".into());
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Self {
                queue,
                alloc,
                list,
                fence,
                event,
                value: 0,
                scratch,
            })
        }
    }

    /// Initialises a newly created TLAS buffer with a valid 0-instance DXR TLAS
    /// on our persistent `COMPUTE` queue so no temporary `DIRECT` queue is ever
    /// created or destroyed mid-frame inside Streamline.
    fn init_empty_tlas(&mut self, gpu_va: u64) -> windows::core::Result<()> {
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: 0,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        // SAFETY: exclusive access under `init_queue` mutex; prior build completed
        // before returning, and `scratch` + `gpu_va` remain live for the wait.
        unsafe {
            self.alloc.Reset()?;
            self.list.Reset(&self.alloc, None)?;
            self.list.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: self.scratch.GetGPUVirtualAddress(),
                },
                None,
            );
            self.list.Close()?;
            let cl: ID3D12CommandList = self.list.cast()?;
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_check_host_removed("hwrt_init_before");
            self.queue.ExecuteCommandLists(&[Some(cl)]);
            self.value += 1;
            self.queue.Signal(&self.fence, self.value)?;
            if self.fence.GetCompletedValue() < self.value {
                self.fence.SetEventOnCompletion(self.value, self.event)?;
                WaitForSingleObject(self.event, INFINITE);
            }
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_check_host_removed("hwrt_init_after");
        }
        Ok(())
    }
}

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
}

// SAFETY: D3D12 devices, roots, PSOs and synchronized maps are free-threaded.
unsafe impl Send for HwRtManager {}
// SAFETY: as above.
unsafe impl Sync for HwRtManager {}

static STATS: [AtomicU64; 26] = [const { AtomicU64::new(0) }; 26];
// 0: blas_builds, 1: blas_refits, 2: tlas_builds, 3: rehydrates, 4: copies,
// 5: evictions, 6: tlas_hits, 7: tlas_misses, 8: decoded_quant24_vbs,
// 9: decoded_meshlet_ibs, 10: blas_update_fallbacks, 11: blas_waves,
// 12: blas_prep_us, 13: tlas_prep_us, 14: bytes let go with evictions,
// 15: title buffer releases that held something of ours, 16: BLAS let go for
// being idle, 17: built again from a kept build, 18: samples read, 19: sampled
// instances naming a structure we did not have, 20: table_ring_hits,
// 21: table_ring_uploads, 22: blas_pool_hits, 23: blas_pool_misses,
// 24: blas_compacted, 25: blas_compact_saved_bytes

/// Per-window (5 s) microsecond accumulators for `hwrt perf` summaries:
/// 0: blas_prep_us, 1: q24_us, 2: mib_us, 3: vq_us, 4: table_us, 5: tlas_us.
static PERF_US: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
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
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: plain committed UPLOAD buffer creation + persistent map for
        // the versioned BLAS remap table ring (lives in system RAM with zero
        // local VRAM cost).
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
            let map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&console_va)
                && existing.size >= need
                && existing.allow_update == allow_update
                && existing.base_flags == base_flags
                && existing.update_scratch == update_scratch
                && existing.num_descs == num_descs
                && geom_keys_match(&existing.geom_keys, geoms)
                && existing.can_reuse_in_place()
            {
                existing.compact_seq.store(0, Ordering::Release);
                existing.compact_sub.store(0, Ordering::Release);
                existing.stamp();
                return Some(AsLease::acquire(existing.clone()));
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
            let map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&console_va)
                && existing.size >= need
                && existing.allow_update == allow_update
                && existing.base_flags == base_flags
                && existing.update_scratch == update_scratch
                && existing.num_descs == num_descs
                && existing.geom_keys == geom_keys
                && existing.can_reuse_in_place()
            {
                existing.compact_seq.store(0, Ordering::Release);
                existing.compact_sub.store(0, Ordering::Release);
                existing.stamp();
                return Some(AsLease::acquire(existing.clone()));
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
        )
    }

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
    ) -> Option<AsLease> {
        let alloc_size = blas_alloc_size(need);
        let pooled = if blas_poolable(alloc_size) {
            let finished = crate::host::submissions().1;
            BLAS_POOL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(alloc_size, finished)
        } else {
            None
        };
        let (buffer, gpu_va, actual_size) = match pooled {
            Some(reused) => {
                STATS[22].fetch_add(1, Ordering::Relaxed);
                reused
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
                (buffer, gpu_va, alloc_size)
            }
        };
        BVH_BYTES.fetch_add(actual_size, Ordering::Relaxed);
        let entry = Arc::new(HostAs {
            kind: AsKind::Blas,
            buffer,
            gpu_va,
            size: actual_size,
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
        });
        if check_on() {
            check::reborn(gpu_va);
        }
        {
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
        });
        let replaced = {
            let mut map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            let prev = map.insert(console_va, entry.clone());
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
    /// `submitted_blas_map` stays write-locked so no TLAS build/resolve can race
    /// across the replacement boundary.
    fn publish_blas_batch(&self, entries: Vec<(u64, Arc<HostAs>)>) {
        if entries.is_empty() {
            return;
        }
        let mut displaced: Vec<Arc<HostAs>> = Vec::new();
        let mut held_tlases: Vec<Arc<HostAs>> = Vec::new();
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
                    continue;
                }
                changed = true;
                let gpu_va = entry.gpu_va;
                if let Some(old) = map.insert(console_va, entry) {
                    old.let_go.store(check::REPLACED, Ordering::Relaxed);
                    displaced.push(old);
                }
                self.table_delta
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .note_insert(console_va, gpu_va);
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
        #[cfg(feature = "diagnostics")]
        crate::host::wbi_probe_host_detail("hwrt_publish_blas", || {
            format!("changed={changed} displaced={displaced_n}")
        });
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
        let may_evict = {
            let mut lv = self.live.lock().unwrap_or_else(|e| e.into_inner());
            if now.saturating_sub(lv.last_sweep_ms) < 1000 {
                return;
            }
            lv.last_sweep_ms = now;
            idle > 0
                && lv.first_ok_ms != 0
                && now.saturating_sub(lv.first_ok_ms) >= idle
                && now.saturating_sub(lv.last_ok_ms) <= 3000
        };
        let vram_pressured = crate::host::host()
            .and_then(|h| h.video_memory())
            .is_some_and(|[budget, used, ..]| {
                budget > 0 && u128::from(used) * 100 >= u128::from(budget) * 85
            });
        let host_pressured = crate::residency::pressured();
        let pressured = vram_pressured || host_pressured;
        if pressured {
            let finished = crate::host::submissions().1;
            let keep = if host_pressured { 16 << 20 } else { 32 << 20 };
            let trimmed = BLAS_POOL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .trim_ready(finished, keep);
            if !trimmed.is_empty() {
                retire_resources(trimmed);
            }
        }
        // Under default settings (`VICTORY_HW_RT_IDLE_S` unset), only LRU-evict
        // mapped BLASes past generous headroom (1 GiB pressured / 1.5 GiB normal)
        // when every live TLAS is actively rebuilt within the idle window
        // (matching dakisback2 f2617c2 to prevent dangling BLAS VAs inside
        // long-lived TLASes and `remap_missed` RT dropouts).
        let target_bvh: u64 = if pressured { 1024 << 20 } else { 1536 << 20 };
        let over_bvh_headroom = idle_ms_explicit() || BVH_BYTES.load(Ordering::Relaxed) > target_bvh;
        let may_evict = may_evict && over_bvh_headroom;
        let cutoff = now.saturating_sub(idle);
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
                && (idle_ms_explicit() || oldest_tlas_age < idle)
            {
                let mut to_reclaim = if idle_ms_explicit() {
                    u64::MAX
                } else {
                    BVH_BYTES.load(Ordering::Relaxed).saturating_sub(target_bvh)
                };
                let mut cold: Vec<(u64, u64, u64)> = sub
                    .iter()
                    .filter_map(|(&va, e)| {
                        let last = e.seen_ms.load(Ordering::Relaxed);
                        (last < cutoff).then_some((last, va, e.size))
                    })
                    .collect();
                if !idle_ms_explicit() {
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
        let cm_span = if crate::cardmeter::pipelines() {
            crate::cardmeter::begin_named(&list.list, "hwrt_blas")
        } else {
            crate::cardmeter::Span::NONE
        };
        let uav_barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };

        for r in wave.iter() {
            list.keep(&r.dest_as.buffer);
            if let Some(ref src) = r.src_as {
                list.keep(&src.buffer);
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
            let mut barriers: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(wave.len() + 1);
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
                    barriers.push(buf_barrier(
                        &r.dest_as.buffer,
                        D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        SYNC_AS_READ,
                        D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        ACCESS_AS_RW,
                    ));
                }
                emit_buffer_barriers(&list7, &barriers);
            }
        } else {
            // SAFETY: open list.
            unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        }
        crate::cardmeter::end(&list.list, cm_span);
        STATS[11].fetch_add(1, Ordering::Relaxed);

        let mut builds = 0u64;
        let mut refits = 0u64;
        let mut fallbacks = 0u64;
        let mut pb_items: Vec<(u64, Option<Arc<HostAs>>, &[(u64, u32)])> = Vec::new();
        let mut published: Vec<(u64, Arc<HostAs>)> = Vec::with_capacity(wave.len());
        for r in wave.drain(..) {
            if !r.postbuild.is_empty() {
                pb_items.push((r.dest_as.gpu_va, Some(r.dest_as.0.clone()), r.postbuild));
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
    ) {
        if prepared.is_empty() {
            stage.clear();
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
        // Ensure prior skinning/compute/copy writes to VBs/IBs and prior BLAS
        // builds are visible to this batch.
        if let Some(list7) = self.enhanced_list7(list) {
            // Stage-scoped global barrier: sync prior shading/copy/AS writes
            // only into `BUILD_RAYTRACING_ACCELERATION_STRUCTURE` without
            // stalling graphics/pixel pipelines.
            // SAFETY: open list.
            unsafe {
                emit_global_barrier(
                    &list7,
                    D3D12_GLOBAL_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING
                            | D3D12_BARRIER_SYNC_COPY
                            | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        SyncAfter: D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                            | D3D12_BARRIER_ACCESS_COPY_DEST
                            | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE
                            | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                            | ACCESS_AS_RW,
                    },
                );
            }
        } else {
            // SAFETY: open list.
            unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        }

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
            // so even a first-time fallback rebuild is refittable on subsequent frames.
            let mut cur_base_flags = pb.flags.0 & !PERFORM_UPDATE;
            if pb.was_update_req {
                cur_base_flags |= ALLOW_UPDATE;
            }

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
                    let map = self.as_map.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(src_entry) = map.get(&pb.source_va)
                        && src_entry.kind == AsKind::Blas
                        && (src_entry.submitted.load(Ordering::Acquire)
                            || built_in_batch.contains(&pb.source_va))
                        && src_entry.allow_update
                        && src_entry.update_scratch > 0
                        && (cur_base_flags & !ALLOW_COMPACT)
                            == (src_entry.base_flags & !ALLOW_COMPACT)
                        && geom_keys_match(&src_entry.geom_keys, &host_geoms)
                    {
                        let uf = src_entry.base_flags | PERFORM_UPDATE;
                        let us = src_entry.update_scratch;
                        if pb.dest_va == pb.source_va && src_entry.can_reuse_in_place() {
                            let a = src_entry.clone();
                            RefitPlan::Ready(a.clone(), AsLease::acquire(a), uf, us)
                        } else if let Some(dst_entry) = map.get(&pb.dest_va)
                            && dst_entry.kind == AsKind::Blas
                            && dst_entry.gpu_va != src_entry.gpu_va
                            && dst_entry.size >= src_entry.size
                            && dst_entry.allow_update == src_entry.allow_update
                            && dst_entry.base_flags == src_entry.base_flags
                            && dst_entry.update_scratch == src_entry.update_scratch
                            && dst_entry.geom_keys == src_entry.geom_keys
                            && dst_entry.can_reuse_in_place()
                        {
                            RefitPlan::Ready(
                                src_entry.clone(),
                                AsLease::acquire(dst_entry.clone()),
                                uf,
                                us,
                            )
                        } else {
                            RefitPlan::AllocDest(src_entry.clone())
                        }
                    } else {
                        RefitPlan::None
                    }
                };
                match plan {
                    RefitPlan::Ready(src_as, dest_as, uf, us) => Some((src_as, dest_as, uf, us)),
                    RefitPlan::AllocDest(src_as) => self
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
                        }),
                    RefitPlan::None => None,
                }
            } else {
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
                    let build_flags =
                        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(cur_base_flags);
                    let allow_update = (cur_base_flags & ALLOW_UPDATE) != 0;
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
        self.emit_blas_wave(list, list4, &mut wave, wave_scratch);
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
                                    host_geoms.push(Self::inactive_triangle_geom(gflags));
                                    continue;
                                };
                                sh.refresh(list, vertex_buffer, vbytes);
                                list.keep(&sh.buffer);
                                let host_vb = sh.gpu(vertex_buffer);
                                if host_vb == 0
                                    || !host_vb.is_multiple_of(valign)
                                    || !vstride.is_multiple_of(valign)
                                {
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
                                        host_geoms.push(Self::inactive_triangle_geom(gflags));
                                        continue;
                                    };
                                    sh.refresh(list, index_buffer, ibytes);
                                    list.keep(&sh.buffer);
                                    let host_ib = sh.gpu(index_buffer);
                                    if host_ib == 0 || !host_ib.is_multiple_of(isize) {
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
                    self.flush_blas_batch(list, &list4, &mut stage, &mut prepared);
                }
            }
        }
        self.flush_blas_batch(list, &list4, &mut stage, &mut prepared);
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
            let want_log = tlas_n <= 5 || tlas_n.is_multiple_of(600);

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
                list.defer_host(move || {
                    let Some(mgr) = manager() else { return };
                    let t0 = std::time::Instant::now();
                    let this_sub = crate::host::submissions().0;
                    let seq = mgr.tlas_build_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let build_us = crate::host::now_us();
                    let (old_graveyard, slot_byte_off, table_mask) = {
                        let sub_map = mgr.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner());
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
                        (old, off, mask)
                    };
                    let packed = u64::from(slot_byte_off) | (u64::from(table_mask) << 32);
                    // SAFETY: `meta_addr` is a 256-byte aligned 16-byte slice
                    // from `list.scratch(16)` owned by this `HostList` until
                    // `reset()` (which drops `deferred.copies` before returning
                    // scratch chunks).
                    unsafe {
                        (meta_addr as *mut u64).write(packed);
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
                        let src_ready = buf_barrier(
                            &src_shadow.buffer,
                            D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY,
                            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                                | D3D12_BARRIER_ACCESS_COPY_DEST,
                            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                        );
                        emit_buffer_barriers(list7, &[src_ready]);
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
                        if let (Some((seen, _)), Some(rb)) = (&target, &sample_rb) {
                            let seen_to_src = buf_barrier(
                                seen,
                                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                            );
                            emit_buffer_barriers(list7, &[inst_to_build, seen_to_src]);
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
                            emit_buffer_barriers(list7, &[inst_to_build]);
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
                            ACCESS_AS_RW,
                            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        );
                        emit_buffer_barriers(list7, &[sync_tlas]);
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
                if let Some(ref list7) = list7 {
                    let as_done = buf_barrier(
                        &dest_as.buffer,
                        D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                        SYNC_AS_READ,
                        D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
                        ACCESS_AS_RW,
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
                    list4.ResourceBarrier(&[uav_barrier, inst_to_uav]);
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
                tracing::info!(
                    tlas_builds = tlas_n,
                    blas_builds = STATS[0].load(Ordering::Relaxed),
                    blas_refits = STATS[1].load(Ordering::Relaxed),
                    blas_update_fb = STATS[10].load(Ordering::Relaxed),
                    blas_waves = STATS[11].load(Ordering::Relaxed),
                    blas_prep_ms = STATS[12].load(Ordering::Relaxed) / 1000,
                    tlas_prep_ms = STATS[13].load(Ordering::Relaxed) / 1000,
                    tbl_hits = STATS[20].load(Ordering::Relaxed),
                    tbl_ups = STATS[21].load(Ordering::Relaxed),
                    blas_pool_hits = STATS[22].load(Ordering::Relaxed),
                    blas_pool_misses = STATS[23].load(Ordering::Relaxed),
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
                if dest_va == 0 || info_type == 0x10 {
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
                let sh = crate::shadow::find(dest_va, bytes);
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
                                            ACCESS_AS_RW,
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
        let host = host()?;
        if !supported(&host.device) {
            tracing::warn!(
                tier = raytracing_tier(&host.device).0,
                "VICTORY_HW_RT=1 requested, but host GPU lacks DXR 1.1"
            );
            return None;
        }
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

/// Returns the host DXR TLAS GPU VA for `console_tlas_va` (keeping its buffer
/// alive on `list`), or the valid empty dummy TLAS if not built yet.
pub(crate) fn tlas_gpu_va(list: &HostList, console_tlas_va: u64) -> u64 {
    let Some(mgr) = manager() else { return 0 };
    if console_tlas_va != 0 {
        let map = mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&console_tlas_va) {
            STATS[6].fetch_add(1, Ordering::Relaxed);
            entry.traced_us.fetch_max(crate::host::now_us(), Ordering::Relaxed);
            list.keep(&entry.buffer);
            return entry.gpu_va;
        }
        STATS[7].fetch_add(1, Ordering::Relaxed);
    }
    list.keep(&mgr.empty_tlas.buffer);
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
mod check {
    use super::*;
    use std::collections::VecDeque;

    /// Why a BLAS left the map ([`HostAs::let_go`]).
    pub(super) const IDLE: u8 = 1;
    pub(super) const TITLE: u8 = 2;
    pub(super) const REPLACED: u8 = 3;
    pub(super) const STALE: u8 = 4;
    pub(super) const NEXT_BUILD: u8 = 5;
    const REASONS: [&str; 6] = [
        "otherwise",
        "idle, let go by the sweep",
        "the title released its buffer",
        "outgrown or changed, replaced by a new one",
        "held for a TLAS neither built nor traced for 60 s, evicted with it",
        "idle, held by the list of its TLAS's next build",
    ];
    /// Readback slots in flight with the check on (every build is copied back).
    pub(super) const SLOTS: usize = 160;
    /// Builds of a TLAS remembered.
    const BUILDS: usize = 24;
    /// TLAS addresses remembered.
    const TLASES: usize = 256;
    /// How long a tombstone is kept.
    const TOMB_US: u64 = 180_000_000;

    struct Tomb {
        at_us: u64,
        /// When a new structure got the same address (0: none yet).
        reused_us: u64,
        console_va: u64,
        size: u64,
        reason: u8,
    }

    struct Build {
        at_us: u64,
        /// The last bind for tracing while this was the TLAS's newest build.
        traced_us: u64,
        /// The host BLAS addresses the card was given (sorted), once copied back.
        named: Option<Vec<u64>>,
        /// Addresses already reported for this build.
        said: Vec<u64>,
        /// Superseded by a newer build: `traced_us` is final.
        done: bool,
    }

    #[derive(Default)]
    struct State {
        tombs: HashMap<u64, Tomb>,
        tlas: HashMap<u64, VecDeque<Build>>,
        builds: u64,
        checked: u64,
        unsampled: u64,
        /// Named after being let go, by reason.
        named_gone: [u64; 6],
        /// Traced after being let go, by reason, and the longest lag of each (us).
        traced_gone: [u64; 6],
        worst_lag_us: [u64; 6],
        said: u64,
        last_prune_us: u64,
        last_summary_us: u64,
    }

    fn state() -> std::sync::MutexGuard<'static, State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| {
            tracing::info!(
                "hwrt check (VICTORY_HW_RT_CHECK=1): every TLAS build's BLAS addresses are copied back and checked against the BLAS let go"
            );
            Mutex::new(State::default())
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
    }

    /// A BLAS's last holder let it go.
    pub(super) fn buried(gpu_va: u64, console_va: u64, size: u64, reason: u8) {
        let now = crate::host::now_us();
        let mut s = state();
        s.tombs.insert(gpu_va, Tomb { at_us: now, reused_us: 0, console_va, size, reason: reason.min(5) });
        if now.saturating_sub(s.last_prune_us) > 5_000_000 {
            s.last_prune_us = now;
            s.tombs.retain(|_, t| now.saturating_sub(t.at_us) < TOMB_US);
        }
    }

    /// A new structure at `gpu_va`: a tombstone there is of an earlier one.
    pub(super) fn reborn(gpu_va: u64) {
        let now = crate::host::now_us();
        if let Some(t) = state().tombs.get_mut(&gpu_va)
            && t.reused_us == 0
        {
            t.reused_us = now;
        }
    }

    /// A build of a TLAS readback slots were all busy for, or whose copy had not
    /// landed when it was read: not checked.
    pub(super) fn unsampled() {
        state().unsampled += 1;
    }

    /// A build of `tlas` is recorded at `at_us`; `traced_us`: its host
    /// structure's last bind for tracing, which closes the build before.
    pub(super) fn built(tlas: u64, at_us: u64, traced_us: u64) {
        let mut s = state();
        s.builds += 1;
        if !s.tlas.contains_key(&tlas) && s.tlas.len() >= TLASES {
            let oldest = s.tlas.iter().min_by_key(|(_, b)| b.back().map_or(0, |b| b.at_us)).map(|(&va, _)| va);
            if let Some(va) = oldest {
                s.tlas.remove(&va);
            }
        }
        let mut builds = s.tlas.remove(&tlas).unwrap_or_default();
        if let Some(prev) = builds.back_mut() {
            prev.traced_us = prev.traced_us.max(traced_us);
            prev.done = true;
            evaluate(&mut s, tlas, prev);
        }
        if builds.len() >= BUILDS {
            builds.pop_front();
        }
        builds.push_back(Build { at_us, traced_us: 0, named: None, said: Vec::new(), done: false });
        s.tlas.insert(tlas, builds);
    }

    /// The host BLAS addresses the build of `tlas` at `at_us` gave the card.
    pub(super) fn named(tlas: u64, at_us: u64, mut host: Vec<u64>) {
        host.sort_unstable();
        host.dedup();
        let mut s = state();
        s.checked += 1;
        let Some(mut builds) = s.tlas.remove(&tlas) else { return };
        if let Some(b) = builds.iter_mut().find(|b| b.at_us == at_us) {
            b.named = Some(host);
            evaluate(&mut s, tlas, b);
        }
        s.tlas.insert(tlas, builds);
    }

    /// Once a second: each TLAS's last bind for tracing, for its newest build.
    pub(super) fn traced(stamps: &[(u64, u64)]) {
        let mut s = state();
        for &(tlas, traced_us) in stamps {
            let Some(mut builds) = s.tlas.remove(&tlas) else { continue };
            if let Some(b) = builds.back_mut()
                && traced_us > b.at_us
            {
                b.traced_us = b.traced_us.max(traced_us);
                evaluate(&mut s, tlas, b);
            }
            s.tlas.insert(tlas, builds);
        }
    }

    fn evaluate(s: &mut State, tlas: u64, b: &mut Build) {
        let Some(named) = &b.named else { return };
        for &va in named {
            if b.said.contains(&va) {
                continue;
            }
            let Some(t) = s.tombs.get(&va) else { continue };
            // A new structure took the address after it was let go: a build after
            // that was given the new one (the table is filled at submission, after
            // the build is recorded, so a build recorded before it may have been too).
            if t.reused_us != 0 && (t.at_us < b.at_us || t.reused_us <= b.at_us) {
                continue;
            }
            let why = usize::from(t.reason);
            let (kind, lag_us) = if t.at_us < b.at_us {
                s.named_gone[why] += 1;
                ("a TLAS build named a BLAS let go before the build was recorded", b.at_us - t.at_us)
            } else if b.traced_us > t.at_us {
                s.traced_gone[why] += 1;
                let lag = b.traced_us - t.at_us;
                s.worst_lag_us[why] = s.worst_lag_us[why].max(lag);
                ("a TLAS was bound for tracing after a BLAS its build named was let go", lag)
            } else {
                continue;
            };
            b.said.push(va);
            s.said += 1;
            if s.said <= 40 || s.said.is_power_of_two() {
                tracing::error!(
                    times = s.said,
                    tlas = format_args!("{tlas:#x}"),
                    blas = format_args!("{:#x}", t.console_va),
                    host_va = format_args!("{va:#x}"),
                    size = t.size,
                    why = REASONS[why],
                    reused = t.reused_us != 0,
                    lag_ms = lag_us as f64 / 1000.0,
                    build_ago_ms = crate::host::now_us().saturating_sub(b.at_us) as f64 / 1000.0,
                    superseded = b.done,
                    "hwrt check: {kind}"
                );
            }
        }
    }

    /// The counts so far, one line.
    pub(super) fn summary() -> String {
        let s = state();
        let by = |counts: &[u64; 6], lags: Option<&[u64; 6]>| {
            let parts: Vec<String> = (0..6)
                .filter(|&i| counts[i] > 0)
                .map(|i| match lags {
                    Some(l) => format!("{} {} (longest lag {:.1} ms)", counts[i], REASONS[i], l[i] as f64 / 1000.0),
                    None => format!("{} {}", counts[i], REASONS[i]),
                })
                .collect();
            if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
        };
        format!(
            "hwrt check: {} TLAS builds, {} checked, {} not checked (no slot or the copy had not landed); {} BLAS let go remembered; named after being let go: {}; traced after being let go: {}",
            s.builds,
            s.checked,
            s.unsampled,
            s.tombs.len(),
            by(&s.named_gone, None),
            by(&s.traced_gone, Some(&s.worst_lag_us)),
        )
    }

    /// The summary in the log every 10 s (from the sweep, once a second).
    pub(super) fn summary_now_and_then() {
        let now = crate::host::now_us();
        {
            let mut s = state();
            if now.saturating_sub(s.last_summary_us) < 10_000_000 {
                return;
            }
            s.last_summary_us = now;
        }
        tracing::info!("{}", summary());
    }
}

#[cfg(test)]
mod check_tests {
    use super::check;

    fn pause() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }

    /// A trace after a BLAS its build named was let go, and a build naming one
    /// let go before it, are counted with why; one whose address a new structure
    /// took before the build is not.
    #[test]
    fn the_check_finds_blas_let_go_and_named_again() {
        let now = crate::host::now_us;
        // Addresses nothing else here uses.
        let (tlas, other_tlas) = (0x7e57_0000_0000u64, 0x7e57_0100_0000u64);
        let (blas, reused) = (0x7e57_1000_0000u64, 0x7e57_2000_0000u64);
        let first = now();
        check::built(tlas, first, 0);
        check::named(tlas, first, vec![blas]);
        pause();
        check::buried(blas, 0x1234_0000, 4096, check::IDLE);
        pause();
        check::traced(&[(tlas, now())]);
        let said = check::summary();
        assert!(said.contains("traced after being let go: 1 idle, let go by the sweep"), "{said}");

        // Let go, then its address taken by a new structure, then named: the new one.
        check::buried(reused, 0x5678_0000, 4096, check::TITLE);
        pause();
        check::reborn(reused);
        pause();
        let built = now();
        check::built(other_tlas, built, 0);
        check::named(other_tlas, built, vec![reused]);
        pause();
        check::traced(&[(other_tlas, now())]);

        let second = now();
        check::built(tlas, second, now());
        check::named(tlas, second, vec![blas]);
        let said = check::summary();
        assert!(said.contains("named after being let go: 1 idle, let go by the sweep;"), "{said}");
        assert!(!said.contains("the title released its buffer"), "{said}");
    }

    /// Dropping a `SlotCommit` without calling `commit` marks its `SlotToken`
    /// abandoned (`u64::MAX`) so abandoned thin recordings never leak readback
    /// slots, whereas calling `commit` records submission, sequence and timestamp.
    #[test]
    fn abandoned_slot_commit_marks_token_for_recycle() {
        let abandoned_tok = super::SlotToken::new();
        {
            let _commit = super::SlotCommit::new(abandoned_tok.clone());
            assert_eq!(abandoned_tok.submission.load(super::Ordering::Acquire), 0);
        }
        assert_eq!(abandoned_tok.submission.load(super::Ordering::Acquire), u64::MAX);

        let committed_tok = super::SlotToken::new();
        {
            let commit = super::SlotCommit::new(committed_tok.clone());
            commit.commit(42, 7, 123_456);
        }
        assert_eq!(committed_tok.submission.load(super::Ordering::Acquire), 42);
        assert_eq!(committed_tok.build_seq.load(super::Ordering::Relaxed), 7);
        assert_eq!(committed_tok.build_us.load(super::Ordering::Relaxed), 123_456);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::Dxc::*;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{GUID, HRESULT as WinHr, PCWSTR};

    /// Serializes tests that share global `STATS` and `HwRtManager`.
    static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn dxc_compile_and_disasm(source: &str, entry: &str, profile: &str) -> (Vec<u8>, String) {
        type Create = unsafe extern "system" fn(
            *const GUID,
            *const GUID,
            *mut *mut std::ffi::c_void,
        ) -> WinHr;
        unsafe {
            let module = LoadLibraryW(windows::core::w!("dxcompiler.dll"))
                .expect("load dxcompiler.dll");
            let sym = GetProcAddress(module, windows::core::s!("DxcCreateInstance"))
                .expect("DxcCreateInstance");
            let create: Create = std::mem::transmute(sym);
            let mut raw = std::ptr::null_mut();
            create(&CLSID_DxcCompiler, &IDxcCompiler3::IID, &mut raw)
                .ok()
                .expect("create IDxcCompiler3");
            let compiler = IDxcCompiler3::from_raw(raw);

            let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
            let owned = [
                wide("-T"),
                wide(profile),
                wide("-E"),
                wide(entry),
                wide("-O3"),
            ];
            let args: Vec<PCWSTR> = owned.iter().map(|a| PCWSTR(a.as_ptr())).collect();
            let buf = DxcBuffer {
                Ptr: source.as_ptr().cast(),
                Size: source.len(),
                Encoding: DXC_CP_UTF8.0,
            };
            let res: IDxcResult = compiler
                .Compile(&buf, Some(&args), None)
                .expect("DXC Compile");
            let status = res.GetStatus().expect("GetStatus");
            if status.is_err() {
                let err_txt = res
                    .GetErrorBuffer()
                    .map(|b| {
                        String::from_utf8_lossy(std::slice::from_raw_parts(
                            b.GetBufferPointer().cast::<u8>(),
                            b.GetBufferSize(),
                        ))
                        .into_owned()
                    })
                    .unwrap_or_default();
                panic!("DXC compile failed ({status:?}): {err_txt}");
            }
            let blob = res.GetResult().expect("GetResult");
            let bytes = std::slice::from_raw_parts(
                blob.GetBufferPointer().cast::<u8>(),
                blob.GetBufferSize(),
            )
            .to_vec();

            let dbuf = DxcBuffer {
                Ptr: bytes.as_ptr().cast(),
                Size: bytes.len(),
                Encoding: 0,
            };
            let dres: IDxcResult = compiler.Disassemble(&dbuf).expect("DXC Disassemble");
            let dblob = dres.GetResult().expect("Disassemble GetResult");
            let disasm = String::from_utf8_lossy(std::slice::from_raw_parts(
                dblob.GetBufferPointer().cast::<u8>(),
                dblob.GetBufferSize(),
            ))
            .into_owned();
            (bytes, disasm)
        }
    }

    fn make_buffer(
        device: &ID3D12Device,
        heap_type: D3D12_HEAP_TYPE,
        bytes: u64,
        flags: D3D12_RESOURCE_FLAGS,
        state: D3D12_RESOURCE_STATES,
    ) -> ID3D12Resource {
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: heap_type,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: bytes.max(256),
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        Flags: flags,
                        ..Default::default()
                    },
                    state,
                    None,
                    &mut res,
                )
                .expect("CreateCommittedResource");
        }
        res.expect("buffer")
    }

    #[test]
    fn dxr11_hardware_probe_and_dump() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        assert!(supported(&host.device), "host GPU does not support DXR 1.1");

        const HLSL: &str = r#"
#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), SRV(t0, space=1), UAV(u0, space=1), RootConstants(num32BitConstants=4, b0, space=0)"
cbuffer Params : register(b0, space0) { uint ray_flags; uint mask; uint commit_nonopaque; uint abort_after_first; };
RaytracingAccelerationStructure g_tlas : register(t0, space1);
RWByteAddressBuffer g_out : register(u0, space1);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    RayDesc ray;
    ray.Origin = float3(0.25, 0.25, -2.0);
    ray.TMin = 0.001;
    ray.Direction = float3(0.0, 0.0, 1.0);
    ray.TMax = 100.0;
    RayQuery<RAY_FLAG_NONE> q;
    q.TraceRayInline(g_tlas, ray_flags, mask, ray);
    while (q.Proceed()) {
        if (q.CandidateType() == CANDIDATE_NON_OPAQUE_TRIANGLE && commit_nonopaque != 0) {
            q.CommitNonOpaqueTriangleHit();
        }
    }
    g_out.Store4(0, uint4(q.CommittedStatus(), asuint(q.CommittedRayT()), asuint(q.CommittedTriangleBarycentrics().x), asuint(q.CommittedTriangleBarycentrics().y)));
    g_out.Store4(16, uint4(q.CommittedTriangleFrontFace() ? 1u : 0u, q.CommittedInstanceID(), q.CommittedInstanceIndex(), q.CommittedInstanceContributionToHitGroupIndex()));
}
"#;
        let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
        let mgr = manager().expect("HwRtManager init");
        assert_ne!(mgr.empty_tlas.gpu_va, 0);

        // End-to-end test through HwRtManager:
        // 1. Build BLAS at fake console VA 0x1000_0000 from title-RAM vertex buffer.
        // 2. Copy (COMPACT) BLAS to fake console VA 0x2000_0000.
        // 3. Build TLAS at fake console VA 0x3000_0000 with 2 instances:
        //    - instance 0 pointing to MISSING console BLAS VA 0xDEAD_BEEF (must be safely masked off!)
        //    - instance 1 pointing to COPIED console BLAS VA 0x2000_0000 (InstanceID=0x777, Contrib=0x33)
        // 4. Trace ray via RayQuery against `tlas_gpu_va(0x3000_0000)` and assert exact hit!
        let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let vb_va = verts.as_ptr() as u64;
        let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 2]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x999 | (0xFF << 24),
                _bitfield2: 0x11,
                AccelerationStructure: 0xDEAD_BEEF_0000,
            },
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x777 | (0xFF << 24),
                _bitfield2: 0x33,
                AccelerationStructure: 0x2000_0000,
            },
        ]);
        let inst_va = insts.as_ptr() as u64;
        let postbuild_box: Box<[u64; 2]> = Box::new([0, 0]);
        let pb_va = postbuild_box.as_ptr() as u64;

        let list = host.new_list().expect("new_list");
        let mut draw_state = crate::draw::State::default();

        // 1. Build BLAS + request CURRENT_SIZE postbuild info
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: 0x1000_0000,
                source_va: 0,
                is_tlas: false,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: 0,
                geometries: vec![OwnedGeometry::Triangles {
                    flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                    transform3x4: 0,
                    index_format: 0,
                    vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                    index_count: 0,
                    vertex_count: 3,
                    index_buffer: 0,
                    vertex_buffer: vb_va,
                    vertex_stride: 12,
                }],
                postbuild: vec![(pb_va, 3)],
            },
        );
        // 2. Compact/copy BLAS 0x1000_0000 -> 0x2000_0000
        mgr.execute_copy(&list, 0x2000_0000, 0x1000_0000, 1);
        // 3. Build TLAS at 0x3000_0000 (runs GPU remap_instances shader + DXR TLAS build!)
        mgr.execute_build(
            &list,
            &mut draw_state,
            &OwnedBuild {
                dest_va: 0x3000_0000,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 2,
                instance_descs_va: inst_va,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );

        let host_tlas_va = tlas_gpu_va(&list, 0x3000_0000);
        assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);

        let out_uav = make_buffer(
            &host.device,
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let readback = make_buffer(
            &host.device,
            D3D12_HEAP_TYPE_READBACK,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );

        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            list.keep(&root);
            list.keep(&pso);
            list.keep(&out_uav);
            list.keep(&readback);
            let params: [u32; 4] = [0, 0xFF, 1, 0];
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
            list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
            list.list.SetComputeRoot32BitConstants(2, 4, params.as_ptr().cast(), 0);
            list.list.Dispatch(1, 1, 1);
            list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&out_uav),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
            }]);
            list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 32);
        }

        unsafe { list.list.Close().expect("Close") };
        host.execute(&[&list]);
        let _ = (&verts, &insts);

        unsafe {
            let mut rb_ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut rb_ptr)).unwrap();
            let out = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 8).to_vec();
            readback.Unmap(0, None);
            assert_eq!(out[0], 1, "expected COMMITTED_TRIANGLE_HIT");
            assert!((f32::from_bits(out[1]) - 2.0).abs() < 1e-4, "t={}", f32::from_bits(out[1]));
            assert_eq!(out[5], 0x777, "InstanceID from remapped copied BLAS");
            assert_eq!(out[6], 1, "InstanceIndex (slot 1; slot 0 was missing BLAS)");
            assert_eq!(out[7], 0x33, "InstanceContributionToHitGroupIndex");
            assert!(postbuild_box[0] > 0, "CURRENT_SIZE postbuild info must be copied back to title RAM");
        }
    }

    #[test]
    fn dxr11_blas_refit_and_concurrent_batch() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        assert!(supported(&host.device), "host GPU does not support DXR 1.1");

        const HLSL: &str = r#"
#define RS "SRV(t0, space=1), UAV(u0, space=1)"
RaytracingAccelerationStructure g_tlas : register(t0, space1);
RWByteAddressBuffer g_out : register(u0, space1);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    RayDesc ray;
    ray.Origin = float3(0.25, 0.25, -2.0);
    ray.TMin = 0.001;
    ray.Direction = float3(0.0, 0.0, 1.0);
    ray.TMax = 100.0;
    RayQuery<RAY_FLAG_NONE> q;
    q.TraceRayInline(g_tlas, 0, 0xFF, ray);
    while (q.Proceed()) {}
    g_out.Store4(0, uint4(q.CommittedStatus(), asuint(q.CommittedRayT()), q.CommittedInstanceID(), q.CommittedInstanceIndex()));
}
"#;
        let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
        let mgr = manager().expect("HwRtManager init");

        // Two dynamic triangles initially at z = 0.0 (tri A) and z = 5.0 (tri B).
        let mut verts_a: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let mut verts_b: Box<[f32; 9]> = Box::new([0.0, 0.0, 5.0, 1.0, 0.0, 5.0, 0.0, 1.0, 5.0]);
        let vb_a = verts_a.as_ptr() as u64;
        let vb_b = verts_b.as_ptr() as u64;
        let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 2]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0xAAA | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: 0x4100_0000,
            },
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0xBBB | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: 0x4200_0000,
            },
        ]);
        let inst_va = insts.as_ptr() as u64;

        let build_flags = (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0
            | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0)
            as u32;
        let update_flags = build_flags
            | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;

        let make_tri = |vb: u64| OwnedGeometry::Triangles {
            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
            transform3x4: 0,
            index_format: 0,
            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
            index_count: 0,
            vertex_count: 3,
            index_buffer: 0,
            vertex_buffer: vb,
            vertex_stride: 12,
        };

        let out_uav = make_buffer(
            &host.device,
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let readback = make_buffer(
            &host.device,
            D3D12_HEAP_TYPE_READBACK,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        let (root, pso) = unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            (root, pso)
        };

        let trace_once = |tlas_va: u64| -> [u32; 4] {
            let list = host.new_list().expect("new_list");
            let host_tlas_va = tlas_gpu_va(&list, tlas_va);
            assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
            unsafe {
                list.keep(&root);
                list.keep(&pso);
                list.keep(&out_uav);
                list.keep(&readback);
                list.list.SetComputeRootSignature(&root);
                list.list.SetPipelineState(&pso);
                list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
                list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
                list.list.Dispatch(1, 1, 1);
                list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&out_uav),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        }),
                    },
                }]);
                list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
                list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&out_uav),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                            StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        }),
                    },
                }]);
                list.list.Close().expect("Close");
            }
            host.execute(&[&list]);
            unsafe {
                let mut rb_ptr = std::ptr::null_mut();
                readback.Map(0, None, Some(&mut rb_ptr)).unwrap();
                let words = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
                let res = [words[0], words[1], words[2], words[3]];
                readback.Unmap(0, None);
                res
            }
        };

        // Pass 1: Concurrent batched initial build of both BLASes + TLAS.
        let waves_before = STATS[11].load(Ordering::Relaxed);
        {
            let list = host.new_list().expect("new_list");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(
                &list,
                &[
                    OwnedBuild {
                        dest_va: 0x4100_0000,
                        source_va: 0,
                        is_tlas: false,
                        is_rehydrate: false,
                        flags: build_flags,
                        num_descs: 1,
                        instance_descs_va: 0,
                        geometries: vec![make_tri(vb_a)],
                        postbuild: Vec::new(),
                    },
                    OwnedBuild {
                        dest_va: 0x4200_0000,
                        source_va: 0,
                        is_tlas: false,
                        is_rehydrate: false,
                        flags: build_flags,
                        num_descs: 1,
                        instance_descs_va: 0,
                        geometries: vec![make_tri(vb_b)],
                        postbuild: Vec::new(),
                    },
                ],
            );
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: 0x4300_0000,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                        as u32,
                    num_descs: 2,
                    instance_descs_va: inst_va,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            unsafe { list.list.Close().expect("Close") };
            host.execute(&[&list]);
        }
        assert_eq!(
            STATS[11].load(Ordering::Relaxed) - waves_before,
            1,
            "2 independent BLAS builds must run in 1 concurrent wave"
        );
        let hit1 = trace_once(0x4300_0000);
        assert_eq!(hit1[0], 1, "initial hit");
        assert!((f32::from_bits(hit1[1]) - 2.0).abs() < 1e-4, "t1={}", f32::from_bits(hit1[1]));
        assert_eq!(hit1[2], 0xAAA);

        // Pass 2: Move tri A behind tri B (z = 10.0) and move tri B to z = 0.5,
        // then perform in-place concurrent DXR 1.1 PERFORM_UPDATE refits!
        for z in [2usize, 5, 8] {
            verts_a[z] = 10.0;
            verts_b[z] = 0.5;
        }
        let ver_before = mgr.as_map_version.load(Ordering::Relaxed);
        let refits_before = STATS[1].load(Ordering::Relaxed);
        let waves_before = STATS[11].load(Ordering::Relaxed);
        {
            let list = host.new_list().expect("new_list");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(
                &list,
                &[
                    OwnedBuild {
                        dest_va: 0x4100_0000,
                        source_va: 0x4100_0000,
                        is_tlas: false,
                        is_rehydrate: false,
                        flags: update_flags,
                        num_descs: 1,
                        instance_descs_va: 0,
                        geometries: vec![make_tri(vb_a)],
                        postbuild: Vec::new(),
                    },
                    OwnedBuild {
                        dest_va: 0x4200_0000,
                        source_va: 0x4200_0000,
                        is_tlas: false,
                        is_rehydrate: false,
                        flags: update_flags,
                        num_descs: 1,
                        instance_descs_va: 0,
                        geometries: vec![make_tri(vb_b)],
                        postbuild: Vec::new(),
                    },
                ],
            );
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: 0x4300_0000,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                        as u32,
                    num_descs: 2,
                    instance_descs_va: inst_va,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            unsafe { list.list.Close().expect("Close") };
            host.execute(&[&list]);
        }
        assert_eq!(
            STATS[1].load(Ordering::Relaxed) - refits_before,
            2,
            "both BLASes must execute genuine DXR 1.1 PERFORM_UPDATE refits"
        );
        assert_eq!(
            STATS[11].load(Ordering::Relaxed) - waves_before,
            1,
            "2 independent BLAS refits must run in 1 concurrent wave"
        );
        assert_eq!(
            mgr.as_map_version.load(Ordering::Relaxed),
            ver_before,
            "in-place refits must not bump as_map_version"
        );
        let hit2 = trace_once(0x4300_0000);
        assert_eq!(hit2[0], 1, "post-refit hit");
        assert!(
            (f32::from_bits(hit2[1]) - 2.5).abs() < 1e-4,
            "expected refitted tri B at z=0.5 (t=2.5), got t={}",
            f32::from_bits(hit2[1])
        );
        assert_eq!(hit2[2], 0xBBB, "refitted tri B must now be closest hit");
        let _ = (&verts_a, &verts_b, &insts);
    }

    #[test]
    fn submission_ordered_publish_and_precise_tlas_graveyard_pruning() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        if !supported(&host.device) {
            return;
        }
        let mgr = manager().expect("HwRtManager init");
        let (va_a, va_b, va_tlas) = (0x5100_0000u64, 0x5200_0000u64, 0x5300_0000u64);

        // 1. Recording-time allocation does not leak an unsubmitted BLAS into `submitted_blas_map`,
        //    and holding an `AsLease` blocks concurrent in-place reuse.
        let lease_a1 = mgr
            .alloc_or_reuse_blas(va_a, 4096, true, 0, 256, Vec::new(), 1, false)
            .expect("alloc blas A1");
        let a1 = lease_a1.0.clone();
        assert!(!a1.submitted.load(Ordering::Acquire));
        assert!(!mgr.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&va_a));

        // While `lease_a1` is held, a concurrent worker on the same console VA
        // must allocate a separate buffer rather than racing in place.
        let lease_concurrent = mgr
            .alloc_or_reuse_blas(va_a, 4096, true, 0, 256, Vec::new(), 1, false)
            .expect("alloc concurrent");
        assert_ne!(lease_concurrent.gpu_va, a1.gpu_va);
        drop(lease_concurrent);
        drop(lease_a1);

        // Publish A1 and B1 in submission order.
        let lease_b1 = mgr
            .alloc_or_reuse_blas(va_b, 4096, true, 0, 256, Vec::new(), 1, false)
            .expect("alloc blas B1");
        let b1 = lease_b1.0.clone();
        drop(lease_b1);
        mgr.publish_blas_batch(vec![(va_a, a1.clone()), (va_b, b1.clone())]);
        assert!(a1.submitted.load(Ordering::Acquire));
        assert_eq!(
            mgr.submitted_blas_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&va_a)
                .map(|e| e.gpu_va),
            Some(a1.gpu_va)
        );

        // 2. A later frame allocates a replacement A2 at recording time (exceeding
        //    the 64 KiB `BLAS_POOL_MIN_ITEM` bucket so it cannot reuse A1 in place):
        //    `submitted_blas_map` must still serve the already-built A1 until A2 submits!
        let lease_a2 = mgr
            .alloc_or_reuse_blas(va_a, 128 << 10, true, 0, 256, Vec::new(), 1, false)
            .expect("alloc blas A2");
        let a2 = lease_a2.0.clone();
        drop(lease_a2);
        assert_ne!(a2.gpu_va, a1.gpu_va);
        assert_eq!(
            mgr.submitted_blas_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&va_a)
                .map(|e| e.gpu_va),
            Some(a1.gpu_va),
            "unsubmitted replacement must not replace submitted_blas_map prematurely"
        );

        // 3. Build a real TLAS referencing ONLY `va_a` (not `va_b`), execute it on
        //    the GPU, and verify fence-driven `harvest` populates `referenced` with
        //    only `a1.gpu_va` and prunes unrelated `b1` from `graveyard`.
        let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let vb_va = verts.as_ptr() as u64;
        let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x111 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_a,
            },
        ]);
        let inst_va = insts.as_ptr() as u64;
        let make_tri = |dest_va: u64| OwnedBuild {
            dest_va,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 3,
                index_buffer: 0,
                vertex_buffer: vb_va,
                vertex_stride: 12,
            }],
            postbuild: Vec::new(),
        };
        {
            let list = host.new_list().expect("new_list");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(&list, &[make_tri(va_a), make_tri(va_b)]);
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                    num_descs: 1,
                    instance_descs_va: inst_va,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            // SAFETY: closing our newly recorded test list.
            unsafe { list.list.Close().expect("Close") };
            host.execute(&[&list]);
        }
        let real_a = mgr
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_a)
            .expect("real A submitted")
            .clone();
        let real_b = mgr
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_b)
            .expect("real B submitted")
            .clone();
        let tlas = mgr
            .tlas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_tlas)
            .expect("TLAS created")
            .clone();

        // Provisionally insert both `real_a` and unrelated `real_b` into `tlas` before harvest.
        mgr.hold_for_tlases(vec![real_a.clone(), real_b.clone()]);
        assert!(tlas.hold.lock().unwrap_or_else(|e| e.into_inner()).graveyard.contains_key(&real_a.gpu_va));
        assert!(tlas.hold.lock().unwrap_or_else(|e| e.into_inner()).graveyard.contains_key(&real_b.gpu_va));

        // Fence-driven harvest reads the completed copy immediately (no 400 ms wait!)
        // and prunes unrelated `real_b` while keeping referenced `real_a`.
        let _ = mgr.harvest(now_ms());
        {
            let hold = tlas.hold.lock().unwrap_or_else(|e| e.into_inner());
            let refs = hold.referenced.as_ref().expect("referenced set populated after fence");
            assert!(refs.contains(&real_a.gpu_va), "referenced set must include BLAS A");
            assert!(!refs.contains(&real_b.gpu_va), "referenced set must exclude unrelated BLAS B");
            assert!(hold.graveyard.contains_key(&real_a.gpu_va), "graveyard must keep referenced BLAS A");
            assert!(!hold.graveyard.contains_key(&real_b.gpu_va), "graveyard must prune unrelated BLAS B");
        }

        // Subsequent eviction of another unrelated BLAS must not enter `tlas.hold.graveyard` at all.
        let lease_b2 = mgr
            .alloc_or_reuse_blas(va_b, 8192, false, 0, 0, Vec::new(), 1, true)
            .expect("alloc blas B2");
        let b2 = lease_b2.0.clone();
        drop(lease_b2);
        mgr.hold_for_tlases(vec![b2.clone()]);
        assert!(
            !tlas.hold.lock().unwrap_or_else(|e| e.into_inner()).graveyard.contains_key(&b2.gpu_va),
            "slow TLAS with known referenced set must never retain unrelated BLASes"
        );

        // Clean up test entries from the shared manager.
        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        let _ = (&verts, &insts);
    }

    #[test]
    fn pc_build_flags_tunes_tlas_static_and_dynamic_blas_consistently() {
        const ALLOW_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
        const PREFER_FAST_TRACE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0;
        const PREFER_FAST_BUILD: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0;
        const PERFORM_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;

        // TLAS gets PREFER_FAST_TRACE and clears PREFER_FAST_BUILD.
        let tlas = pc_build_flags_with(0x8, false, true, true).0;
        assert_ne!(tlas & PREFER_FAST_TRACE, 0);
        assert_eq!(tlas & PREFER_FAST_BUILD, 0);

        // Static BLAS gets PREFER_FAST_TRACE.
        let static_blas = pc_build_flags_with(0, false, false, true).0;
        assert_ne!(static_blas & PREFER_FAST_TRACE, 0);
        assert_eq!(static_blas & PREFER_FAST_BUILD, 0);

        // Dynamic updatable BLAS gets PREFER_FAST_BUILD on both initial build
        // and PERFORM_UPDATE refit, preserving exact base_flags parity.
        let dyn_init = pc_build_flags_with(ALLOW_UPDATE as u32 | PREFER_FAST_TRACE as u32, false, false, true).0;
        let dyn_refit = pc_build_flags_with((ALLOW_UPDATE | PERFORM_UPDATE | PREFER_FAST_TRACE) as u32, false, false, true).0;
        assert_ne!(dyn_init & PREFER_FAST_BUILD, 0);
        assert_eq!(dyn_init & PREFER_FAST_TRACE, 0);
        assert_eq!(dyn_refit & !PERFORM_UPDATE, dyn_init);

        // Untuned mode preserves console flags while clearing mutual exclusion.
        let raw = pc_build_flags_with((PREFER_FAST_TRACE | PREFER_FAST_BUILD) as u32, false, false, false).0;
        assert_eq!(raw, PREFER_FAST_TRACE);
    }

    #[test]
    fn stale_tlas_sweep_evicts_tlas_from_map_instead_of_leaving_dangling_entry() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        if !supported(&host.device) {
            return;
        }
        let mgr = manager().expect("HwRtManager init");
        let (va_b, va_tlas) = (0x6100_0000u64, 0x6200_0000u64);

        let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x111 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_b,
            },
        ]);
        let blas_build = OwnedBuild {
            dest_va: va_b,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 3,
                index_buffer: 0,
                vertex_buffer: verts.as_ptr() as u64,
                vertex_stride: 12,
            }],
            postbuild: Vec::new(),
        };
        {
            let list = host.new_list().expect("new_list");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(&list, &[blas_build]);
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                    num_descs: 1,
                    instance_descs_va: insts.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            // SAFETY: closing our newly recorded test list.
            unsafe { list.list.Close().expect("Close") };
            host.execute(&[&list]);
        }
        let b1 = mgr
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_b)
            .expect("initial BLAS submitted")
            .clone();
        let tlas = mgr
            .tlas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_tlas)
            .expect("TLAS created")
            .clone();
        let weak_tlas = Arc::downgrade(&tlas);
        drop(tlas);
        let _ = mgr.harvest(now_ms());

        // Replace `va_b` so `b1` enters the TLAS graveyard.
        let lease_b2 = mgr
            .alloc_or_reuse_blas(va_b, 8192, true, 0, 256, Vec::new(), 1, false)
            .expect("alloc replacement BLAS");
        let b2 = lease_b2.0.clone();
        drop(lease_b2);
        mgr.publish_blas_batch(vec![(va_b, b2)]);

        let prev_last_sweep_ms = {
            let mut lv = mgr.live.lock().unwrap_or_else(|e| e.into_inner());
            let prev = lv.last_sweep_ms;
            lv.last_sweep_ms = 0;
            prev
        };
        let t0 = now_ms();

        // Below STALE_TLAS_MS (60 s), the TLAS remains in `tlas_map` with its graveyard intact.
        mgr.sweep(t0 + 15_000);
        assert!(
            mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&va_tlas),
            "TLAS must remain in tlas_map before 60 s STALE_TLAS_MS"
        );
        {
            let t_live = weak_tlas.upgrade().expect("TLAS must remain alive");
            assert!(
                t_live
                    .hold
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .graveyard
                    .contains_key(&b1.gpu_va),
                "TLAS graveyard must keep referenced BLAS before STALE_TLAS_MS"
            );
        }

        // Past STALE_TLAS_MS, `sweep` must evict the stale TLAS from `tlas_map`
        // rather than emptying its graveyard while leaving a dangling TLAS VA.
        mgr.live.lock().unwrap_or_else(|e| e.into_inner()).last_sweep_ms = 0;
        mgr.sweep(t0 + STALE_TLAS_MS + 1_000);
        mgr.live.lock().unwrap_or_else(|e| e.into_inner()).last_sweep_ms = prev_last_sweep_ms;

        assert!(
            !mgr.tlas_map.read().unwrap_or_else(|e| e.into_inner()).contains_key(&va_tlas),
            "stale TLAS must be evicted from tlas_map instead of remaining dangling"
        );
        {
            let t_retired = weak_tlas
                .upgrade()
                .expect("retired stale TLAS stays alive in retire queue until GPU bury");
            assert!(
                t_retired
                    .hold
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .graveyard
                    .contains_key(&b1.gpu_va),
                "retired stale TLAS must keep its graveyard attached until buried"
            );
        }

        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        let _ = (&verts, &insts);
    }

    #[test]
    fn recording_time_replaced_tlas_retains_referenced_blas_in_graveyard() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            return;
        };
        if !supported(&host.device) {
            return;
        }
        let mgr = manager().expect("HwRtManager init");
        let (va_a, va_b, va_tlas) = (0x7100_0000u64, 0x7200_0000u64, 0x7300_0000u64);

        let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let vb_va = verts.as_ptr() as u64;
        let inst_a: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x111 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_a,
            },
        ]);
        let inst_b: Vec<D3D12_RAYTRACING_INSTANCE_DESC> = vec![
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x222 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_b,
            };
            32_768
        ];
        let make_tri = |dest_va: u64| OwnedBuild {
            dest_va,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 3,
                index_buffer: 0,
                vertex_buffer: vb_va,
                vertex_stride: 12,
            }],
            postbuild: Vec::new(),
        };

        // Frame 1: build `t1` referencing only `va_a` (`a1`) and harvest its `g_seen`.
        {
            let list1 = host.new_list().expect("new_list 1");
            let mut draw_state1 = crate::draw::State::default();
            mgr.execute_blas_batch(&list1, &[make_tri(va_a), make_tri(va_b)]);
            mgr.execute_build(
                &list1,
                &mut draw_state1,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                    num_descs: 1,
                    instance_descs_va: inst_a.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            // SAFETY: closing our newly recorded test list.
            unsafe { list1.list.Close().expect("Close list1") };
            host.execute(&[&list1]);
        }
        let a1 = mgr
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_a)
            .expect("BLAS A1 submitted")
            .clone();
        let weak_t1 = {
            let t1 = mgr
                .tlas_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&va_tlas)
                .expect("TLAS 1 created")
                .clone();
            Arc::downgrade(&t1)
        };
        let _ = mgr.harvest(now_ms());

        // Frame 2 (recording time only): build a larger replacement `t2` at `va_tlas` referencing only `va_b`.
        // `t1` is removed from `tlas_map` immediately while `list2` is still recording.
        let list2 = host.new_list().expect("new_list 2");
        let mut draw_state2 = crate::draw::State::default();
        mgr.execute_build(
            &list2,
            &mut draw_state2,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: inst_b.len() as u32,
                instance_descs_va: inst_b.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        {
            let t2 = mgr
                .tlas_map
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&va_tlas)
                .expect("TLAS 2 in tlas_map")
                .clone();
            let t1_alive = weak_t1.upgrade().expect("t1 still alive in deferred list2");
            assert!(!Arc::ptr_eq(&t2, &t1_alive), "recording-time build must displace t1 in tlas_map");
        }

        // Displace `a1` before `list2` executes: replaced `t1` must still receive `a1` in its graveyard.
        let lease_a2 = mgr
            .alloc_or_reuse_blas(va_a, 8192, true, 0, 256, Vec::new(), 1, false)
            .expect("alloc BLAS A2");
        let a2 = lease_a2.0.clone();
        drop(lease_a2);
        mgr.publish_blas_batch(vec![(va_a, a2)]);

        {
            let t1_alive = weak_t1.upgrade().expect("t1 held by deferred list2");
            assert!(
                t1_alive
                    .hold
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .graveyard
                    .contains_key(&a1.gpu_va),
                "recording-time replaced TLAS must retain referenced BLAS in graveyard while still alive"
            );
        }

        // SAFETY: closing our newly recorded test list.
        unsafe { list2.list.Close().expect("Close list2") };
        host.execute(&[&list2]);

        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_a);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_b);
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        mgr.pending_replaced_tlases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|w| w.strong_count() > 0);
        let _ = (&verts, &inst_a, &inst_b);
    }

    #[test]
    fn dxr11_out_of_order_tlas_and_blas_recording_publishes_in_submission_order() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else { return };
        if !supported(&host.device) {
            return;
        }
        let mgr = manager().expect("HwRtManager init");
        let (va_blas, va_tlas) = (0x7400_0000u64, 0x7500_0000u64);

        let verts1: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let verts2: Box<[f32; 18]> = Box::new([
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            2.0, 0.0, 0.0, 3.0, 0.0, 0.0, 2.0, 1.0, 0.0,
        ]);
        let inst_small: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x333 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_blas,
            },
        ]);
        let inst_large: Vec<D3D12_RAYTRACING_INSTANCE_DESC> = vec![
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x444 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_blas,
            };
            32_768
        ];

        // Record `list2` (later in submission order) FIRST in wall-clock time,
        // allocating a larger replacement TLAS and 2-triangle BLAS.
        let list2 = host.new_list().expect("new_list 2");
        let mut draw_state2 = crate::draw::State::default();
        mgr.execute_blas_batch(
            &list2,
            &[OwnedBuild {
                dest_va: va_blas,
                source_va: 0,
                is_tlas: false,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: 0,
                geometries: vec![OwnedGeometry::Triangles {
                    flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                    transform3x4: 0,
                    index_format: 0,
                    vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                    index_count: 0,
                    vertex_count: 6,
                    index_buffer: 0,
                    vertex_buffer: verts2.as_ptr() as u64,
                    vertex_stride: 12,
                }],
                postbuild: Vec::new(),
            }],
        );
        mgr.execute_build(
            &list2,
            &mut draw_state2,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: inst_large.len() as u32,
                instance_descs_va: inst_large.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        let blas2 = mgr
            .as_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_blas)
            .expect("blas2 recorded")
            .clone();
        let tlas2 = mgr
            .tlas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_tlas)
            .expect("tlas2 recorded")
            .clone();

        // Now record `list1` (earlier in submission order) AFTER `list2` in wall-clock time,
        // displacing `blas2` in `as_map` and forcing a different TLAS via `shared_copy`.
        tlas2.shared_copy.store(true, Ordering::Release);
        let list1 = host.new_list().expect("new_list 1");
        let mut draw_state1 = crate::draw::State::default();
        mgr.execute_blas_batch(
            &list1,
            &[OwnedBuild {
                dest_va: va_blas,
                source_va: 0,
                is_tlas: false,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: 1,
                instance_descs_va: 0,
                geometries: vec![OwnedGeometry::Triangles {
                    flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                    transform3x4: 0,
                    index_format: 0,
                    vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                    index_count: 0,
                    vertex_count: 3,
                    index_buffer: 0,
                    vertex_buffer: verts1.as_ptr() as u64,
                    vertex_stride: 12,
                }],
                postbuild: Vec::new(),
            }],
        );
        mgr.execute_build(
            &list1,
            &mut draw_state1,
            &OwnedBuild {
                dest_va: va_tlas,
                source_va: 0,
                is_tlas: true,
                is_rehydrate: false,
                flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                num_descs: inst_small.len() as u32,
                instance_descs_va: inst_small.as_ptr() as u64,
                geometries: Vec::new(),
                postbuild: Vec::new(),
            },
        );
        tlas2.shared_copy.store(false, Ordering::Release);

        // Execute in true submission order: `list1` first, then `list2`.
        // SAFETY: closing our newly recorded test lists.
        unsafe {
            list1.list.Close().expect("Close list1");
            list2.list.Close().expect("Close list2");
        }
        host.execute(&[&list1]);
        host.execute(&[&list2]);

        let final_rec_blas = mgr
            .as_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_blas)
            .expect("final as_map blas")
            .clone();
        let final_sub_blas = mgr
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_blas)
            .expect("final submitted_blas_map blas")
            .clone();
        let final_tlas = mgr
            .tlas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_tlas)
            .expect("final tlas_map tlas")
            .clone();

        assert!(Arc::ptr_eq(&final_rec_blas, &blas2), "as_map must match latest submitted BLAS");
        assert!(Arc::ptr_eq(&final_sub_blas, &blas2), "submitted_blas_map must match latest submitted BLAS");
        assert!(Arc::ptr_eq(&final_tlas, &tlas2), "tlas_map must match latest submitted TLAS");

        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        mgr.pending_replaced_tlases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|w| w.strong_count() > 0);
        let _ = (&verts1, &verts2, &inst_small, &inst_large);
    }

    #[test]
    fn dxr11_multi_geometry_blas_preserves_geometry_index_when_earlier_geometry_is_skipped() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else { return };
        if !supported(&host.device) {
            return;
        }
        const HLSL: &str = r#"
#define RS "SRV(t0), UAV(u0)"
RaytracingAccelerationStructure g_tlas : register(t0);
RWByteAddressBuffer g_out : register(u0);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    RayDesc ray;
    ray.Origin = float3(0.25, 0.25, -2.0);
    ray.TMin = 0.001;
    ray.Direction = float3(0.0, 0.0, 1.0);
    ray.TMax = 100.0;
    RayQuery<RAY_FLAG_NONE> q;
    q.TraceRayInline(g_tlas, 0, 0xFF, ray);
    while (q.Proceed()) {}
    g_out.Store4(0, uint4(q.CommittedStatus(), q.CommittedGeometryIndex(), q.CommittedPrimitiveIndex(), 0));
}
"#;
        let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
        let mgr = manager().expect("HwRtManager init");
        let (va_blas, va_tlas) = (0x7600_0000u64, 0x7700_0000u64);

        let verts: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let insts: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x555 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_blas,
            },
        ]);

        let out_uav = create_default_buffer(
            &host.device,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "hwrt test uav".into(),
        )
        .expect("out_uav");
        let (readback, rb_ptr) = create_readback(&host.device, 256).expect("readback");
        // SAFETY: valid compiled DXIL compute shader and root signature.
        let (root, pso) = unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            (root, pso)
        };

        // Geometry 0 is invalid (vertex_buffer=0, vertex_count=0 -> inactive descriptor);
        // Geometry 1 is the real triangle at z=0. CommittedGeometryIndex() MUST stay 1.
        {
            let list = host.new_list().expect("new_list");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(
                &list,
                &[OwnedBuild {
                    dest_va: va_blas,
                    source_va: 0,
                    is_tlas: false,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                    num_descs: 2,
                    instance_descs_va: 0,
                    geometries: vec![
                        OwnedGeometry::Triangles {
                            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                            transform3x4: 0,
                            index_format: 0,
                            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                            index_count: 0,
                            vertex_count: 0,
                            index_buffer: 0,
                            vertex_buffer: 0,
                            vertex_stride: 12,
                        },
                        OwnedGeometry::Triangles {
                            flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                            transform3x4: 0,
                            index_format: 0,
                            vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                            index_count: 0,
                            vertex_count: 3,
                            index_buffer: 0,
                            vertex_buffer: verts.as_ptr() as u64,
                            vertex_stride: 12,
                        },
                    ],
                    postbuild: Vec::new(),
                }],
            );
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
                    num_descs: 1,
                    instance_descs_va: insts.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            let host_tlas_va = tlas_gpu_va(&list, va_tlas);
            assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
            // SAFETY: open list with live PSO, root signature, TLAS, and UAV/readback buffers.
            unsafe {
                list.keep(&root);
                list.keep(&pso);
                list.keep(&out_uav);
                list.keep(&readback);
                list.list.SetComputeRootSignature(&root);
                list.list.SetPipelineState(&pso);
                list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
                list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
                list.list.Dispatch(1, 1, 1);
                list.list.ResourceBarrier(&[transition(
                    &out_uav,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
                list.list.Close().expect("Close");
            }
            host.execute(&[&list]);
        }

        // SAFETY: `host.execute` waited for GPU completion and `rb_ptr` is persistently mapped.
        let words = unsafe {
            let s = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
            [s[0], s[1], s[2], s[3]]
        };
        assert_eq!(words[0], 1, "expected COMMITTED_TRIANGLE_HIT");
        assert_eq!(
            words[1], 1,
            "GeometryIndex() must remain 1 when geometry 0 is inactive"
        );
        assert_eq!(words[2], 0, "expected PrimitiveIndex() == 0");

        mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
        mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_blas);
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        mgr.table_delta.lock().unwrap_or_else(|e| e.into_inner()).note_evict();
        mgr.as_map_version.fetch_add(1, Ordering::Release);
        let _ = (&verts, &insts);
    }

    #[test]
    fn tlas_table_cap_and_prebuild_bucket_monotonic_hysteresis() {
        // Hysteresis keeps the cached capacity when min_cap <= cached <= 2*min_cap.
        assert_eq!(tlas_table_cap_for(100, 0), 4096);
        assert_eq!(tlas_table_cap_for(100, 8192), 8192);
        assert_eq!(tlas_table_cap_for(100, 16384), 4096);
        assert_eq!(tlas_table_cap_for(3000, 4096), 8192);
        assert_eq!(tlas_table_cap_for(3000, 8192), 8192);
        assert_eq!(tlas_table_cap_for(3000, 16384), 16384);

        // Monotonic bucket rounding always covers `n` (64-step <= 256, 256-step above).
        assert_eq!(tlas_prebuild_bucket(0), 0);
        assert_eq!(tlas_prebuild_bucket(1), 64);
        assert_eq!(tlas_prebuild_bucket(64), 64);
        assert_eq!(tlas_prebuild_bucket(65), 128);
        assert_eq!(tlas_prebuild_bucket(257), 512);
        assert_eq!(tlas_prebuild_bucket(1025), 1280);
        let mut prev = 0;
        for n in [0, 1, 17, 64, 65, 255, 256, 257, 4096, 4097, 65536] {
            let b = tlas_prebuild_bucket(n);
            assert!(b >= n, "bucket({n})={b} must cover n");
            assert!(b >= prev, "bucket must be monotonic");
            prev = b;
        }
    }

    #[test]
    fn cached_blas_table_incremental_updates_and_delta_evict_fallback() {
        let mut tbl = CachedBlasTable::default();
        tbl.rebuild_from_pairs([(0x1000, 0xA000), (0x2000, 0xB000)], 4096);
        assert_eq!(tbl.cap, 4096);
        assert_eq!(tbl.inserted, 2);

        let lookup = |t: &CachedBlasTable, key: u64| -> Option<u64> {
            let mask = (t.cap - 1) as usize;
            let base = (hash_u64(key) as usize) & mask;
            for step in 0..64 {
                let e = t.entries[(base + step) & mask];
                if e[0] == 0 {
                    return None;
                }
                if e[0] == key {
                    return Some(e[1]);
                }
            }
            None
        };

        assert_eq!(lookup(&tbl, 0x1000), Some(0xA000));
        assert_eq!(lookup(&tbl, 0x2000), Some(0xB000));
        assert_eq!(lookup(&tbl, 0x3000), None);

        // Incremental upsert: update existing 0x1000 + insert new 0x3000.
        assert!(tbl.apply_incremental(&[(0x1000, 0xA111), (0x3000, 0xC000)]));
        assert_eq!(tbl.inserted, 3);
        assert_eq!(lookup(&tbl, 0x1000), Some(0xA111));
        assert_eq!(lookup(&tbl, 0x2000), Some(0xB000));
        assert_eq!(lookup(&tbl, 0x3000), Some(0xC000));

        // TableDelta tracks inserts cleanly and switches to full rebuild on evict.
        let mut delta = TableDelta::default();
        delta.note_insert(0x4000, 0xD000);
        assert_eq!(delta.take(), (false, vec![(0x4000, 0xD000)]));
        delta.note_insert(0x5000, 0xE000);
        delta.note_evict();
        delta.note_insert(0x6000, 0xF000);
        assert_eq!(delta.take(), (true, Vec::new()));

        // Zero-alloc `geom_keys_match` must agree with `geom_keys_from_descs`.
        let descs = [
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0x100,
                        IndexFormat: DXGI_FORMAT_R16_UINT,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 30,
                        VertexCount: 12,
                        IndexBuffer: 0x200,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: 0x300,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
            HwRtManager::inactive_aabb_geom(0),
        ];
        let keys = geom_keys_from_descs(&descs);
        assert!(geom_keys_match(&keys, &descs));
        assert!(!geom_keys_match(&keys, &descs[..1]));
        let mut modified = descs;
        modified[0].Anonymous.Triangles.VertexCount = 15;
        assert!(!geom_keys_match(&keys, &modified));
    }

    #[test]
    fn blas_pool_enforces_reuse_lag_fifo_and_byte_cap() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else { return };
        if !supported(&host.device) {
            return;
        }
        let mk = |size: u64, ready_sub: u64| -> PooledBlas {
            let buffer = create_default_buffer(
                &host.device,
                size,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                || format!("hwrt pool test {size}"),
            )
            .expect("create pool test buffer");
            // SAFETY: live D3D12 resource.
            let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
            PooledBlas { ready_sub, size, buffer, gpu_va }
        };

        let mut pool = BlasPool::new();
        let e1 = mk(64 << 10, 100);
        let va1 = e1.gpu_va;
        let e2 = mk(64 << 10, 150);
        let va2 = e2.gpu_va;
        assert!(pool.give(e1, 128 << 10).is_empty());
        assert!(pool.give(e2, 128 << 10).is_empty());

        // Not ready before `finished >= 100`.
        assert!(pool.take(64 << 10, 99).is_none());
        // Ready at `finished == 100`, FIFO pops `e1` first while `e2` stays gated.
        let (_, popped_va, popped_sz) = pool.take(64 << 10, 100).expect("e1 ready at 100");
        assert_eq!(popped_va, va1);
        assert_eq!(popped_sz, 64 << 10);
        assert!(pool.take(64 << 10, 149).is_none());

        // Byte cap evicts oldest entry (`e2` at ready_sub=150) when exceeding 128 KiB.
        let e3 = mk(128 << 10, 200);
        let evicted = pool.give(e3, 128 << 10);
        assert_eq!(evicted.len(), 1, "exceeding pool cap must evict oldest entry");
        // SAFETY: live evicted resource.
        assert_eq!(unsafe { evicted[0].GetGPUVirtualAddress() }, va2);

        // `trim_ready` drops entries ready at `finished >= 200` down to target 0.
        assert!(pool.trim_ready(199, 0).is_empty());
        let trimmed = pool.trim_ready(200, 0);
        assert_eq!(trimmed.len(), 1);
        assert_eq!(pool.bytes, 0);

        // Larger ready half-step bucket up to 2x size satisfies smaller request.
        let e4 = mk(128 << 10, 210);
        let va4 = e4.gpu_va;
        assert!(pool.give(e4, 256 << 10).is_empty());
        let (_, big_va, big_sz) = pool.take(64 << 10, 210).expect("128K bucket satisfies 64K ask");
        assert_eq!((big_va, big_sz), (va4, 128 << 10));
        assert_eq!(pool.bytes, 0);
    }

    #[test]
    fn dxr11_table_ring_hits_incremental_updates_and_batched_postbuild() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else { return };
        if !supported(&host.device) {
            return;
        }
        const HLSL: &str = r#"
#define RS "SRV(t0), UAV(u0)"
RaytracingAccelerationStructure g_tlas : register(t0);
RWByteAddressBuffer g_out : register(u0);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    RayDesc ray;
    ray.Origin = float3(0.25, 0.25, -2.0);
    ray.TMin = 0.001;
    ray.Direction = float3(0.0, 0.0, 1.0);
    ray.TMax = 100.0;
    RayQuery<RAY_FLAG_NONE> q;
    q.TraceRayInline(g_tlas, 0, 0xFF, ray);
    while (q.Proceed()) {}
    g_out.Store4(0, uint4(
        q.CommittedStatus(),
        asuint(q.CommittedRayT()),
        q.CommittedInstanceID(),
        0
    ));
}
"#;
        let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
        let mgr = manager().expect("HwRtManager init");
        // Drain any messages from earlier tests when VICTORY_D3D12_DEBUG=1 is active.
        let _ = host.log_messages();
        let (va_a, va_b, va_c, va_tlas) = (
            0x7800_0000u64,
            0x7900_0000u64,
            0x7A00_0000u64,
            0x7B00_0000u64,
        );
        let verts_a: Box<[f32; 9]> = Box::new([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        let verts_c: Box<[f32; 9]> = Box::new([0.0, 0.0, -0.5, 1.0, 0.0, -0.5, 0.0, 1.0, -0.5]);
        let pb_a: Box<[u64; 2]> = Box::new([0u64; 2]);
        let pb_b: Box<[u64; 2]> = Box::new([0u64; 2]);
        let inst_a: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0xAAA | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_a,
            },
        ]);
        let inst_ac: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 2]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0xAAA | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_a,
            },
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0xCCC | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_c,
            },
        ]);

        let make_tri = |dest_va: u64, vb_va: u64, postbuild: Vec<(u64, u32)>| OwnedBuild {
            dest_va,
            source_va: 0,
            is_tlas: false,
            is_rehydrate: false,
            flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32,
            num_descs: 1,
            instance_descs_va: 0,
            geometries: vec![OwnedGeometry::Triangles {
                flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                transform3x4: 0,
                index_format: 0,
                vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                index_count: 0,
                vertex_count: 3,
                index_buffer: 0,
                vertex_buffer: vb_va,
                vertex_stride: 12,
            }],
            postbuild,
        };

        let out_uav = create_default_buffer(
            &host.device,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "hwrt ring test uav".into(),
        )
        .expect("out_uav");
        let (readback, rb_ptr) = create_readback(&host.device, 256).expect("readback");
        // SAFETY: valid compiled DXIL compute shader and root signature.
        let (root, pso) = unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            (root, pso)
        };

        // Pass 1: Build BLAS A + B with batched postbuild (CompactedSize + CurrentSize), then TLAS #1.
        let ups0 = STATS[21].load(Ordering::Relaxed);
        {
            let list = host.new_list().expect("new_list 1");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(
                &list,
                &[
                    make_tri(va_a, verts_a.as_ptr() as u64, vec![(pb_a.as_ptr() as u64, 0)]),
                    make_tri(va_b, verts_a.as_ptr() as u64, vec![(pb_b.as_ptr() as u64, 3)]),
                ],
            );
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                        as u32,
                    num_descs: 1,
                    instance_descs_va: inst_a.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            // SAFETY: closing newly recorded test list.
            unsafe { list.list.Close().expect("Close 1") };
            host.execute(&[&list]);
        }
        assert!(
            STATS[21].load(Ordering::Relaxed) > ups0,
            "first TLAS after BLAS publish must upload a TableRing slot"
        );
        // Batched postbuild copy-back writes non-zero sizes into title memory.
        // SAFETY: `host.execute` completed the copy-back into `pb_a` and `pb_b`.
        let (compacted_a, current_b) = unsafe {
            (
                std::ptr::read_volatile(pb_a.as_ptr()),
                std::ptr::read_volatile(pb_b.as_ptr()),
            )
        };
        assert!(compacted_a > 0, "batched postbuild CompactedSize must be > 0");
        assert!(current_b > 0, "batched postbuild CurrentSize must be > 0");

        // Pass 2: Rebuild TLAS #2 with NO BLAS map change -> must hit TableRing fast path!
        let hits1 = STATS[20].load(Ordering::Relaxed);
        let ups1 = STATS[21].load(Ordering::Relaxed);
        {
            let list = host.new_list().expect("new_list 2");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                        as u32,
                    num_descs: 1,
                    instance_descs_va: inst_a.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            // SAFETY: closing newly recorded test list.
            unsafe { list.list.Close().expect("Close 2") };
            host.execute(&[&list]);
        }
        assert_eq!(
            STATS[20].load(Ordering::Relaxed) - hits1,
            1,
            "unchanged as_map_version must hit TableRing with zero upload"
        );
        assert_eq!(
            STATS[21].load(Ordering::Relaxed) - ups1,
            0,
            "TableRing fast-path hit must not re-upload"
        );

        // Pass 3: Add BLAS C closer to camera (z=-0.5, t=1.5) via incremental TableDelta
        // upsert, rebuild TLAS #3, and verify inline DXR 1.1 RayQuery hits BLAS C!
        let ups2 = STATS[21].load(Ordering::Relaxed);
        {
            let list = host.new_list().expect("new_list 3");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_blas_batch(&list, &[make_tri(va_c, verts_c.as_ptr() as u64, Vec::new())]);
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                        as u32,
                    num_descs: 2,
                    instance_descs_va: inst_ac.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            let host_tlas_va = tlas_gpu_va(&list, va_tlas);
            assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
            // SAFETY: open list with live PSO, root signature, TLAS, and UAV/readback buffers.
            unsafe {
                list.keep(&root);
                list.keep(&pso);
                list.keep(&out_uav);
                list.keep(&readback);
                list.list.SetComputeRootSignature(&root);
                list.list.SetPipelineState(&pso);
                list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
                list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
                list.list.Dispatch(1, 1, 1);
                list.list.ResourceBarrier(&[transition(
                    &out_uav,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
                list.list.Close().expect("Close 3");
            }
            host.execute(&[&list]);
        }
        assert_eq!(
            STATS[21].load(Ordering::Relaxed) - ups2,
            1,
            "adding BLAS C must publish one updated TableRing slot"
        );
        // SAFETY: `host.execute` waited for completion; `rb_ptr` is persistently mapped.
        let words = unsafe {
            let s = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
            [s[0], s[1], s[2], s[3]]
        };
        assert_eq!(words[0], 1, "expected COMMITTED_TRIANGLE_HIT");
        assert!(
            (f32::from_bits(words[1]) - 1.5).abs() < 1e-4,
            "expected hit on BLAS C at t=1.5, got t={}",
            f32::from_bits(words[1])
        );
        assert_eq!(words[2], 0xCCC, "expected InstanceID 0xCCC for BLAS C");
        if crate::switch::on("VICTORY_D3D12_DEBUG") {
            let info_queue = host.device.cast::<ID3D12InfoQueue>().is_ok();
            eprintln!(
                "hwrt D3D12 debug validation: enhanced_barriers={} info_queue={}",
                mgr.enhanced_barriers, info_queue
            );
        }
        if let Some(err) = host.log_messages() {
            panic!("D3D12 debug layer reported an error during HWRT Enhanced Barriers / TableRing test: {err}");
        }

        for va in [va_a, va_b, va_c] {
            mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
            mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
        }
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        mgr.table_delta.lock().unwrap_or_else(|e| e.into_inner()).note_evict();
        mgr.as_map_version.fetch_add(1, Ordering::Release);
        let _ = (&verts_a, &verts_c, &pb_a, &pb_b, &inst_a, &inst_ac);
    }

    #[test]
    fn readable_len_safecopy_probe_stops_at_uncommitted_page() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const PAGE: usize = 4096;
        // Reserve 3 pages, commit only the first 2 so page 2 is guaranteed uncommitted.
        // SAFETY: OS virtual memory reservation/commit, released before returning.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        // SAFETY: first 2 pages lie inside the reservation.
        let committed = unsafe { VirtualAlloc(base, 2 * PAGE, MEM_COMMIT, PAGE_READWRITE) };
        assert_eq!(committed, base);

        let addr = base as u64;
        assert_eq!(readable_len(addr, PAGE as u64), PAGE as u64);
        assert_eq!(readable_len(addr + 123, (2 * PAGE - 123) as u64), (2 * PAGE - 123) as u64);
        assert_eq!(readable_len(addr + 123, (3 * PAGE) as u64), (2 * PAGE - 123) as u64);
        assert_eq!(readable_len(addr + (2 * PAGE) as u64, PAGE as u64), 0);
        assert!(title_readable(addr, (2 * PAGE) as u64));
        assert!(!title_readable(addr, (2 * PAGE + 1) as u64));

        // SAFETY: releases the reservation allocated above.
        unsafe {
            let _ = VirtualFree(base, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn blas_half_step_buckets_are_64k_aligned_and_poolable() {
        let cases = [
            (1, 64 << 10),
            (64 << 10, 64 << 10),
            ((64 << 10) + 1, 128 << 10),
            (128 << 10, 128 << 10),
            ((128 << 10) + 1, 192 << 10),
            (192 << 10, 192 << 10),
            ((192 << 10) + 1, 256 << 10),
            (300 << 10, 384 << 10),
            (400 << 10, 512 << 10),
            (700 << 10, 768 << 10),
            (12 << 20, 12 << 20),
            (16 << 20, 16 << 20),
        ];
        for (need, want) in cases {
            let got = blas_alloc_size(need);
            assert_eq!(got, want, "need={need}");
            assert_eq!(got % (64 << 10), 0);
            assert!(blas_poolable(got), "got={got}");
        }
        assert!(!blas_poolable(96 << 10));
        assert!(!blas_poolable(20 << 20));
    }

    #[test]
    fn blas_compaction_copy_shrinks_and_traces_correctly() {
        let _guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = host() else { return };
        if !supported(&host.device) {
            return;
        }
        if !compact_enabled() {
            return;
        }
        let mgr = manager().expect("HwRtManager init");
        let _ = host.log_messages();

        const HLSL: &str = r#"
RaytracingAccelerationStructure g_tlas : register(t0);
RWByteAddressBuffer g_out : register(u0);

[RootSignature("SRV(t0), UAV(u0)")]
[numthreads(1, 1, 1)]
void main() {
    RayDesc r;
    r.Origin = float3(0.25, 0.25, -2.0);
    r.Direction = float3(0.0, 0.0, 1.0);
    r.TMin = 0.001;
    r.TMax = 100.0;
    RayQuery<RAY_FLAG_FORCE_OPAQUE> q;
    q.TraceRayInline(g_tlas, RAY_FLAG_NONE, 0xFF, r);
    q.Proceed();
    g_out.Store4(0, uint4(
        q.CommittedStatus(),
        asuint(q.CommittedRayT()),
        q.CommittedInstanceID(),
        0
    ));
}
"#;
        let (dxil, _) = dxc_compile_and_disasm(HLSL, "main", "cs_6_6");
        let out_uav = create_default_buffer(
            &host.device,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            || "hwrt compact test uav".into(),
        )
        .expect("out_uav");
        let (readback, rb_ptr) = create_readback(&host.device, 256).expect("readback");
        // SAFETY: valid compiled DXIL compute shader and root signature.
        let (root, pso) = unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &dxil).unwrap();
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: dxil.as_ptr().cast(),
                        BytecodeLength: dxil.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            (root, pso)
        };

        // Build a 1,500-triangle BLAS so uncompressed prebuild size exceeds 128 KiB and
        // GPU hardware compaction demonstrably shrinks the structure.
        const TRIS: usize = 1500;
        let mut verts: Vec<[f32; 3]> = Vec::with_capacity(TRIS * 3);
        // Triangle 0 sits right under the test ray at (0.25, 0.25, 0.0) -> t = 2.0.
        verts.push([0.0, 0.0, 0.0]);
        verts.push([1.0, 0.0, 0.0]);
        verts.push([0.0, 1.0, 0.0]);
        for i in 1..TRIS {
            let x = (i % 50) as f32 * 0.2 + 5.0;
            let y = (i / 50) as f32 * 0.2 + 5.0;
            verts.push([x, y, 0.0]);
            verts.push([x + 0.1, y, 0.0]);
            verts.push([x, y + 0.1, 0.0]);
        }
        let pb_dummy: Box<[u64; 2]> = Box::new([0u64; 2]);
        let (va_src, va_dst, va_tlas) = (0x7C00_0000u64, 0x7D00_0000u64, 0x7E00_0000u64);
        let inst_dst: Box<[D3D12_RAYTRACING_INSTANCE_DESC; 1]> = Box::new([
            D3D12_RAYTRACING_INSTANCE_DESC {
                Transform: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                _bitfield1: 0x555 | (0xFF << 24),
                _bitfield2: 0,
                AccelerationStructure: va_dst,
            },
        ]);

        // Pass 1: Build source BLAS with ALLOW_COMPACTION + COMPACTED_SIZE postbuild.
        {
            let list = host.new_list().expect("new_list 1");
            let flags = (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                | D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0)
                as u32;
            mgr.execute_blas_batch(
                &list,
                &[OwnedBuild {
                    dest_va: va_src,
                    source_va: 0,
                    is_tlas: false,
                    is_rehydrate: false,
                    flags,
                    num_descs: 1,
                    instance_descs_va: 0,
                    geometries: vec![OwnedGeometry::Triangles {
                        flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE.0 as u32,
                        transform3x4: 0,
                        index_format: 0,
                        vertex_format: DXGI_FORMAT_R32G32B32_FLOAT.0 as u32,
                        index_count: 0,
                        vertex_count: verts.len() as u32,
                        index_buffer: 0,
                        vertex_buffer: verts.as_ptr() as u64,
                        vertex_stride: 12,
                    }],
                    postbuild: vec![(pb_dummy.as_ptr() as u64, 0)],
                }],
            );
            // SAFETY: closing newly recorded test list.
            unsafe { list.list.Close().expect("Close 1") };
            host.execute(&[&list]);
        }

        let src_entry = mgr
            .as_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_src)
            .cloned()
            .expect("source BLAS built");
        assert_ne!(src_entry.compact_seq.load(Ordering::Acquire), 0);
        assert_ne!(src_entry.compact_sub.load(Ordering::Acquire), 0);

        // Pass 2: Execute COMPACT copy to `va_dst`, build TLAS referencing `va_dst`, and trace!
        let compact_before = STATS[24].load(Ordering::Relaxed);
        {
            let list = host.new_list().expect("new_list 2");
            let mut draw_state = crate::draw::State::default();
            mgr.execute_copy(
                &list,
                va_dst,
                va_src,
                D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32,
            );
            mgr.execute_build(
                &list,
                &mut draw_state,
                &OwnedBuild {
                    dest_va: va_tlas,
                    source_va: 0,
                    is_tlas: true,
                    is_rehydrate: false,
                    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0
                        as u32,
                    num_descs: 1,
                    instance_descs_va: inst_dst.as_ptr() as u64,
                    geometries: Vec::new(),
                    postbuild: Vec::new(),
                },
            );
            let host_tlas_va = tlas_gpu_va(&list, va_tlas);
            assert_ne!(host_tlas_va, mgr.empty_tlas.gpu_va);
            // SAFETY: open list with live PSO, root signature, TLAS, and UAV/readback buffers.
            unsafe {
                list.keep(&root);
                list.keep(&pso);
                list.keep(&out_uav);
                list.keep(&readback);
                list.list.SetComputeRootSignature(&root);
                list.list.SetPipelineState(&pso);
                list.list.SetComputeRootShaderResourceView(0, host_tlas_va);
                list.list.SetComputeRootUnorderedAccessView(1, out_uav.GetGPUVirtualAddress());
                list.list.Dispatch(1, 1, 1);
                list.list.ResourceBarrier(&[transition(
                    &out_uav,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.list.CopyBufferRegion(&readback, 0, &out_uav, 0, 16);
                list.list.Close().expect("Close 2");
            }
            host.execute(&[&list]);
        }

        let dst_entry = mgr
            .submitted_blas_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&va_dst)
            .cloned()
            .expect("compacted BLAS published");
        assert!(
            STATS[24].load(Ordering::Relaxed) > compact_before,
            "expected hardware compaction count to increment"
        );
        assert_ne!(dst_entry.gpu_va, src_entry.gpu_va, "compacted BLAS must be a distinct buffer");
        assert!(
            dst_entry.size <= src_entry.size,
            "compacted BLAS size {} must not exceed source size {}",
            dst_entry.size,
            src_entry.size
        );
        // SAFETY: `host.execute` waited for completion; `rb_ptr` is persistently mapped.
        let words = unsafe {
            let s = std::slice::from_raw_parts(rb_ptr.cast::<u32>(), 4);
            [s[0], s[1], s[2], s[3]]
        };
        assert_eq!(words[0], 1, "expected COMMITTED_TRIANGLE_HIT on compacted BLAS");
        assert!(
            (f32::from_bits(words[1]) - 2.0).abs() < 1e-4,
            "expected hit at t=2.0, got t={}",
            f32::from_bits(words[1])
        );
        assert_eq!(words[2], 0x555, "expected InstanceID 0x555");
        if let Some(err) = host.log_messages() {
            panic!("D3D12 debug layer reported an error during BLAS compaction test: {err}");
        }

        for va in [va_src, va_dst] {
            mgr.as_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
            mgr.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va);
        }
        mgr.tlas_map.write().unwrap_or_else(|e| e.into_inner()).remove(&va_tlas);
        mgr.table_delta.lock().unwrap_or_else(|e| e.into_inner()).note_evict();
        mgr.as_map_version.fetch_add(1, Ordering::Release);
        let _ = (&verts, &pb_dummy, &inst_dst);
    }
}
