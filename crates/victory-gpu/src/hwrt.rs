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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, s};

use crate::host::{HostList, host, retire, retire_resource};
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
    let _vq_timer = PerfTimer::start(3);
    // Views the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`) are
    // placeholders to Windows until something touches them: make them
    // mappings of the host's before asking about the pages, as every touch
    // the fault handler does not see must (`watch::materialize`). Without
    // this nearly every Rockstar quant24 VB and meshlet IB read as not there
    // and the ray-tracing scene had 7 meshes instead of ~950 (nvrt-1).
    crate::watch::materialize(addr as usize, max_bytes as usize);
    let mut cur = addr;
    let end = addr.saturating_add(max_bytes);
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
        cur = next.min(end);
    }
    cur.saturating_sub(addr)
}

fn title_readable(addr: u64, len: u64) -> bool {
    len > 0 && readable_len(addr, len) >= len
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
    // SAFETY: `title_readable(ib, 12)` verified.
    let (w0, w1) = unsafe {
        let p = ib as *const u32;
        (p.read_unaligned(), p.add(1).read_unaligned())
    };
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
    // A triangle reaches at most `base_vi` (17 bits) + a 7-bit local index:
    // no further than that is asked about (and made a mapping of the host's).
    let max_vi_u16s = readable_len(vi_addr, (0x1_FFFF + 0x7F + 1) * 2) / 2;
    if max_vi_u16s == 0 {
        return None;
    }

    let stage_off = align_stage(stage);
    stage.reserve((tris as usize) * 6);
    let base_ptr = ib as *const u8;
    let packed_ptr = (ib + packed_tris_off) as *const u32;
    let vi_ptr = vi_addr as *const u16;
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
    // SAFETY: `title_readable(vb_va - 0x20, 0x20)` verified.
    let (bias, swizzle, scale) = unsafe {
        let h = (vb_va - 0x20) as *const u32;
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
    stage.reserve((vcount as usize) * 12);
    let mut first_pos = [0.0f32; 3];
    for i in 0..vcount as usize {
        // SAFETY: `title_readable(vb_va, vbytes)` verified.
        let (w0, w1) = unsafe {
            let p = (vb_va + (i as u64) * actual_stride) as *const u32;
            (p.read_unaligned(), p.add(1).read_unaligned())
        };
        let q0 = w0 >> 8;
        let q1 = ((w1 & 0xFFFF) << 8) | (w0 & 0xFF);
        let q2 = w1 >> 16;
        let a = scale[0].mul_add(q0 as f32, bias[0]);
        let b = scale[1].mul_add(q1 as f32, bias[1]);
        let c = scale[2].mul_add(q2 as f32, bias[2]);
        let pos = match swizzle {
            0 => [c, b, a],
            1 => [b, c, a],
            _ => [a, b, c],
        };
        if i == 0 {
            first_pos = pos;
        }
        stage.extend_from_slice(&pos[0].to_le_bytes());
        stage.extend_from_slice(&pos[1].to_le_bytes());
        stage.extend_from_slice(&pos[2].to_le_bytes());
    }
    Some((stage_off, bias, scale, swizzle, first_pos))
}

// ---------------------------------------------------------------------------
// GPU instance-VA remap compute shader (`console_blas_va -> host_blas_va`)
// ---------------------------------------------------------------------------

/// Remaps `D3D12_RAYTRACING_INSTANCE_DESC::AccelerationStructure` (+0x38)
/// from console BLAS GPU VA to host DXR BLAS GPU VA via a power-of-2 linear
/// probing hash table. Missing/zero BLASes get `InstanceMask = 0` and VA = 0
/// so hardware traversal cleanly skips them without page faulting.
const REMAP_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1), UAV(u2)"

