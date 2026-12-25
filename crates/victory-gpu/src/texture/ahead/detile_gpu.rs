//! GPU texture detiling on a dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue
//! (`VICTORY_GPU_DETILE`).
//!
//! Streaming BC1–BC7 2D textures (`>= VICTORY_GPU_DETILE_MIN_BYTES`, default
//! 256 KiB) spend significant CPU time in `victory_formats::texture::Layout::detile`
//! when driving fast across the map. Offloading their non-tail mips onto a
//! dedicated `COMPUTE` queue with a bounded 16 MiB arena pool (`4` arenas in
//! `Green` VRAM, `3` in `Yellow`, `2` in `Red`) moves the bit-scattering math
//! onto the GPU while preserving zero-stall anti-livelock fallback (`#1310`):
//! whenever all arenas are busy or the GPU wave queue is saturated, incoming
//! jobs immediately fall back non-blockingly to `ahead.rs`'s existing CPU +
//! `CopyQueue` workers.
//!
//! Safety & Enhanced Barriers compatibility:
//! - Every `ExecuteCommandLists` submission goes through
//!   [`crate::residency::execute_command_lists`] (`P0-R1-2`).
//! - Destination [`crate::resource::HostTexture`]s claimed by `ahead::claim`
//!   are newly created in `COMMON` (`state == 0`, `LAYOUT_COMMON`), which
//!   D3D12 directly permits as `CopyTextureRegion` (`COPY_DEST`) on `COMPUTE`
//!   queues under both legacy barriers and Enhanced Barriers without any
//!   texture barrier.
//! - Only our private `DEFAULT` UAV scratch buffer (`arena.output`) uses
//!   buffer transitions (`COMMON -> UNORDERED_ACCESS -> COPY_SOURCE -> COMMON`).
//! - `Dispatch` and UAV barriers are NEVER recorded on `D3D12_COMMAND_LIST_TYPE_COPY`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use Ordering::Relaxed;

use victory_formats::texture::{Dimension, Layout, Swizzle};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{CopyOutcome, Job};
use crate::texture::Staging;

/// Size of one arena pair (16 MiB `UPLOAD` raw-tile + 16 MiB `DEFAULT` UAV output).
pub(super) const SCRATCH_BYTES: u64 = 16 << 20;
/// Mips smaller than 64 KiB (including tail-packed mips) are cheaper to detile
/// on CPU directly into `staging.buffer` than to dispatch separately.
const MIN_MIP_BYTES: u64 = 64 << 10;
/// Default minimum total texture read bytes routed to the GPU detile queue.
const DEFAULT_MIN_BYTES: usize = 262_144;
/// Default maximum textures packed into one `COMPUTE` wave.
const DEFAULT_BATCH_COUNT: usize = 16;
/// Raw tiled SRV slice alignment inside `arena.upload` (16 B required by `Load4`,
/// 256 B gives clean PCIe write-combining and L2 cache lines).
const UPLOAD_ALIGN: u64 = 256;
/// Linear output slice alignment inside `arena.output` (`D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT`).
const OUTPUT_ALIGN: u64 = 512;
/// Number of `victory-detile-gpu` worker threads pipelining staging + GPU waves.
const GPU_WORKERS: usize = 2;

/// 26-line `cs_5_1` GFX10/RDNA2 2D non-XOR BC1–BC7 detile compute shader with
/// embedded Root Signature (`b0`: 24 root constants, `t0`: raw tiled SRV,
/// `u0`: linear output UAV). Compiled lazily once via `crate::host::compile`.
const SHADER: &str = r#"
cbuffer Params : register(b0) {
    uint width;
    uint height;
    uint row_pitch;
    uint element_bytes;
    uint block_w_log2;
    uint block_h_log2;
    uint blocks_per_row;
    uint block_bytes;
    uint x0, x1, x2, x3, x4, x5, x6, x7;
    uint y0, y1, y2, y3, y4, y5, y6, y7;
};
ByteAddressBuffer tiled : register(t0);
RWByteAddressBuffer linear_out : register(u0);

[RootSignature("RootConstants(num32BitConstants=24, b0), SRV(t0), UAV(u0)")]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint x = id.x;
    uint y = id.y;
    if (x >= width || y >= height) return;
    uint bx = x >> block_w_log2;
    uint by = y >> block_h_log2;
    uint lx = x & ((1u << block_w_log2) - 1u);
    uint ly = y & ((1u << block_h_log2) - 1u);
    uint in_block =
        ((lx & 1u) ? x0 : 0u) | ((lx & 2u) ? x1 : 0u) | ((lx & 4u) ? x2 : 0u) | ((lx & 8u) ? x3 : 0u) |
        ((lx & 16u) ? x4 : 0u) | ((lx & 32u) ? x5 : 0u) | ((lx & 64u) ? x6 : 0u) | ((lx & 128u) ? x7 : 0u) |
        ((ly & 1u) ? y0 : 0u) | ((ly & 2u) ? y1 : 0u) | ((ly & 4u) ? y2 : 0u) | ((ly & 8u) ? y3 : 0u) |
        ((ly & 16u) ? y4 : 0u) | ((ly & 32u) ? y5 : 0u) | ((ly & 64u) ? y6 : 0u) | ((ly & 128u) ? y7 : 0u);
    uint src = (by * blocks_per_row + bx) * block_bytes + in_block;
    uint dst = y * row_pitch + x * element_bytes;
    if (element_bytes == 16u) {
        linear_out.Store4(dst, tiled.Load4(src));
    } else {
        linear_out.Store2(dst, tiled.Load2(src));
    }
}
"#;

/// Whether GPU texture detiling is enabled (`VICTORY_GPU_DETILE`; default on).
pub(super) fn enabled() -> bool {
    crate::toggled!("VICTORY_GPU_DETILE")
}

