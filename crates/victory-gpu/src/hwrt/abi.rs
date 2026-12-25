//! Xbox GDK / D3D12 DXR ABI layouts, format conversions, readable-memory cache,
//! and compressed vertex-buffer decoders extracted from `hwrt.rs`.

use super::*;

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
pub(super) unsafe fn read_geometries(inputs: &XboxBuildInputs) -> Vec<OwnedGeometry> {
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
pub(super) fn tune_flags_enabled() -> bool {
    crate::prod_default!("VICTORY_HW_RT_TUNE_FLAGS")
}

/// Whether dynamic (`ALLOW_UPDATE` / `PERFORM_UPDATE`) BLASes opt into
/// `PREFER_FAST_TRACE | ALLOW_UPDATE` (never combined with `PREFER_FAST_BUILD`)
/// across initial build, `PERFORM_UPDATE` refit, fallback rebuild, cache
/// matching, and title prebuild queries.
/// Off by default; `VICTORY_HW_RT_DYNAMIC_FAST_TRACE=1` opts in for A/B testing.
pub(super) fn dynamic_fast_trace_enabled() -> bool {
    crate::asked_for!("VICTORY_HW_RT_DYNAMIC_FAST_TRACE")
}

/// Pure helper for [`pc_build_flags`] with explicit `tune` and
/// `dynamic_fast_trace` controls so every flag-consistency invariant can be
/// unit tested without environment mutation.
pub(super) fn pc_build_flags_with_opts(
    flags: u32,
    want_compaction: bool,
    is_tlas: bool,
    tune: bool,
    dynamic_fast_trace: bool,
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
    let is_dynamic_blas = !is_tlas && (f & (ALLOW_UPDATE | PERFORM_UPDATE)) != 0;
    if is_dynamic_blas && dynamic_fast_trace {
        // Opt-in dynamic fast-trace: keep `ALLOW_UPDATE` consistent with
        // `flush_blas_batch` (`cur_base_flags |= ALLOW_UPDATE`) and clear
        // `PREFER_FAST_BUILD` so D3D12 never sees both preference bits set.
        f = (f & !PREFER_FAST_BUILD) | PREFER_FAST_TRACE | ALLOW_UPDATE;
    } else if tune {
        if is_tlas {
            // TLAS is small (~1,200 instances) and traversed by millions of rays/frame.
            f = (f & !PREFER_FAST_BUILD) | PREFER_FAST_TRACE;
        } else if is_dynamic_blas {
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

/// Pure helper for [`pc_build_flags`] so flag-tuning parity can be unit tested.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn pc_build_flags_with(
    flags: u32,
    want_compaction: bool,
    is_tlas: bool,
    tune: bool,
) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS {
    pc_build_flags_with_opts(flags, want_compaction, is_tlas, tune, false)
}

/// Masks console build flags to PC-valid `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS`.
pub(super) fn pc_build_flags(
    flags: u32,
    want_compaction: bool,
    is_tlas: bool,
) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS {
    pc_build_flags_with_opts(
        flags,
        want_compaction,
        is_tlas,
        tune_flags_enabled(),
        dynamic_fast_trace_enabled(),
    )
}

/// Computes canonical non-`PERFORM_UPDATE` BLAS `base_flags` shared by initial
/// build, `PERFORM_UPDATE` refit matching, fallback rebuild, and cache matching.
pub(super) fn blas_base_flags(
    flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    was_update_req: bool,
) -> i32 {
    const ALLOW_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0;
    const PERFORM_UPDATE: i32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0;
    let mut base = flags.0 & !PERFORM_UPDATE;
    if was_update_req {
        base |= ALLOW_UPDATE;
    }
    base
}

/// Whether an existing BLAS's `src_base_flags` is flag-compatible for a DXR 1.1
/// `PERFORM_UPDATE` refit against `cur_base_flags`, ignoring `ALLOW_COMPACTION`
/// (which may differ independently of refit compatibility). Returning `false`
/// triggers a full fallback rebuild with `cur_base_flags`.
pub(super) fn blas_refit_flags_match(cur_base_flags: i32, src_base_flags: i32) -> bool {
    const ALLOW_COMPACT: i32 =
        D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0;
    (cur_base_flags & !ALLOW_COMPACT) == (src_base_flags & !ALLOW_COMPACT)
}

/// The title's own XboxBvhBuilder input formats (as its builder's
/// `LoadTriangles` reads them):
/// - `IndexFormat == 53` (`DXGI_FORMAT_R16_TYPELESS`): meshlet-compressed index buffer.
/// - `VertexFormat == 16` (`DXGI_FORMAT_R32G32_FLOAT`): 24-24-16 quantized 3D
///   positions (8 bytes/vertex) with a 32-byte `(bias.xyz, swizzle, scale.xyz)`
///   header at `VertexBuffer.StartAddress - 0x20`.
pub(super) const ROCKSTAR_MESHLET_IFMT: u32 = 53;
pub(super) const ROCKSTAR_QUANT24_VFMT: u32 = 16;

pub(super) fn pc_vertex_format(console_fmt: u32) -> DXGI_FORMAT {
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
pub(super) fn dxr_vertex_align(fmt: DXGI_FORMAT) -> Option<u64> {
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

pub(super) fn pc_index_format(console_fmt: u32) -> DXGI_FORMAT {
    match crate::resource::pc_format(console_fmt) {
        0 => DXGI_FORMAT_UNKNOWN,
        39 | 42 => DXGI_FORMAT_R32_UINT,
        ROCKSTAR_MESHLET_IFMT | 57 => DXGI_FORMAT_R16_UINT,
        other => DXGI_FORMAT(other as i32),
    }
}

pub(super) fn format_bytes(fmt: DXGI_FORMAT) -> u64 {
    crate::resource::element(fmt.0 as u32).map_or(12, |(b, _)| b)
}

/// Monotonic epoch bumped whenever title virtual memory is unmapped, remapped,
/// or freed, invalidating per-thread [`readable_len`] committed-region caches.
pub(super) static READABLE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Invalidates cached [`readable_len`] VirtualQuery extents across all threads.
#[inline]
pub(crate) fn invalidate_readable_cache() {
    READABLE_EPOCH.fetch_add(1, Ordering::Release);
}

#[cfg(not(test))]
pub(super) const READABLE_CACHE_SLOTS: usize = 16;

#[cfg(not(test))]
pub(super) struct ReadableCache {
    pub(super) epoch: u64,
    pub(super) next: usize,
    /// Verified committed, CPU-readable `[base, end)` extents.
    pub(super) spans: [(u64, u64); READABLE_CACHE_SLOTS],
}

#[cfg(not(test))]
impl ReadableCache {
    pub(super) const fn new() -> Self {
        Self {
            epoch: 0,
            next: 0,
            spans: [(0, 0); READABLE_CACHE_SLOTS],
        }
    }

    #[inline]
    pub(super) fn sync(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.next = 0;
            self.spans = [(0, 0); READABLE_CACHE_SLOTS];
        }
    }

    #[inline]
    pub(super) fn span_end(&self, addr: u64) -> Option<u64> {
        for &(base, end) in &self.spans {
            if addr >= base && addr < end {
                return Some(end);
            }
        }
        None
    }

    #[inline]
    pub(super) fn insert(&mut self, base: u64, end: u64) {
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
pub(super) fn readable_len(addr: u64, max_bytes: u64) -> u64 {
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
                const BLOCK: u64 = 64 << 10;
                let mut ok_gap = true;
                while cur < gap_end {
                    if crate::watch::is_gpu_resident(cur as usize) {
                        // Every `GPU_RESIDENT` 64 KiB block is already a verified
                        // committed `BESIDE` section view; advance across it
                        // without probing so speculative `+0x7F` meshlet IB
                        // probes never trigger synchronous `LAZY_FETCH` stalls.
                        let next = (cur & !(BLOCK - 1)).saturating_add(BLOCK);
                        if next <= cur {
                            cur = gap_end;
                            break;
                        }
                        cur = next.min(gap_end);
                        continue;
                    }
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
        const BLOCK: u64 = 64 << 10;
        #[cfg(not(test))]
        let probe_start = cur;
        while cur < end {
            if crate::watch::is_gpu_resident(cur as usize) {
                // Every `GPU_RESIDENT` 64 KiB block is already a verified
                // committed `BESIDE` section view; advance across it without
                // probing so speculative `+0x7F` meshlet IB probes never
                // trigger synchronous `LAZY_FETCH` stalls inside `readable_len`.
                let next = (cur & !(BLOCK - 1)).saturating_add(BLOCK);
                if next <= cur {
                    cur = end;
                    break;
                }
                cur = next.min(end);
                continue;
            }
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
        if crate::watch::is_gpu_resident(cur as usize) {
            const BLOCK: u64 = 64 << 10;
            let next = (cur & !(BLOCK - 1)).saturating_add(BLOCK);
            if next <= cur {
                cur = end;
                break;
            }
            cur = next.min(end);
            continue;
        }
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

/// Marks `[addr, addr + len)` as a CPU-read HWRT geometry source range so
/// `host::try_park_lazy_piece` never stamps `PAGE_NOACCESS` on these 64 KiB
/// blocks (and materializes any already-parked block once before CPU decode).
#[inline]
pub(super) fn mark_hwrt_read(addr: u64, len: u64) {
    if let (Ok(lo), Ok(n)) = (usize::try_from(addr), usize::try_from(len))
        && n > 0
        && let Some(hi) = lo.checked_add(n)
    {
        crate::host::mark_hwrt_source_range(lo, hi);
    }
}

pub(super) fn title_readable(addr: u64, len: u64) -> bool {
    len > 0 && readable_len(addr, len) >= len
}

/// Whether `[addr, addr + len)` overlaps a `VICTORY_SOFT_VIEWS` range that
/// must be read through `host::read` (`soft_read`) instead of raw pointer deref.
#[inline]
pub(super) fn title_has_soft(addr: u64, len: u64) -> bool {
    crate::watch::soft().is_some()
        && usize::try_from(addr).ok().zip(usize::try_from(len).ok()).is_some_and(|(at, n)| {
            n > 0 && at.checked_add(n).is_some() && !crate::watch::soft_runs(at, n).is_empty()
        })
}

/// Copies `[addr, addr + len)` from title memory (including soft views) into
/// `dst`, returning `true` when all `len` bytes were read cleanly.
#[inline]
pub(super) fn read_title_into(addr: u64, len: usize, dst: &mut Vec<u8>) -> bool {
    dst.resize(len, 0);
    if len == 0 {
        return true;
    }
    crate::host::read(addr as *const u8, dst.as_mut_ptr(), len)
}

#[inline]
pub(super) fn align_stage(stage: &mut Vec<u8>) -> u64 {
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
pub(super) fn decode_rockstar_meshlet_ib(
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
        mark_hwrt_read(ib, 12);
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
        mark_hwrt_read(ib, vertex_indices_off);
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
        mark_hwrt_read(vi_addr, vi_bytes);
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
pub(super) fn decode_rockstar_quant24_vb(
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
        mark_hwrt_read(vb_va - 0x20, total_vb);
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
    pub(super) unsafe fn write_pos(dst: *mut u8, p: [f32; 3]) {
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
pub(super) fn scan_std_ib_max(ib_va: u64, icount: u32, is_u16: bool) -> Option<u32> {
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
    mark_hwrt_read(ib_va, ibytes);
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
pub(super) const REMAP_HLSL: &str = r#"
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
pub(super) fn tlas_table_cap_for(approx_blas: usize, cached_cap: u32) -> u32 {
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
pub(super) fn hash_u64(va: u64) -> u32 {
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