cbuffer Params : register(b0) {
    uint num_instances;
    uint table_mask;
    uint src_bias;
    // Non-zero: each instance's console BLAS address and the host BLAS address it
    // became (0: masked off) go to g_seen, 16 bytes an instance (liveness sampling
    // and `VICTORY_HW_RT_CHECK`).
    uint seen_on;
};
ByteAddressBuffer g_src : register(t0);
ByteAddressBuffer g_table : register(t1);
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
    if (gtid == 0) {
        gs_matched = 0;
    }
    GroupMemoryBarrierWithGroupSync();

    uint idx = tid.x;
    if (idx < num_instances) {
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
            // Probe up to 64 slots (table load factor <= 0.5).
            [loop]
            for (uint step = 0; step < 64; ++step) {
                uint4 entry = g_table.Load4(((slot + step) & table_mask) * 16);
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

        if (seen_on != 0) {
            g_seen.Store4(idx * 16, uint4(c_lo, c_hi, h_lo, h_hi));
        }

        if (found) {
            d3.z = h_lo;
            d3.w = h_hi;
            uint dummy;
            InterlockedAdd(gs_matched, 1, dummy);
        } else {
            // Mask off InstanceMask (high 8 bits of dword 12 = d3.x) and clear VA.
            d3.x &= 0x00FFFFFFu;
            d3.z = 0;
            d3.w = 0;
            if ((c_lo | c_hi) != 0) {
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

    GroupMemoryBarrierWithGroupSync();
    if (gtid == 0 && gs_matched != 0) {
        uint dummy;
        g_stats.InterlockedAdd(0, gs_matched, dummy);
    }
}
"#;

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
/// `VICTORY_HW_RT_IDLE_S`, default 30 s, 0: never (and no idle eviction).
fn idle_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_HW_RT_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(30)
            .saturating_mul(1000)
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

impl Drop for HostAs {
    fn drop(&mut self) {
        if self.kind == AsKind::Blas && check_on() && self.submitted.load(Ordering::Acquire) {
            check::buried(self.gpu_va, self.console_va, self.size, self.let_go.load(Ordering::Relaxed));
        }
        // Defer GPU resource release past in-flight submissions.
        retire_resource(self.buffer.clone());
    }
}

struct ScratchPool {
    scratch: Option<(ID3D12Resource, u64)>,
    instances: Option<(ID3D12Resource, u64)>,
    postbuild: ID3D12Resource,
    stats: ID3D12Resource,
    stats_rb: Option<(ID3D12Resource, *const u32)>,
}

// SAFETY: D3D12 resources and persistently mapped readback pointer are
// free-threaded; accessed under `Mutex`.
unsafe impl Send for ScratchPool {}

/// CPU-cached linear-probing BLAS remap hash table (`console_va -> host_va`).
/// Rebuilt in cached RAM only when `as_map_version` changes, then copied
/// sequentially (write-only) into each TLAS upload buffer with zero WC reads.
#[derive(Default)]
struct CachedBlasTable {
    version: u64,
    cap: u32,
    entries: Vec<[u64; 2]>,
}

struct DecodedIb {
    buffer: ID3D12Resource,
    gpu_va: u64,
    icount: u32,
    /// [`now_ms`] of its last use: one unused for [`idle_ms`] is let go (`sweep`).
    used_ms: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for DecodedIb {}
// SAFETY: as above.
unsafe impl Sync for DecodedIb {}

impl Drop for DecodedIb {
    fn drop(&mut self) {
        retire_resource(self.buffer.clone());
    }
}

struct HwRtManager {
    device: ID3D12Device,
    device5: ID3D12Device5,
    remap_root: ID3D12RootSignature,
    remap_pso: ID3D12PipelineState,
    empty_tlas: Arc<HostAs>,
    /// Recording-time BLAS map (keyed by console VA). Used by worker threads to
    /// locate reuse/refit/copy candidates; not read by `fill_blas_table`.
    as_map: RwLock<BTreeMap<u64, Arc<HostAs>>>,
    /// Submission-ordered BLAS map (keyed by console VA). Updated strictly inside
    /// submission `defer_host` steps (and title frees / idle sweeps) so a TLAS
    /// build's remap table never sees an unbuilt BLAS from a later frame.
    submitted_blas_map: RwLock<BTreeMap<u64, Arc<HostAs>>>,
    /// Host TLAS map (keyed by console VA). Kept separate from BLASes so
    /// graveyard maintenance touches only the handful of live TLASes.
    ///
    /// Lock order across HWRT maps: `as_map -> submitted_blas_map -> tlas_map ->
    /// pending_replaced_tlases -> HostAs::hold` (never call `active_tlas_views()`
    /// or drop retiring `HostAs` arcs while holding any of these locks).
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
}

// SAFETY: D3D12 devices, roots, PSOs and synchronized maps are free-threaded.
unsafe impl Send for HwRtManager {}
// SAFETY: as above.
unsafe impl Sync for HwRtManager {}

static STATS: [AtomicU64; 20] = [const { AtomicU64::new(0) }; 20];
// 0: blas_builds, 1: blas_refits, 2: tlas_builds, 3: rehydrates, 4: copies,
// 5: evictions, 6: tlas_hits, 7: tlas_misses, 8: decoded_quant24_vbs,
// 9: decoded_meshlet_ibs, 10: blas_update_fallbacks, 11: blas_waves,
// 12: blas_prep_us, 13: tlas_prep_us, 14: bytes let go with evictions,
// 15: title buffer releases that held something of ours, 16: BLAS let go for
// being idle, 17: built again from a kept build, 18: samples read, 19: sampled
// instances naming a structure we did not have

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

fn create_default_buffer(
    device: &ID3D12Device,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut res: Option<ID3D12Resource> = None;
    let width = bytes.max(256).next_multiple_of(256);
    // SAFETY: plain committed default buffer creation.
    unsafe {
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
        )?;
    }
    res.ok_or_else(windows::core::Error::empty)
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

        // Build one valid 0-instance empty TLAS so unbound/missing TLAS slots
        // cleanly miss every ray without page faulting.
        let empty_tlas = Self::build_empty_tlas(device, &device5)?;
        let postbuild = create_default_buffer(
            device,
            4096,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?;
        let stats = create_default_buffer(
            device,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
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
            empty_tlas = format_args!("{:#x}", empty_tlas.gpu_va),
            "hardware DXR 1.1 RT manager initialized (VICTORY_HW_RT=1)"
        );

        Ok(HwRtManager {
            device: device.clone(),
            device5,
            remap_root,
            remap_pso,
            empty_tlas,
            as_map: RwLock::new(BTreeMap::new()),
            submitted_blas_map: RwLock::new(BTreeMap::new()),
            tlas_map: RwLock::new(BTreeMap::new()),
            pending_replaced_tlases: Mutex::new(Vec::new()),
            as_map_version: AtomicU64::new(1),
            tlas_build_seq: AtomicU64::new(0),
            blas_table: Mutex::new(CachedBlasTable::default()),
            decoded_ibs: RwLock::new(BTreeMap::new()),
            validated_ibs: RwLock::new(BTreeMap::new()),
            pool: Mutex::new(ScratchPool {
                scratch: None,
                instances: None,
                postbuild,
                stats,
                stats_rb,
            }),
            live: Mutex::new(Liveness::default()),
            recipes: Mutex::new(BTreeMap::new()),
        })
    }

    /// Initialises a newly created TLAS buffer with a valid 0-instance DXR TLAS
    /// so any out-of-order trace before its first real build cleanly misses
    /// instead of reading uninitialised VRAM.
    fn init_empty_tlas_buffer(
        device: &ID3D12Device,
        device5: &ID3D12Device5,
        gpu_va: u64,
    ) -> windows::core::Result<()> {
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
        )?;
        // SAFETY: one-shot build of empty TLAS on a temporary direct queue.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?;
            let alloc: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList4 =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
            list.BuildRaytracingAccelerationStructure(
                &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: gpu_va,
                    Inputs: inputs,
                    SourceAccelerationStructureData: 0,
                    ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
                },
                None,
            );
            list.Close()?;
            let cl: ID3D12CommandList = list.cast()?;
            queue.ExecuteCommandLists(&[Some(cl)]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            queue.Signal(&fence, 1)?;
            while fence.GetCompletedValue() < 1 {
                std::thread::yield_now();
            }
        }
        Ok(())
    }

    fn build_empty_tlas(
        device: &ID3D12Device,
        device5: &ID3D12Device5,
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
        )?;
        // SAFETY: live resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        Self::init_empty_tlas_buffer(device, device5, gpu_va)?;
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
        }))
    }

    fn ensure_scratch(&self, list: &HostList, bytes: u64) -> Option<ID3D12Resource> {
        let need = bytes.max(256).next_multiple_of(65536);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref buf, cap)) = pool.scratch
            && cap >= need
        {
            list.keep(buf);
            return Some(buf.clone());
        }
        let alloc = need.next_power_of_two().max(4 << 20);
        let buf = create_default_buffer(
            &self.device,
            alloc,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )
        .ok()?;
        if let Some((old, _)) = pool.scratch.replace((buf.clone(), alloc)) {
            retire_resource(old);
        }
        list.keep(&buf);
        Some(buf)
    }

    fn ensure_instances(&self, list: &HostList, bytes: u64) -> Option<ID3D12Resource> {
        let need = bytes.max(256).next_multiple_of(4096);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref buf, cap)) = pool.instances
            && cap >= need
        {
            list.keep(buf);
            return Some(buf.clone());
        }
        let alloc = need.next_power_of_two().max(256 << 10);
        let buf = create_default_buffer(
            &self.device,
            alloc,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )
        .ok()?;
        if let Some((old, _)) = pool.instances.replace((buf.clone(), alloc)) {
            retire_resource(old);
        }
        list.keep(&buf);
        Some(buf)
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
                existing.stamp();
                return Some(AsLease::acquire(existing.clone()));
            }
        }
        let buffer = create_default_buffer(
            &self.device,
            need,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        )
        .ok()?;
        // SAFETY: live resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        let entry = Arc::new(HostAs {
            kind: AsKind::Blas,
            buffer,
            gpu_va,
            size: need,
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
    /// pre-initialised as a valid 0-instance TLAS and sized to at least
    /// [`MIN_TLAS_BYTES`] (1 MiB) so runtime reallocations are rare and safe.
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
                && existing.can_reuse_in_place()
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
        )
        .ok()?;
        // SAFETY: live resource.
        let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
        // Pre-initialise with a valid 0-instance TLAS so any out-of-order trace
        // before this list runs cleanly misses instead of traversing garbage.
        if let Err(e) = Self::init_empty_tlas_buffer(&self.device, &self.device5, gpu_va) {
            tracing::warn!(error = %e, va = format_args!("{console_va:#x}"), "hwrt: empty TLAS pre-init failed");
        }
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

    /// Publishes a wave of BLAS builds into `submitted_blas_map` at submission
    /// time (strict host queue order). Displaced BLASes are handed to live and
    /// still-retiring TLAS graveyards while `submitted_blas_map` stays write-locked
    /// so no TLAS build/resolve can race across the replacement boundary.
    fn publish_blas_batch(&self, entries: Vec<(u64, Arc<HostAs>)>) {
        if entries.is_empty() {
            return;
        }
        let mut displaced: Vec<Arc<HostAs>> = Vec::new();
        let mut held_tlases: Vec<Arc<HostAs>> = Vec::new();
        let mut changed = false;
        {
            let mut map = self.submitted_blas_map.write().unwrap_or_else(|e| e.into_inner());
            for (console_va, entry) in entries {
                entry.submitted.store(true, Ordering::Release);
                entry.stamp();
                if map.get(&console_va).is_some_and(|cur| Arc::ptr_eq(cur, &entry)) {
                    continue;
                }
                changed = true;
                if let Some(old) = map.insert(console_va, entry) {
                    old.let_go.store(check::REPLACED, Ordering::Relaxed);
                    displaced.push(old);
                }
            }
            if !displaced.is_empty() {
                held_tlases = self.hold_for_live_tlases_locked(&displaced);
            }
        }
        if changed {
            self.as_map_version.fetch_add(1, Ordering::Release);
        }
        // Drop upgraded TLASes and unreferenced BLASes only after releasing all HWRT locks.
        drop(held_tlases);
        drop(displaced);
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

    /// Populates `dst_ptr` (write-combined `UPLOAD` buffer of `cap` `[u64; 2]`
    /// slots) from an already-locked `submitted_blas_map` with a linear-probing
    /// `console_blas_va -> host_blas_va` hash table. Rebuilds in cached CPU RAM
    /// only when `as_map_version` changes, then issues one sequential write-only
    /// `memcpy` into WC memory.
    fn fill_blas_table_locked(
        &self,
        map: &BTreeMap<u64, Arc<HostAs>>,
        cap: u32,
        dst_ptr: *mut [u64; 2],
    ) {
        let _table_timer = PerfTimer::start(4);
        let ver = self.as_map_version.load(Ordering::Acquire);
        let mut cached = self.blas_table.lock().unwrap_or_else(|e| e.into_inner());
        if cached.version != ver || cached.cap != cap || cached.entries.len() != cap as usize {
            cached.entries.resize(cap as usize, [0, 0]);
            cached.entries.fill([0, 0]);
            let mask = (cap - 1) as usize;
            let limit = (cap as usize * 3) / 4;
            let mut inserted = 0usize;
            for (&c_va, entry) in map.iter() {
                if c_va == 0 {
                    continue;
                }
                if inserted >= limit {
                    break;
                }
                let mut slot = (hash_u64(c_va) as usize) & mask;
                for _ in 0..64 {
                    if cached.entries[slot][0] == 0 {
                        cached.entries[slot] = [c_va, entry.gpu_va];
                        inserted += 1;
                        break;
                    }
                    slot = (slot + 1) & mask;
                }
            }
            cached.version = ver;
            cached.cap = cap;
        }
        // SAFETY: `dst_ptr` points to `cap` writable `[u64; 2]` slots from `plane_upload`.
        unsafe {
            std::ptr::copy_nonoverlapping(cached.entries.as_ptr(), dst_ptr, cap as usize);
        }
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
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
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
            if let (Some(rec), Some(sub)) = (rec.as_mut(), sub.as_mut()) {
                let keys: Vec<u64> = sub
                    .iter()
                    .filter(|(_, e)| e.seen_ms.load(Ordering::Relaxed) < cutoff)
                    .map(|(&va, _)| va)
                    .collect();
                for va in keys {
                    if let Some(entry) = sub.remove(&va) {
                        if rec.get(&va).is_some_and(|r| Arc::ptr_eq(r, &entry)) {
                            rec.remove(&va);
                        }
                        entry.let_go.store(check::IDLE, Ordering::Relaxed);
                        gone.push(entry);
                    }
                }
                if !gone.is_empty() {
                    self.as_map_version.fetch_add(1, Ordering::Release);
                }
            }
            let mut map = self.tlas_map.write().unwrap_or_else(|e| e.into_inner());
            let mut evict_tlases: Vec<u64> = Vec::new();
            for (&va, t) in map.iter() {
                if check_on() {
                    traced.push((t.console_va, t.traced_us.load(Ordering::Relaxed)));
                }
                if !tlas_in_use(t, now, &heap_tlases) {
                    evict_tlases.push(va);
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
            if !gone.is_empty() {
                held_tlases = self.hold_for_tlas_set_locked(map.values(), &gone);
            }
        }
        drop(held_tlases);
        // Decoded index buffers (system memory) no build used for as long go too:
        // each list that used one holds it until it ran.
        let ibs_gone: Vec<Arc<DecodedIb>> = if may_evict {
            let mut ibs = self.decoded_ibs.write().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<_> = ibs
                .iter()
                .filter(|(_, ib)| ib.used_ms.load(Ordering::Relaxed) < cutoff)
                .map(|(&k, _)| k)
                .collect();
            keys.iter().filter_map(|k| ibs.remove(k)).collect()
        } else {
            Vec::new()
        };
        drop(ibs_gone);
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
            graveyard_as,
            graveyard_mb,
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
            let mut ptr = std::ptr::null_mut();
            buffer.Map(0, None, Some(&mut ptr)).ok()?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            buffer.Unmap(0, None);
            let gpu_va = buffer.GetGPUVirtualAddress();
            Arc::new(DecodedIb {
                buffer,
                gpu_va,
                icount: decoded_icount,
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
        }
        // One UAV barrier completes all concurrent BLAS builds/refits in this wave.
        // SAFETY: open list.
        unsafe { list4.ResourceBarrier(&[uav_barrier]) };
        STATS[11].fetch_add(1, Ordering::Relaxed);

        let mut builds = 0u64;
        let mut refits = 0u64;
        let mut fallbacks = 0u64;
        let mut published: Vec<(u64, Arc<HostAs>)> = Vec::with_capacity(wave.len());
        for r in wave.drain(..) {
            if !r.postbuild.is_empty() {
                self.emit_postbuild(list, list4, r.dest_as.gpu_va, r.postbuild);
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
            let len = bytes.len() as u64;
            let Some(buf) = list.plane_upload(len, (0, 0), move |dst| {
                // SAFETY: `plane_upload` allocated `len` writable bytes.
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
        // Ensure prior skinning/compute writes to VBs/IBs and prior BLAS builds
        // are visible to this batch.
        // SAFETY: open list.
        unsafe { list4.ResourceBarrier(&[uav_barrier]) };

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
            let geom_keys = geom_keys_from_descs(&host_geoms);
            // If the title requested PERFORM_UPDATE, ensure ALLOW_UPDATE is set
            // so even a first-time fallback rebuild is refittable on subsequent frames.
            let mut cur_base_flags = pb.flags.0 & !PERFORM_UPDATE;
            if pb.was_update_req {
                cur_base_flags |= ALLOW_UPDATE;
            }

            // Attempt a spec-compliant DXR 1.1 BLAS PERFORM_UPDATE refit when
            // source exists (and is already submitted or built earlier in this
            // batch), has ALLOW_UPDATE, identical base flags, and exact geometry
            // topology parity. Exclusive write lock prevents TOCTOU in-place reuse.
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
                        && src_entry.geom_keys == geom_keys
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
                    let Some(dest_as) = self.alloc_or_reuse_blas(
                        pb.dest_va,
                        info.ResultDataMaxSizeInBytes,
                        allow_update,
                        cur_base_flags,
                        update_scratch,
                        geom_keys,
                        host_geoms.len() as u32,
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

    fn execute_blas_batch(&self, list: &HostList, builds: &[OwnedBuild]) {
        let Ok(list4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
            return;
        };
        let started = std::time::Instant::now();
        let mut stage: Vec<u8> = Vec::new();
        let mut prepared: Vec<PreparedBlas<'_>> = Vec::with_capacity(builds.len().min(64));

        for b in builds {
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

            for g in &b.geometries {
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
                            continue;
                        }
                        // Bit 15 of StrideInBytes is Rockstar's winding-flip flag
                        // for meshlet index buffers (`LoadTriangles`: `s14 >> 15`).
                        let flip_winding = (vertex_stride & 0x8000) != 0;
                        let actual_stride = vertex_stride & 0x7FFF;

                        let (vfmt, host_vb, vstride, vb_staged) =
                            if vertex_format == ROCKSTAR_QUANT24_VFMT {
                                let Some((vb_off, bias, scale, swizzle, first_pos)) =
                                    decode_rockstar_quant24_vb(
                                        vertex_buffer,
                                        vertex_count,
                                        actual_stride,
                                        &mut stage,
                                    )
                                else {
                                    static BAD_Q24: AtomicU64 = AtomicU64::new(0);
                                    if BAD_Q24.fetch_add(1, Ordering::Relaxed) < 16 {
                                        tracing::warn!(
                                            rehydrate = b.is_rehydrate,
                                            dest = format_args!("{:#x}", b.dest_va),
                                            vb = format_args!("{vertex_buffer:#x}"),
                                            vertex_count,
                                            actual_stride,
                                            "hwrt: failed to decode Rockstar quant24 VB; skipping geometry"
                                        );
                                    }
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
                                            "hwrt: unsupported BLAS vertex format; skipping geometry"
                                        );
                                    }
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
                                    continue;
                                };
                                sh.refresh(list, vertex_buffer, vbytes);
                                list.keep(&sh.buffer);
                                let host_vb = sh.gpu(vertex_buffer);
                                if host_vb == 0
                                    || !host_vb.is_multiple_of(valign)
                                    || !vstride.is_multiple_of(valign)
                                {
                                    continue;
                                }
                                (vfmt, host_vb, vstride, false)
                            };

                        let (host_ib, icount, ifmt_eff, vcount_eff, ib_staged) =
                            if index_format == ROCKSTAR_MESHLET_IFMT {
                                if index_buffer == 0 || index_count < 3 {
                                    continue;
                                }
                                if !b.is_rehydrate {
                                    // Dynamic/skinned BLASes rebuild every frame with the same
                                    // immutable meshlet IB: cache the decoded buffer once.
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
                                                "hwrt: failed to decode Rockstar meshlet IB; skipping geometry"
                                            );
                                        }
                                        continue;
                                    };
                                    (ib_gpu, decoded_icount, DXGI_FORMAT_R16_UINT, vertex_count, false)
                                } else {
                                    // Static rehydrated BLASes are built once: pack into the
                                    // shared batch upload chunk without allocating per-mesh buffers,
                                    // and never risk reusing recycled streaming-arena VAs.
                                    let Some((ib_off, decoded_icount)) = decode_rockstar_meshlet_ib(
                                        index_buffer,
                                        index_count,
                                        vertex_count,
                                        flip_winding,
                                        &mut stage,
                                    ) else {
                                        static BAD_MIB: AtomicU64 = AtomicU64::new(0);
                                        if BAD_MIB.fetch_add(1, Ordering::Relaxed) < 16 {
                                            tracing::warn!(
                                                rehydrate = b.is_rehydrate,
                                                dest = format_args!("{:#x}", b.dest_va),
                                                ib = format_args!("{index_buffer:#x}"),
                                                index_count,
                                                vertex_count,
                                                "hwrt: failed to decode Rockstar meshlet IB; skipping geometry"
                                            );
                                        }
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
                                        continue;
                                    }
                                    let icount = (index_count / 3) * 3;
                                    let isize = if ifmt == DXGI_FORMAT_R16_UINT { 2u64 } else { 4u64 };
                                    let ibytes = u64::from(icount).saturating_mul(isize).max(4);
                                    let Some(sh) = crate::shadow::find(index_buffer, ibytes) else {
                                        continue;
                                    };
                                    sh.refresh(list, index_buffer, ibytes);
                                    list.keep(&sh.buffer);
                                    let host_ib = sh.gpu(index_buffer);
                                    if host_ib == 0 || !host_ib.is_multiple_of(isize) {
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
                                    } else if title_readable(index_buffer, ibytes) {
                                        let m: u32 = if ifmt == DXGI_FORMAT_R16_UINT {
                                            // SAFETY: `title_readable` verified `ibytes`.
                                            unsafe {
                                                std::slice::from_raw_parts(
                                                    index_buffer as *const u16,
                                                    icount as usize,
                                                )
                                            }
                                            .iter()
                                            .copied()
                                            .max()
                                            .map_or(0, u32::from)
                                        } else {
                                            // SAFETY: `title_readable` verified `ibytes`.
                                            unsafe {
                                                std::slice::from_raw_parts(
                                                    index_buffer as *const u32,
                                                    icount as usize,
                                                )
                                            }
                                            .iter()
                                            .copied()
                                            .max()
                                            .unwrap_or(0)
                                        };
                                        if !b.is_rehydrate {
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
                                                    "hwrt: BLAS standard IB has OOB index; skipping geometry"
                                                );
                                            }
                                            continue;
                                        }
                                    }
                                    (host_ib, icount, ifmt, eff_vc, false)
                                } else {
                                    let vc = (vertex_count / 3) * 3;
                                    if vc < 3 {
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
                                    let tx_off = align_stage(&mut stage);
                                    // SAFETY: `title_readable(transform3x4, 48)` verified.
                                    let slice = unsafe {
                                        std::slice::from_raw_parts(transform3x4 as *const u8, 48)
                                    };
                                    stage.extend_from_slice(slice);
                                    (tx_off, true)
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
                            continue;
                        }
                        let bytes = count.saturating_mul(stride);
                        let Some(sh) = crate::shadow::find(start_address, bytes) else {
                            continue;
                        };
                        sh.refresh(list, start_address, bytes);
                        list.keep(&sh.buffer);
                        let host_aabb = sh.gpu(start_address);
                        if host_aabb == 0 || !host_aabb.is_multiple_of(8) {
                            continue;
                        }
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

            if !host_geoms.is_empty() {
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

            let prebuild_inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                Flags: flags,
                NumDescs: eff_n,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    InstanceDescs: 0,
                },
            };
            let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            // SAFETY: valid inputs and out pointer.
            unsafe {
                self.device5
                    .GetRaytracingAccelerationStructurePrebuildInfo(&prebuild_inputs, &mut info)
            };
            let Some(scratch) = self.ensure_scratch(list, info.ScratchDataSizeInBytes) else {
                return;
            };
            let Some((dest_as, is_new_tlas, replaced_tlas)) = self.alloc_or_reuse_tlas(
                b.dest_va,
                info.ResultDataMaxSizeInBytes,
                allow_update,
                flags.0,
                eff_n,
            ) else {
                return;
            };

            let dest_arc = dest_as.0.clone();
            let dest_va = b.dest_va;
            let replaced_cell = Arc::new(Mutex::new(replaced_tlas));
            let mut host_inst_va = 0u64;
            let mut dst_inst_used: Option<ID3D12Resource> = None;

            if let Some((ibytes, src_shadow, dst_inst_buf)) = inst_prep {
                // Allocate readback slot for fence-driven graveyard pruning & liveness.
                let target = self.sample_target(list, &dest_arc, dest_va, n, now);
                let sample_rb = target.as_ref().and_then(|(_, pair)| pair.as_ref().map(|(rb, _)| rb.clone()));
                let slot_commit = target
                    .as_ref()
                    .and_then(|(_, pair)| pair.as_ref().map(|(_, tok)| SlotCommit::new(tok.clone())));

                // Snapshot-at-submit hash table of all currently submitted BLAS mappings!
                // Updating `dest_as.hold` and filling the table under the same
                // `submitted_blas_map.read()` guard closes any race between
                // concurrent evictions and this build's graveyard boundary.
                let approx_blas = self
                    .as_map
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .len()
                    .max(self.submitted_blas_map.read().unwrap_or_else(|e| e.into_inner()).len());
                let cap = ((approx_blas + 2048) * 2).next_power_of_two().max(4096) as u32;
                let table_bytes = u64::from(cap) * 16;
                let dest_for_submit = dest_arc.clone();
                let replaced_for_submit = replaced_cell.clone();
                let Some(table_buf) = list.plane_upload(table_bytes, (0, 0), move |dst_ptr| {
                    let Some(mgr) = manager() else { return };
                    let t0 = std::time::Instant::now();
                    let this_sub = crate::host::submissions().0;
                    let seq = mgr.tlas_build_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let build_us = crate::host::now_us();
                    let old_graveyard = {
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
                        mgr.fill_blas_table_locked(&sub_map, cap, dst_ptr as *mut [u64; 2]);
                        old
                    };
                    dest_for_submit.stamp();
                    if !old_graveyard.is_empty() {
                        for x in old_graveyard.values() {
                            x.let_go.store(check::NEXT_BUILD, Ordering::Relaxed);
                        }
                        retire(old_graveyard);
                    }
                    if let Some(old_tlas) = replaced_for_submit.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        retire(old_tlas);
                    }
                    if is_new_tlas {
                        crate::descriptor::refresh_tlas_views(
                            dest_va,
                            dest_for_submit.gpu_va,
                            &dest_for_submit.buffer,
                        );
                    }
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
                }) else {
                    if let Some(old_tlas) = replaced_cell.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        retire(old_tlas);
                    }
                    return;
                };
                list.keep(&table_buf);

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
                // Every instance's console & host BLAS address goes to `seen`; a sampled
                // build copies them back for fence-driven graveyard pruning & liveness.
                let params: [u32; 4] = [n, cap - 1, src_bias, u32::from(sample_rb.is_some())];
                // SAFETY: live buffers.
                let seen_va = unsafe {
                    match &target {
                        Some((seen, _)) => seen.GetGPUVirtualAddress(),
                        None => stats_buf.GetGPUVirtualAddress(),
                    }
                };
                let inst_to_read = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: unsafe { std::mem::transmute_copy(&dst_inst_buf) },
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                        }),
                    },
                };
                #[cfg(feature = "diagnostics")]
                list.gpu_breadcrumb("hwrt_remap", "remap", [n, cap, src_bias]);
                // SAFETY: open list, live buffers kept on list, state clobber flagged below.
                unsafe {
                    list4.ResourceBarrier(std::slice::from_ref(&uav_barrier));
                    list4.SetComputeRootSignature(&self.remap_root);
                    list4.SetPipelineState(&self.remap_pso);
                    list4.SetComputeRoot32BitConstants(0, 4, params.as_ptr().cast(), 0);
                    list4.SetComputeRootShaderResourceView(1, src_aligned);
                    list4.SetComputeRootShaderResourceView(2, table_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(3, dst_inst_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(4, stats_buf.GetGPUVirtualAddress());
                    list4.SetComputeRootUnorderedAccessView(5, seen_va);
                    list4.Dispatch(n.div_ceil(64), 1, 1);
                    list4.ResourceBarrier(&[inst_to_read]);
                    host_inst_va = dst_inst_buf.GetGPUVirtualAddress();
                }
                state.clobber_compute();
                if let (Some((seen, _)), Some(rb)) = (&target, &sample_rb) {
                    // SAFETY: open list; both buffers kept on it (`sample_target`).
                    unsafe {
                        list4.ResourceBarrier(&[transition(
                            seen,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        list4.CopyBufferRegion(rb, 0, seen, 0, u64::from(n) * 16);
                        list4.ResourceBarrier(&[transition(
                            seen,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        )]);
                    }
                }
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
                    if let Some(old_tlas) = replaced_cell.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        retire(old_tlas);
                    }
                    if is_new_tlas {
                        crate::descriptor::refresh_tlas_views(
                            dest_va,
                            dest_for_submit.gpu_va,
                            &dest_for_submit.buffer,
                        );
                    }
                    if check_on() {
                        check::built(
                            dest_va,
                            build_us,
                            dest_for_submit.traced_us.load(Ordering::Relaxed),
                        );
                    }
                });
                // SAFETY: open list; synchronize prior traces before in-place TLAS rebuild.
                unsafe { list4.ResourceBarrier(std::slice::from_ref(&uav_barrier)) };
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
                if let Some(ref dst_inst_buf) = dst_inst_used {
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
            self.emit_postbuild(list, &list4, dest_as.gpu_va, &b.postbuild);
            let us = started.elapsed().as_micros() as u64;
            STATS[13].fetch_add(us, Ordering::Relaxed);
            PERF_US[5].fetch_add(us, Ordering::Relaxed);
            let tlas_n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            if tlas_n <= 5 || tlas_n.is_multiple_of(600) {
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
                    let ibs = self.decoded_ibs.read().unwrap_or_else(|e| e.into_inner());
                    let ib_bytes: u64 = ibs.values().map(|ib| u64::from(ib.icount) * 2).sum();
                    (
                        blas_map.len() + tlas_map.len(),
                        bytes >> 20,
                        update_bytes >> 20,
                        gy_seen.len(),
                        gy_bytes >> 20,
                        ib_bytes >> 20,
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
                    rehydrates = STATS[3].load(Ordering::Relaxed),
                    copies = STATS[4].load(Ordering::Relaxed),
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

    fn emit_postbuild(
        &self,
        list: &HostList,
        list4: &ID3D12GraphicsCommandList4,
        as_gpu_va: u64,
        descs: &[(u64, u32)],
    ) {
        if descs.is_empty() {
            return;
        }
        let pb_buf = {
            let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            list.keep(&pool.postbuild);
            pool.postbuild.clone()
        };
        for &(dest_va, info_type) in descs {
            if dest_va == 0 || info_type == 0x10 {
                continue;
            }
            let (pc_type, bytes) = match info_type {
                0 => (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE, 8u64),
                2 => (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_SERIALIZATION, 16u64),
                3 => (D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_CURRENT_SIZE, 8u64),
                _ => continue,
            };
            let Some(sh) = crate::shadow::find(dest_va, bytes) else {
                continue;
            };
            sh.refresh(list, dest_va, bytes);
            sh.gpu_writes(list, dest_va, bytes);
            list.keep(&sh.buffer);
            let pb_desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                // SAFETY: live resource.
                DestBuffer: unsafe { pb_buf.GetGPUVirtualAddress() },
                InfoType: pc_type,
            };
            let to_src = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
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
                        pResource: unsafe { std::mem::transmute_copy(&pb_buf) },
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_COPY_SOURCE,
                        StateAfter: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    }),
                },
            };
            #[cfg(feature = "diagnostics")]
            list.gpu_breadcrumb("hwrt_postbuild", "pb", [info_type, bytes as u32, dest_va as u32]);
            // SAFETY: open list, live buffers kept on list.
            unsafe {
                list4.EmitRaytracingAccelerationStructurePostbuildInfo(&pb_desc, &[as_gpu_va]);
                list4.ResourceBarrier(&[to_src]);
                list4.CopyBufferRegion(&sh.buffer, sh.offset(dest_va), &pb_buf, 0, bytes);
                list4.ResourceBarrier(&[to_uav]);
            }
        }
    }

    fn execute_copy(&self, list: &HostList, dest: u64, src: u64, _mode: u32) {
        if dest == 0 || src == 0 || dest == src {
            return;
        }
        // Recording-time BLAS copy: mark `shared_copy` so neither `src` nor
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
                        let prev = map.insert(dest, chosen.clone());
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
    if blas_gone {
        mgr.as_map_version.fetch_add(1, Ordering::Release);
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

        // 2. A later frame allocates a replacement A2 at recording time:
        //    `submitted_blas_map` must still serve the already-built A1 until A2 submits!
        let lease_a2 = mgr
            .alloc_or_reuse_blas(va_a, 8192, true, 0, 256, Vec::new(), 1, false)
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
}