/// Minimum `staging.read` bytes for GPU detile routing (`VICTORY_GPU_DETILE_MIN_BYTES`,
/// default 256 KiB).
pub(super) fn min_bytes() -> usize {
    static MIN: OnceLock<usize> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("VICTORY_GPU_DETILE_MIN_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(DEFAULT_MIN_BYTES, |n| n.min(SCRATCH_BYTES as usize))
    })
}

/// Maximum textures batched into one GPU detile wave (`VICTORY_GPU_DETILE_BATCH`,
/// default 16, clamped to `1..=64`).
pub(super) fn batch_max_count() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("VICTORY_GPU_DETILE_BATCH")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(DEFAULT_BATCH_COUNT, |n| n.clamp(1, 64))
    })
}

/// Bounded 16 MiB arena count for the current VRAM pressure zone:
/// `4` normal (`Green`), `3` tight (`Yellow`), `2` critical (`Red`).
pub(super) fn arena_limit_for_zone(zone: crate::host::VramZone) -> usize {
    match zone {
        crate::host::VramZone::Green => 4,
        crate::host::VramZone::Yellow => 3,
        crate::host::VramZone::Red => 2,
    }
}

/// Whether mip `mip` of `layout` can be detiled by our 2D non-XOR BC1–BC7
/// compute shader.
pub(super) fn supports_mip(layout: &Layout, mip: u32) -> bool {
    let d = &layout.desc;
    if d.dimension != Dimension::Tex2d
        || d.depth != 1
        || layout.thick
        || d.samples != 1
        || d.block != 4
        || !matches!(d.element_bytes, 8 | 16)
        || d.swizzle == Swizzle::LINEAR
        || d.swizzle.xor()
        || !layout.addressable()
    {
        return false;
    }
    let Some(m) = layout.mips.get(mip as usize) else {
        return false;
    };
    if m.tail.is_some() || m.width == 0 || m.height == 0 {
        return false;
    }
    let [bw, bh, _] = layout.block;
    if bw == 0
        || bh == 0
        || !bw.is_power_of_two()
        || !bh.is_power_of_two()
        || bw > 256
        || bh > 256
        || m.pitch < bw
        || !m.pitch.is_multiple_of(bw)
        || m.rows < bh
        || !m.rows.is_multiple_of(bh)
    {
        return false;
    }
    if layout.alignment == 0
        || layout.alignment > u32::MAX as u64
        || !layout.alignment.is_power_of_two()
    {
        return false;
    }
    let Some(raw_bytes) = u64::from(m.pitch)
        .checked_mul(u64::from(m.rows))
        .and_then(|e| e.checked_mul(u64::from(d.element_bytes)))
    else {
        return false;
    };
    if !(MIN_MIP_BYTES..=SCRATCH_BYTES).contains(&raw_bytes) {
        return false;
    }
    let blocks_total = u64::from(m.rows / bh).saturating_mul(u64::from(m.pitch / bw));
    blocks_total.saturating_mul(layout.alignment) <= u32::MAX as u64
}

/// Builds the 24 `uint32` root constants for detiling `mip` of `layout` into a
/// linear buffer with `row_pitch` bytes per element row.
pub(super) fn parameters(layout: &Layout, mip: u32, row_pitch: u32) -> Option<[u32; 24]> {
    if !supports_mip(layout, mip) {
        return None;
    }
    let m = layout.mips.get(mip as usize)?;
    let eb = layout.desc.element_bytes;
    let min_pitch = m.width.checked_mul(eb)?;
    if row_pitch < min_pitch || !row_pitch.is_multiple_of(4) {
        return None;
    }
    let output_bytes = u64::from(m.height).checked_mul(u64::from(row_pitch))?;
    if output_bytes == 0 || output_bytes > SCRATCH_BYTES || output_bytes > u32::MAX as u64 {
        return None;
    }
    let [bw, bh, _] = layout.block;
    let [px, py, _] = layout.pattern_tables();
    if px.len() < bw as usize || py.len() < bh as usize {
        return None;
    }
    let mut x = [0u32; 8];
    let mut y = [0u32; 8];
    for bit in 0..8 {
        let step = 1u32 << bit;
        if step < bw {
            x[bit] = px[step as usize];
        }
        if step < bh {
            y[bit] = py[step as usize];
        }
    }
    Some([
        m.width,
        m.height,
        row_pitch,
        eb,
        bw.trailing_zeros(),
        bh.trailing_zeros(),
        m.pitch / bw,
        layout.alignment as u32,
        x[0],
        x[1],
        x[2],
        x[3],
        x[4],
        x[5],
        x[6],
        x[7],
        y[0],
        y[1],
        y[2],
        y[3],
        y[4],
        y[5],
        y[6],
        y[7],
    ])
}

/// Staging metadata subset checked by [`supports_shape`] (callable in unit
/// tests without allocating a D3D12 resource).
pub(super) struct StagingShape {
    pub(super) on_demand: bool,
    pub(super) once: bool,
    pub(super) first: u32,
    pub(super) level0: u32,
    pub(super) read_bytes: usize,
    pub(super) staging_bytes: u64,
}

/// Pure eligibility check for staging size/flags + layout.
pub(super) fn supports_shape(layout: &Layout, shape: StagingShape, min_bytes_floor: usize) -> bool {
    if shape.on_demand
        || !shape.once
        || shape.first != shape.level0
        || shape.read_bytes < min_bytes_floor
        || shape.staging_bytes > SCRATCH_BYTES
    {
        return false;
    }
    let d = &layout.desc;
    if d.dimension != Dimension::Tex2d
        || d.depth != 1
        || layout.thick
        || d.samples != 1
        || d.block != 4
        || !matches!(d.element_bytes, 8 | 16)
        || d.swizzle == Swizzle::LINEAR
        || d.swizzle.xor()
        || !layout.addressable()
    {
        return false;
    }
    (shape.first..d.mips).any(|mip| {
        let Some(m) = layout.mips.get(mip as usize) else {
            return false;
        };
        let raw_len = u64::from(m.pitch)
            .saturating_mul(u64::from(m.rows))
            .saturating_mul(u64::from(d.element_bytes));
        supports_mip(layout, mip)
            && m.offset.checked_add(raw_len).is_some_and(|end| end <= shape.read_bytes as u64)
    })
}

enum SubresourcePlan {
    Gpu {
        subresource_index: u32,
        raw_src_offset: usize,
        raw_len: usize,
        output_len: u64,
        params: [u32; 24],
        footprint: D3D12_SUBRESOURCE_FOOTPRINT,
    },
    Cpu {
        subresource_index: u32,
        footprint_index: usize,
    },
}

struct JobPlan {
    raw_needed: u64,
    output_needed: u64,
    subresources: Vec<SubresourcePlan>,
}

fn plan_job(staging: &Staging, min_bytes_floor: usize) -> Option<JobPlan> {
    let shape = StagingShape {
        on_demand: staging.on_demand,
        once: staging.once.load(Relaxed),
        first: staging.first,
        level0: staging.level0,
        read_bytes: staging.read,
        staging_bytes: staging.bytes,
    };
    if !supports_shape(&staging.layout, shape, min_bytes_floor) {
        return None;
    }
    let mut raw_needed = 0u64;
    let mut output_needed = 0u64;
    let mut gpu_mips = 0usize;
    let mut subresources = Vec::with_capacity(staging.footprints.len());
    for (i, (fp, &rows)) in staging.footprints.iter().zip(&staging.rows).enumerate() {
        let (mip, slice) = staging.part(i);
        if slice != 0 {
            return None;
        }
        let subresource_index = staging.first - staging.level0 + i as u32;
        if let Some(m) = staging.layout.mips.get(mip as usize)
            && rows == m.height
            && let Some(params) = parameters(&staging.layout, mip, fp.Footprint.RowPitch)
        {
            let raw_len = (u64::from(m.pitch)
                * u64::from(m.rows)
                * u64::from(staging.layout.desc.element_bytes)) as usize;
            let raw_end = m.offset.checked_add(raw_len as u64);
            let output_len = u64::from(fp.Footprint.RowPitch) * u64::from(rows);
            if raw_end.is_some_and(|end| end <= staging.read as u64) {
                let next_raw = raw_needed.next_multiple_of(UPLOAD_ALIGN).checked_add(raw_len as u64)?;
                let next_out = output_needed.next_multiple_of(OUTPUT_ALIGN).checked_add(output_len)?;
                if next_raw <= SCRATCH_BYTES && next_out <= SCRATCH_BYTES {
                    raw_needed = next_raw;
                    output_needed = next_out;
                    gpu_mips += 1;
                    subresources.push(SubresourcePlan::Gpu {
                        subresource_index,
                        raw_src_offset: m.offset as usize,
                        raw_len,
                        output_len,
                        params,
                        footprint: fp.Footprint,
                    });
                    continue;
                }
            }
        }
        subresources.push(SubresourcePlan::Cpu { subresource_index, footprint_index: i });
    }
    if gpu_mips == 0 {
        return None;
    }
    Some(JobPlan { raw_needed, output_needed, subresources })
}

/// Whether `staging` is eligible for the GPU compute detile queue.
#[cfg(test)]
pub(super) fn supports(staging: &Staging) -> bool {
    plan_job(staging, min_bytes()).is_some()
}

/// Compiled compute detile pipeline state + root signature (immutable after init).
struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

// SAFETY: `ID3D12RootSignature` and `ID3D12PipelineState` are immutable and
// free-threaded once created.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

impl Pass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let code = crate::host::compile(
            SHADER,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        )?;
        // SAFETY: compiled shader carries its own embedded RootSignature.
        unsafe {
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
            Ok(Self { root, pso })
        }
    }
}

/// One self-contained 16 MiB GPU detile arena (`UPLOAD` raw-tile + `DEFAULT`
/// UAV output + dedicated `COMPUTE` allocator/list/fence).
struct ArenaSlot {
    /// Kept alive for `upload_ptr` / `upload_gpu`.
    _upload: ID3D12Resource,
    upload_ptr: *mut u8,
    upload_gpu: u64,
    output: ID3D12Resource,
    output_gpu: u64,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    fence_value: u64,
}

// SAFETY: an `ArenaSlot` is exclusively owned by whichever worker checked it
// out (or parked in the idle pool after its fence completed); none of its COM
// objects or mapped pointer are accessed concurrently.
unsafe impl Send for ArenaSlot {}

impl ArenaSlot {
    fn new(host: &crate::host::Host) -> windows::core::Result<Self> {
        let (upload, upload_ptr) = host
            .upload_buffer_own(SCRATCH_BYTES)
            .ok_or_else(windows::core::Error::empty)?;
        let output = host
            .uav_buffer_local(SCRATCH_BYTES)
            .ok_or_else(windows::core::Error::empty)?;
        crate::host::name(&upload, || "gpu detile upload arena".into());
        crate::host::name(&output, || "gpu detile output arena".into());
        // SAFETY: plain D3D12 object creation on the live host device.
        unsafe {
            let upload_gpu = upload.GetGPUVirtualAddress();
            let output_gpu = output.GetGPUVirtualAddress();
            let allocator: ID3D12CommandAllocator =
                host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
            let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_COMPUTE,
                &allocator,
                None,
            )?;
            list.Close()?;
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Self {
                _upload: upload,
                upload_ptr,
                upload_gpu,
                output,
                output_gpu,
                allocator,
                list,
                fence,
                fence_value: 0,
            })
        }
    }
}

/// Generic bounded non-blocking slot pool (kept generic so unit tests verify
/// exact capacity, busy-fallback, and tight-VRAM trimming without D3D12).
pub(super) struct BoundedPool<T> {
    state: Mutex<PoolState<T>>,
}

struct PoolState<T> {
    idle: Vec<T>,
    checked_out: usize,
}

impl<T> BoundedPool<T> {
    pub(super) const fn new() -> Self {
        Self { state: Mutex::new(PoolState { idle: Vec::new(), checked_out: 0 }) }
    }

    /// Non-blocking checkout: reuses an idle slot or constructs a new one
    /// outside the mutex up to `limit`. Returns `Ok(None)` immediately when
    /// `limit` slots are already checked out so callers fall back to CPU
    /// without ever blocking (`#1310`).
    pub(super) fn try_acquire<E>(
        &self,
        limit: usize,
        make: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = state.idle.pop() {
                state.checked_out += 1;
                return Ok(Some(slot));
            }
            if state.checked_out >= limit {
                return Ok(None);
            }
            state.checked_out += 1;
        }
        match make() {
            Ok(slot) => Ok(Some(slot)),
            Err(e) => {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.checked_out = state.checked_out.saturating_sub(1);
                Err(e)
            }
        }
    }

    /// Returns a clean slot to the pool, dropping excess idle slots outside
    /// the mutex if `limit` shrank (e.g. VRAM entered `Yellow`/`Red`).
    pub(super) fn release(&self, slot: T, limit: usize) {
        let mut to_drop: Vec<T> = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.checked_out = state.checked_out.saturating_sub(1);
            if state.checked_out + state.idle.len() < limit {
                state.idle.push(slot);
            } else {
                to_drop.push(slot);
            }
            while state.checked_out + state.idle.len() > limit {
                if let Some(extra) = state.idle.pop() {
                    to_drop.push(extra);
                } else {
                    break;
                }
            }
        }
        drop(to_drop);
    }

    /// Releases a slot reservation without returning the slot to `idle`
    /// (for quarantined post-submit uncertain slots or failed `Close()` slots).
    pub(super) fn retire_checked_out(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.checked_out = state.checked_out.saturating_sub(1);
    }

    #[cfg(test)]
    pub(super) fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.idle.len(), state.checked_out)
    }
}

static ARENA_POOL: BoundedPool<ArenaSlot> = BoundedPool::new();
/// Arenas whose `ExecuteCommandLists` ran before a `Signal` / wait error:
/// kept alive so the GPU never reads freed upload/UAV/allocator memory.
static QUARANTINED_ARENAS: LazyLock<Mutex<Vec<ArenaSlot>>> = LazyLock::new(|| Mutex::new(Vec::new()));

struct QueuedJob {
    job: Arc<Job>,
    plan: JobPlan,
}

static GPU_QUEUE: (Mutex<VecDeque<QueuedJob>>, Condvar) =
    (Mutex::new(VecDeque::new()), Condvar::new());
static GPU_ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);
static GPU_WORKERS_CLOSED: AtomicBool = AtomicBool::new(false);
/// Telemetry: `[jobs_done, gpu_bytes, waves, fallback_cpu, total_us]`.
static GPU_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

struct GpuRuntime {
    queue: ID3D12CommandQueue,
    pass: Pass,
}

// SAFETY: `ID3D12CommandQueue` and `Pass` are free-threaded.
unsafe impl Send for GpuRuntime {}
// SAFETY: as above.
unsafe impl Sync for GpuRuntime {}

struct GpuWorkerGuard;

impl Drop for GpuWorkerGuard {
    fn drop(&mut self) {
        if GPU_ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel) == 1 {
            let stranded: Vec<QueuedJob> = {
                let mut q = GPU_QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                GPU_WORKERS_CLOSED.store(true, Ordering::Release);
                q.drain(..).collect()
            };
            for item in stranded {
                super::enqueue_cpu(item.job);
            }
        }
    }
}

fn gpu_runtime() -> Option<&'static GpuRuntime> {
    if GPU_WORKERS_CLOSED.load(Ordering::Acquire) {
        return None;
    }
    static RUNTIME: OnceLock<Option<GpuRuntime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let host = crate::host::host()?;
            let pass = match Pass::new(&host.device) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "VICTORY_GPU_DETILE shader/PSO init failed; staying on CPU detile");
                    GPU_WORKERS_CLOSED.store(true, Ordering::Release);
                    return None;
                }
            };
            // SAFETY: plain D3D12_COMMAND_LIST_TYPE_COMPUTE queue creation.
            let queue: ID3D12CommandQueue = unsafe {
                match host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    ..Default::default()
                }) {
                    Ok(q) => q,
                    Err(e) => {
                        tracing::warn!(error = %e, "VICTORY_GPU_DETILE compute queue creation failed; staying on CPU detile");
                        GPU_WORKERS_CLOSED.store(true, Ordering::Release);
                        return None;
                    }
                }
            };
            crate::host::name(&queue, || "gpu detile compute queue".into());
            let mut spawned = 0usize;
            for n in 0..GPU_WORKERS {
                GPU_ACTIVE_WORKERS.fetch_add(1, Ordering::AcqRel);
                let ok = std::thread::Builder::new()
                    .name(format!("victory-detile-gpu {n}"))
                    .spawn(move || {
                        let _guard = GpuWorkerGuard;
                        crate::cores::keep_streaming_worker(
                            "victory-detile-gpu",
                            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                        );
                        worker_loop(n);
                    })
                    .is_ok();
                if ok {
                    spawned += 1;
                } else {
                    GPU_ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
            }
            if spawned == 0 {
                GPU_WORKERS_CLOSED.store(true, Ordering::Release);
                return None;
            }
            tracing::info!(
                workers = spawned,
                min_bytes = min_bytes(),
                batch_max = batch_max_count(),
                arena_mb = SCRATCH_BYTES >> 20,
                "GPU texture detiling active on dedicated COMPUTE queue (VICTORY_GPU_DETILE=1)"
            );
            Some(GpuRuntime { queue, pass })
        })
        .as_ref()
}

/// Attempts to route `job` to the GPU compute detile queue without blocking.
/// Returns `true` if accepted, or `false` if the caller should enqueue `job`
/// onto the existing CPU + `CopyQueue` path.
pub(super) fn try_send(job: &Arc<Job>) -> bool {
    if !enabled() || GPU_WORKERS_CLOSED.load(Ordering::Acquire) {
        return false;
    }
    let Some(plan) = plan_job(&job.staging, min_bytes()) else {
        return false;
    };
    if gpu_runtime().is_none() {
        return false;
    }
    let max_queued = batch_max_count()
        .saturating_mul(arena_limit_for_zone(crate::host::current_vram_zone()))
        .max(batch_max_count());
    let mut queue = GPU_QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
    if GPU_WORKERS_CLOSED.load(Ordering::Acquire) || queue.len() >= max_queued {
        drop(queue);
        GPU_STATS[3].fetch_add(1, Relaxed);
        return false;
    }
    queue.push_back(QueuedJob { job: job.clone(), plan });
    drop(queue);
    GPU_QUEUE.1.notify_one();
    true
}

/// Wakes any coalescing GPU-detile workers when `drain()`/`listed()`/`wait_pending()`
/// is waiting on in-flight uploads.
pub(super) fn notify_all() {
    GPU_QUEUE.1.notify_all();
}

struct GpuDispatch {
    params: [u32; 24],
    upload_offset: u64,
    output_offset: u64,
    width: u32,
    height: u32,
}

enum SubCopy {
    FromArena {
        subresource_index: u32,
        output_offset: u64,
        footprint: D3D12_SUBRESOURCE_FOOTPRINT,
    },
    FromStaging {
        subresource_index: u32,
        footprint_index: usize,
    },
}

struct StagedMeta {
    hash: crate::texture::Digest,
    quick_fp: u64,
    partial_frame: Option<u64>,
    read_bytes: usize,
    gpu_bytes: u64,
    cpu_prep_us: u64,
}

struct PreparedJob {
    job: Arc<Job>,
    meta: StagedMeta,
    copies: Vec<SubCopy>,
}

enum StageOutcome {
    Ready(PreparedJob),
    FallbackCpu,
}

/// Reads `job.staging`'s title memory, copies its GPU-detilable mips directly
/// into `arena.upload`, and CPU-detiles any remaining tiny/tail mips into
/// `job.staging.data`. Does NOT mutate `staging.last` until `CopyOutcome::Completed`
/// so a pre-submit rollback or CPU fallback sees clean state.
fn stage_job_into_arena(
    job: &Arc<Job>,
    plan: &JobPlan,
    arena: &ArenaSlot,
    upload_cursor: &mut u64,
    output_cursor: &mut u64,
    dispatches: &mut Vec<GpuDispatch>,
) -> StageOutcome {
    let started = std::time::Instant::now();
    let staging = &job.staging;
    let size = staging.read;
    let start = staging.memory as usize;
    {
        let last = staging.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.hash.is_some() {
            return StageOutcome::FallbackCpu;
        }
    }
    let mapped = if crate::texture::no_wait() {
        let Some(guard) = crate::watch::title_memory_reading_of_now(start, size) else {
            return StageOutcome::FallbackCpu;
        };
        guard
    } else {
        crate::watch::title_memory_reading_of(start, size)
    };

    let saved_upload = *upload_cursor;
    let saved_output = *output_cursor;
    let saved_dispatches = dispatches.len();

    let mut stage_from_slice = |tiled: &[u8], partial_frame: Option<u64>| -> StageOutcome {
        let hash = crate::texture::digest_tex(tiled);
        let quick_fp = crate::texture::fingerprint_slice(tiled);
        let mut copies = Vec::with_capacity(plan.subresources.len());
        let mut gpu_bytes = 0u64;
        for sub in &plan.subresources {
            match sub {
                SubresourcePlan::Gpu {
                    subresource_index,
                    raw_src_offset,
                    raw_len,
                    output_len,
                    params,
                    footprint,
                } => {
                    let up_off = upload_cursor.next_multiple_of(UPLOAD_ALIGN);
                    let out_off = output_cursor.next_multiple_of(OUTPUT_ALIGN);
                    if up_off + (*raw_len as u64) > SCRATCH_BYTES
                        || out_off + *output_len > SCRATCH_BYTES
                        || *raw_src_offset + *raw_len > tiled.len()
                    {
                        *upload_cursor = saved_upload;
                        *output_cursor = saved_output;
                        dispatches.truncate(saved_dispatches);
                        return StageOutcome::FallbackCpu;
                    }
                    // SAFETY: `arena.upload` is persistently mapped for `SCRATCH_BYTES`
                    // and bounds were checked above; `tiled` is valid for `raw_src_offset + raw_len`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            tiled.as_ptr().add(*raw_src_offset),
                            arena.upload_ptr.add(up_off as usize),
                            *raw_len,
                        );
                    }
                    *upload_cursor = up_off + (*raw_len as u64);
                    *output_cursor = out_off + *output_len;
                    gpu_bytes += *raw_len as u64;
                    dispatches.push(GpuDispatch {
                        params: *params,
                        upload_offset: up_off,
                        output_offset: out_off,
                        width: params[0],
                        height: params[1],
                    });
                    copies.push(SubCopy::FromArena {
                        subresource_index: *subresource_index,
                        output_offset: out_off,
                        footprint: *footprint,
                    });
                }
                SubresourcePlan::Cpu { subresource_index, footprint_index } => {
                    let fp = &staging.footprints[*footprint_index];
                    let rows = staging.rows[*footprint_index];
                    let (mip, slice) = staging.part(*footprint_index);
                    let f = fp.Footprint;
                    let pitch = f.RowPitch as usize;
                    let len = (pitch * rows as usize * f.Depth as usize)
                        .min(staging.bytes.saturating_sub(fp.Offset) as usize);
                    // SAFETY: `staging.data` is persistently mapped for `staging.bytes`
                    // and exclusively written by this upload job.
                    let linear = unsafe {
                        std::slice::from_raw_parts_mut(staging.data.add(fp.Offset as usize), len)
                    };
                    if let Err(e) =
                        staging.layout.detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
                    {
                        tracing::warn!(?e, mip, slice, "GPU detile tail mip CPU fallback failed");
                        *upload_cursor = saved_upload;
                        *output_cursor = saved_output;
                        dispatches.truncate(saved_dispatches);
                        return StageOutcome::FallbackCpu;
                    }
                    copies.push(SubCopy::FromStaging {
                        subresource_index: *subresource_index,
                        footprint_index: *footprint_index,
                    });
                }
            }
        }
        StageOutcome::Ready(PreparedJob {
            job: job.clone(),
            meta: StagedMeta {
                hash,
                quick_fp,
                partial_frame,
                read_bytes: size,
                gpu_bytes,
                cpu_prep_us: started.elapsed().as_micros() as u64,
            },
            copies,
        })
    };

    let outcome = if !crate::texture::committed(staging.memory, size) {
        let frame = crate::frame::current();
        crate::texture::with_read(size, |read| {
            crate::host::copy_mapped(read.as_mut_ptr(), staging.memory, size, false);
            if read.iter().all(|&b| b == 0) {
                return StageOutcome::FallbackCpu;
            }
            stage_from_slice(read, Some(frame))
        })
    } else if !crate::watch::soft_runs(start, size).is_empty() {
        crate::texture::with_title(staging.memory, size, |tiled| stage_from_slice(tiled, None))
    } else {
        // SAFETY: `committed(staging.memory, size)` succeeded and `mapped`
        // prevents the runtime from unmapping title memory until dropped.
        let tiled = unsafe { std::slice::from_raw_parts(staging.memory, size) };
        stage_from_slice(tiled, None)
    };
    drop(mapped);
    outcome
}

fn commit_staged_meta(prepared: &[PreparedJob]) {
    let preparing = &crate::host::PREPARING;
    for item in prepared {
        let staging = &item.job.staging;
        {
            let mut last = staging.last.lock().unwrap_or_else(|e| e.into_inner());
            last.hash = Some(item.meta.hash);
            last.quick_fp = item.meta.quick_fp;
            last.clean_blinds = 0;
            if let Some(frame) = item.meta.partial_frame {
                last.partial = Some(frame);
            }
        }
        staging.dirty.store(true, Relaxed);
        preparing[2].fetch_add(item.meta.cpu_prep_us, Relaxed);
        preparing[3].fetch_add(item.meta.read_bytes as u64, Relaxed);
        let swizzle = staging.layout.desc.swizzle.0 as usize;
        if let Some(mode) = crate::texture::BY_MODE.get(swizzle) {
            mode.fetch_add(item.meta.read_bytes as u64, Relaxed);
        }
        crate::texture::DETILED[1].fetch_add(item.meta.read_bytes as u64, Relaxed);
        crate::texture::DETILED[2].fetch_add(1, Relaxed);
    }
}

fn execute_wave(
    runtime: &GpuRuntime,
    arena: &mut ArenaSlot,
    dispatches: &[GpuDispatch],
    prepared: &[PreparedJob],
) -> CopyOutcome {
    arena.fence_value += 1;
    let value = arena.fence_value;
    // SAFETY: `arena` is exclusively owned by this worker and its previous
    // submission completed; `prepared` keeps every staging/texture alive until
    // the fence wait finishes.
    let cmd_list: ID3D12CommandList = unsafe {
        if let Err(err) = arena.allocator.Reset() {
            return CopyOutcome::PreSubmitFailed { err, close_failed: false };
        }
        if let Err(err) = arena.list.Reset(&arena.allocator, None) {
            return CopyOutcome::PreSubmitFailed { err, close_failed: false };
        }
        let to_uav = [crate::host::transition(
            &arena.output,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )];
        arena.list.ResourceBarrier(&to_uav);
        arena.list.SetComputeRootSignature(&runtime.pass.root);
        arena.list.SetPipelineState(&runtime.pass.pso);
        for d in dispatches {
            arena.list.SetComputeRoot32BitConstants(
                0,
                d.params.len() as u32,
                d.params.as_ptr().cast(),
                0,
            );
            arena.list.SetComputeRootShaderResourceView(1, arena.upload_gpu + d.upload_offset);
            arena.list.SetComputeRootUnorderedAccessView(2, arena.output_gpu + d.output_offset);
            arena.list.Dispatch(d.width.div_ceil(64), d.height, 1);
        }
        let to_copy = [crate::host::transition(
            &arena.output,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )];
        arena.list.ResourceBarrier(&to_copy);
        for item in prepared {
            let (s, texture) = (&item.job.staging, &item.job.copy.texture);
            for copy in &item.copies {
                match copy {
                    SubCopy::FromArena { subresource_index, output_offset, footprint } => {
                        let to = D3D12_TEXTURE_COPY_LOCATION {
                            // SAFETY: borrowed pointer never released by the location.
                            pResource: std::mem::transmute_copy(texture),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                SubresourceIndex: *subresource_index,
                            },
                        };
                        let from = D3D12_TEXTURE_COPY_LOCATION {
                            // SAFETY: as above.
                            pResource: std::mem::transmute_copy(&arena.output),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                    Offset: *output_offset,
                                    Footprint: *footprint,
                                },
                            },
                        };
                        arena.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    }
                    SubCopy::FromStaging { subresource_index, footprint_index } => {
                        let fp = &s.footprints[*footprint_index];
                        let to = D3D12_TEXTURE_COPY_LOCATION {
                            // SAFETY: borrowed pointer never released by the location.
                            pResource: std::mem::transmute_copy(texture),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                SubresourceIndex: *subresource_index,
                            },
                        };
                        let from = D3D12_TEXTURE_COPY_LOCATION {
                            // SAFETY: as above.
                            pResource: std::mem::transmute_copy(&s.buffer),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                    Offset: s.base + fp.Offset,
                                    ..*fp
                                },
                            },
                        };
                        arena.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    }
                }
            }
        }
        let to_common = [crate::host::transition(
            &arena.output,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
        )];
        arena.list.ResourceBarrier(&to_common);
        if let Err(err) = arena.list.Close() {
            return CopyOutcome::PreSubmitFailed { err, close_failed: true };
        }
        match arena.list.cast() {
            Ok(cl) => cl,
            Err(err) => return CopyOutcome::PreSubmitFailed { err, close_failed: false },
        }
    };
    // SAFETY: closed `COMPUTE` command list with live resources; routed through
    // `residency::execute_command_lists` (`P0-R1-2`).
    unsafe {
        crate::residency::execute_command_lists(&runtime.queue, &[Some(cmd_list)]);
        if let Err(e) = runtime.queue.Signal(&arena.fence, value) {
            return CopyOutcome::PostSubmitUncertain(e);
        }
        if let Err(e) = arena
            .fence
            .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
        {
            return CopyOutcome::PostSubmitUncertain(e);
        }
    }
    CopyOutcome::Completed
}

fn worker_loop(worker_id: usize) {
    let Some(host) = crate::host::host() else {
        return;
    };
    let Some(runtime) = gpu_runtime() else {
        return;
    };
    let batch_max = batch_max_count();
    loop {
        let mut wave: Vec<QueuedJob> = Vec::with_capacity(batch_max);
        let mut wave_raw = 0u64;
        let mut wave_out = 0u64;
        {
            let mut queue = GPU_QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
            while queue.is_empty() {
                queue = GPU_QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
            }
            let pop_fitting = |q: &mut VecDeque<QueuedJob>,
                                   wave: &mut Vec<QueuedJob>,
                                   wave_raw: &mut u64,
                                   wave_out: &mut u64| {
                while wave.len() < batch_max {
                    let Some(front) = q.front() else {
                        break;
                    };
                    let next_raw = wave_raw.next_multiple_of(UPLOAD_ALIGN) + front.plan.raw_needed;
                    let next_out = wave_out.next_multiple_of(OUTPUT_ALIGN) + front.plan.output_needed;
                    if !wave.is_empty() && (next_raw > SCRATCH_BYTES || next_out > SCRATCH_BYTES) {
                        break;
                    }
                    let item = q.pop_front().expect("checked front");
                    *wave_raw = next_raw;
                    *wave_out = next_out;
                    wave.push(item);
                }
            };
            pop_fitting(&mut queue, &mut wave, &mut wave_raw, &mut wave_out);
            let skip_coalesce = wave.len() >= batch_max
                || wave_raw >= SCRATCH_BYTES
                || wave_out >= SCRATCH_BYTES
                || super::IN_FLIGHT.load(Ordering::Acquire) >= 16
                || super::DRAINING.load(Ordering::Acquire) > 0
                || crate::host::now_ms() < 45_000;
            if !skip_coalesce {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1);
                while wave.len() < batch_max
                    && wave_raw < SCRATCH_BYTES
                    && wave_out < SCRATCH_BYTES
                    && super::DRAINING.load(Ordering::Acquire) == 0
                {
                    pop_fitting(&mut queue, &mut wave, &mut wave_raw, &mut wave_out);
                    if wave.len() >= batch_max
                        || wave_raw >= SCRATCH_BYTES
                        || wave_out >= SCRATCH_BYTES
                    {
                        break;
                    }
                    let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                        break;
                    };
                    let (q, timed_out) =
                        GPU_QUEUE.1.wait_timeout(queue, rem).unwrap_or_else(|e| e.into_inner());
                    queue = q;
                    if timed_out.timed_out() {
                        break;
                    }
                }
            }
        }

        let limit = arena_limit_for_zone(crate::host::current_vram_zone());
        let mut arena = match ARENA_POOL.try_acquire(limit, || ArenaSlot::new(host)) {
            Ok(Some(slot)) => slot,
            Ok(None) => {
                // Non-blocking anti-livelock fallback (`#1310`): all arenas are
                // busy, so hand this wave directly to the CPU CopyQueue workers.
                GPU_STATS[3].fetch_add(wave.len() as u64, Relaxed);
                for item in wave {
                    super::enqueue_cpu(item.job);
                }
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    worker = worker_id,
                    error = %e,
                    "GPU detile arena allocation failed; falling back to CPU CopyQueue"
                );
                GPU_STATS[3].fetch_add(wave.len() as u64, Relaxed);
                for item in wave {
                    super::enqueue_cpu(item.job);
                }
                continue;
            }
        };

        let wave_started = std::time::Instant::now();
        let mut upload_cursor = 0u64;
        let mut output_cursor = 0u64;
        let mut dispatches: Vec<GpuDispatch> = Vec::with_capacity(wave.len() * 2);
        let mut prepared: Vec<PreparedJob> = Vec::with_capacity(wave.len());
        for item in wave {
            match stage_job_into_arena(
                &item.job,
                &item.plan,
                &arena,
                &mut upload_cursor,
                &mut output_cursor,
                &mut dispatches,
            ) {
                StageOutcome::Ready(ready) => prepared.push(ready),
                StageOutcome::FallbackCpu => {
                    GPU_STATS[3].fetch_add(1, Relaxed);
                    super::enqueue_cpu(item.job);
                }
            }
        }
        if prepared.is_empty() || dispatches.is_empty() {
            for item in prepared {
                super::enqueue_cpu(item.job);
            }
            let release_limit = arena_limit_for_zone(crate::host::current_vram_zone());
            ARENA_POOL.release(arena, release_limit);
            continue;
        }

        let outcome = execute_wave(runtime, &mut arena, &dispatches, &prepared);
        let wave_us = wave_started.elapsed().as_micros() as u64;
        let gpu_bytes: u64 = prepared.iter().map(|p| p.meta.gpu_bytes).sum();
        match outcome {
            CopyOutcome::Completed => {
                commit_staged_meta(&prepared);
                let job_count = prepared.len() as u64;
                let jobs: Vec<Arc<Job>> = prepared.into_iter().map(|p| p.job).collect();
                let done_jobs = GPU_STATS[0].fetch_add(job_count, Relaxed) + job_count;
                let done_bytes = GPU_STATS[1].fetch_add(gpu_bytes, Relaxed) + gpu_bytes;
                let waves = GPU_STATS[2].fetch_add(1, Relaxed) + 1;
                let total_us = GPU_STATS[4].fetch_add(wave_us, Relaxed) + wave_us;
                if waves == 1 || waves.is_multiple_of(1000) {
                    tracing::info!(
                        gpu_detile_jobs = done_jobs,
                        gpu_detile_mb = done_bytes >> 20,
                        waves,
                        avg_wave_ms = format_args!("{:.2}", total_us as f64 / waves as f64 / 1e3),
                        fallback_cpu = GPU_STATS[3].load(Relaxed),
                        "GPU compute texture detiling telemetry (VICTORY_GPU_DETILE=1)"
                    );
                }
                super::settle_copy_outcome(100 + worker_id, jobs, CopyOutcome::Completed);
                let release_limit = arena_limit_for_zone(crate::host::current_vram_zone());
                ARENA_POOL.release(arena, release_limit);
            }
            CopyOutcome::PreSubmitFailed { err, close_failed } => {
                let jobs: Vec<Arc<Job>> = prepared.into_iter().map(|p| p.job).collect();
                super::settle_copy_outcome(
                    100 + worker_id,
                    jobs,
                    CopyOutcome::PreSubmitFailed { err, close_failed },
                );
                if close_failed {
                    ARENA_POOL.retire_checked_out();
                    drop(arena);
                } else {
                    let release_limit = arena_limit_for_zone(crate::host::current_vram_zone());
                    ARENA_POOL.release(arena, release_limit);
                }
            }
            CopyOutcome::PostSubmitUncertain(e) => {
                let jobs: Vec<Arc<Job>> = prepared.into_iter().map(|p| p.job).collect();
                super::settle_copy_outcome(
                    100 + worker_id,
                    jobs,
                    CopyOutcome::PostSubmitUncertain(e),
                );
                ARENA_POOL.retire_checked_out();
                QUARANTINED_ARENAS.lock().unwrap_or_else(|e| e.into_inner()).push(arena);
            }
        }
    }
}

/// Test seam: executes our real `cs_5_1` detile shader on a `COMPUTE` queue for
/// a single mip of `layout` and reads the linear output back to CPU so unit
/// tests can verify byte-for-byte parity against [`Layout::detile`].
#[cfg(test)]
pub(super) fn detile_mip_on_gpu_for_test(
    host: &crate::host::Host,
    layout: &Layout,
    mip: u32,
    tiled: &[u8],
    row_pitch: u32,
) -> Option<Vec<u8>> {
    let params = parameters(layout, mip, row_pitch)?;
    let m = layout.mips.get(mip as usize)?;
    let raw_len = (u64::from(m.pitch) * u64::from(m.rows) * u64::from(layout.desc.element_bytes)) as usize;
    let raw_start = m.offset as usize;
    if raw_start + raw_len > tiled.len() {
        return None;
    }
    let output_len = (u64::from(row_pitch) * u64::from(m.height)) as usize;
    let pass = Pass::new(&host.device).ok()?;
    let arena = ArenaSlot::new(host).ok()?;
    let readback = host.read_back_buffer(output_len as u64)?;
    // SAFETY: `arena.upload` is mapped for `SCRATCH_BYTES >= raw_len`.
    unsafe {
        std::ptr::copy_nonoverlapping(tiled.as_ptr().add(raw_start), arena.upload_ptr, raw_len);
    }
    // SAFETY: plain `COMPUTE` queue + single-wave record/execute/readback.
    unsafe {
        let queue: ID3D12CommandQueue = host
            .device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                ..Default::default()
            })
            .ok()?;
        arena.allocator.Reset().ok()?;
        arena.list.Reset(&arena.allocator, None).ok()?;
        let to_uav = [crate::host::transition(
            &arena.output,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )];
        arena.list.ResourceBarrier(&to_uav);
        arena.list.SetComputeRootSignature(&pass.root);
        arena.list.SetPipelineState(&pass.pso);
        arena.list.SetComputeRoot32BitConstants(0, params.len() as u32, params.as_ptr().cast(), 0);
        arena.list.SetComputeRootShaderResourceView(1, arena.upload_gpu);
        arena.list.SetComputeRootUnorderedAccessView(2, arena.output_gpu);
        arena.list.Dispatch(params[0].div_ceil(64), params[1], 1);
        let to_copy = [crate::host::transition(
            &arena.output,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )];
        arena.list.ResourceBarrier(&to_copy);
        arena.list.CopyBufferRegion(&readback, 0, &arena.output, 0, output_len as u64);
        let to_common = [crate::host::transition(
            &arena.output,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
        )];
        arena.list.ResourceBarrier(&to_common);
        arena.list.Close().ok()?;
        let cl: ID3D12CommandList = arena.list.cast().ok()?;
        crate::residency::execute_command_lists(&queue, &[Some(cl)]);
        queue.Signal(&arena.fence, 1).ok()?;
        arena
            .fence
            .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
            .ok()?;
        let mut ptr = std::ptr::null_mut();
        readback.Map(0, None, Some(&mut ptr)).ok()?;
        let out = std::slice::from_raw_parts(ptr.cast::<u8>(), output_len).to_vec();
        readback.Unmap(0, None);
        Some(out)
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/texture/detile_gpu.rs"]
mod tests;
