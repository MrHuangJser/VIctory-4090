//! The host GPU: one D3D12 device and direct queue (decision 0007), and a
//! window to present on.
//!
//! shortcut: every submission is waited for, so CPU and GPU never overlap
//! (unless `VICTORY_LATE_WAIT=1`, see [`late`]);
//! overlap them with per-submission fences once more than clears run.
//!
//! Diagnostics (`#[cfg(feature = "diagnostics")]`): `Host::present` also hooks
//! `crate::popwatch::take` on two-plane composed backbuffers (when
//! `VICTORY_POP_ALL=1` / `popwatch::on()`) so consecutive-frame flicker
//! verification works on Series S two-plane composition regardless of display
//! sleep state, with zero overhead in release builds.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

/// Re-exported host shadow buffer type for cross-module `HostList` APIs.
pub(crate) use crate::shadow::Shadow;

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    pc_state(state) & !BUFFER_ONLY
}

/// Render target views live only until their command is recorded, so a
/// ring of host descriptors is enough.
const RTV_RING: u32 = 1024;

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`, behind the submission lock.
    submitted: Mutex<u64>,
    event: HANDLE,
    // Kept alive so `rtv_start` remains valid.
    #[allow(dead_code)]
    rtvs: ID3D12DescriptorHeap,
    rtv_start: usize,
    rtv_size: u32,
    /// A ring of depth views, used as `rtvs`.
    #[allow(dead_code)]
    dsvs: ID3D12DescriptorHeap,
    dsv_start: usize,
    dsv_size: u32,
    next_dsv: AtomicU32,
    /// With `VICTORY_D3D12_DEBUG` set (diagnostics builds): the debug
    /// layer's messages.
    messages: Option<ID3D12InfoQueue>,
    next_rtv: AtomicU32,
    presenter: Mutex<Presentation>,
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
    /// 1-descriptor shader-visible fallback heaps bound when a command list
    /// omits a view or sampler heap while using directly-indexed root signatures.
    fallback_view: OnceLock<Option<ID3D12DescriptorHeap>>,
    fallback_sampler: OnceLock<Option<ID3D12DescriptorHeap>>,
    /// With [`relay_copy`]: the card's copy queue and the list for it, made
    /// once ([`Host::relay_copying`]); `None` inside if they could not be.
    relay_copying: OnceLock<Option<(Prelude, ID3D12CommandQueue)>>,
    /// Dedicated host `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue (`VICTORY_ASYNC_COMPUTE=1`).
    pub(crate) compute_queue: Option<ID3D12CommandQueue>,
    /// Fence signalled after each `compute_queue` submission (`VICTORY_ASYNC_COMPUTE=1`).
    pub(crate) compute_fence: Option<ID3D12Fence>,
    /// Dedicated `DIRECT -> COMPUTE` handoff fence so `self.fence` stays strictly
    /// monotonic even when a compute submission has a trailing `card_check` on `DIRECT`.
    d2c_fence: Option<ID3D12Fence>,
    d2c_val: std::sync::atomic::AtomicU64,
    /// Last value signalled on `compute_fence`, behind `self.submitted`.
    compute_submitted: Mutex<u64>,
    /// Last `compute_fence` value whose `compute_queue.Signal` has actually been
    /// submitted to `compute_queue` (on `victory-send` or non-published `submit`).
    /// `wait_compute_on_direct_for_present` MUST read this (never `compute_submitted`)
    /// so a Present popped from `SENDS` ahead of a newer compute `Handoff` never
    /// emits `self.queue.Wait(cf, future_c_val)` and deadlocks `d2c_fence`!
    compute_sent: std::sync::atomic::AtomicU64,
    /// In-flight async compute submissions tracked for selective `DIRECT` waits
    /// (`self.queue.Wait(&compute_fence, v)` only on real texture/buffer overlap).
    active_compute: Mutex<Vec<ActiveComputeFlight>>,
    /// Pending `compute_fence` value requested by a cross-queue `Job::Wait` in
    /// `queue::behind`, consumed by the next `DIRECT` submission.
    pending_direct_wait_compute: std::sync::atomic::AtomicU64,
}

/// Resource footprint of an in-flight `compute_queue` submission used to emit
/// `self.queue.Wait(&compute_fence, fence)` only when a subsequent `DIRECT`
/// submission genuinely overlaps it (texture or `Shadow` WAW/RAW/WAR hazard).
struct ActiveComputeFlight {
    fence: u64,
    written_textures: Vec<usize>,
    read_textures: Vec<usize>,
    written_shadows: Vec<usize>,
    read_shadows: Vec<usize>,
}

/// Pure hazard-detection helper shared by [`Host::compute_wait_needed`] and
/// unit tests: returns the highest `flight.fence > min_fence` among `active`
/// whose texture or `Shadow` footprint has a WAW, RAW, or WAR hazard with
/// `(dir_tex, dir_written_shadows, dir_read_shadows)`. Pure RAR overlaps do
/// not stall.
fn active_compute_hazard_fence(
    active: &[ActiveComputeFlight],
    min_fence: u64,
    dir_tex: &[(usize, bool)],
    dir_written_shadows: &[usize],
    dir_read_shadows: &[usize],
) -> u64 {
    let mut need = min_fence;
    for f in active {
        if f.fence <= need {
            continue;
        }
        let tex_hit = dir_tex.iter().any(|&(ptr, writes)| {
            f.written_textures.contains(&ptr) || (writes && f.read_textures.contains(&ptr))
        });
        if tex_hit {
            need = f.fence;
            continue;
        }
        let shadow_hit = dir_read_shadows
            .iter()
            .any(|ptr| f.written_shadows.contains(ptr))
            || dir_written_shadows
                .iter()
                .any(|ptr| f.written_shadows.contains(ptr) || f.read_shadows.contains(ptr));
        if shadow_hit {
            need = f.fence;
        }
    }
    need
}

/// Collects deduplicated `(written_shadows, read_shadows)` `Arc::as_ptr` keys
/// touched by `runs`, `declared`, `picked_written`, and cross-shadow copy ops
/// (`extra_written`, `extra_read`) for cross-queue `ActiveComputeFlight` hazard tracking.
fn collect_list_shadows(
    runs: &[&HostList],
    declared: &[Declared],
    picked_written: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
    extra_written: &[usize],
    extra_read: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let mut written: Vec<usize> = Vec::with_capacity(declared.len() + picked_written.len() + extra_written.len());
    let mut read: Vec<usize> = Vec::with_capacity(extra_read.len());
    written.extend_from_slice(extra_written);
    read.extend_from_slice(extra_read);
    for (shadow, _) in declared {
        written.push(std::sync::Arc::as_ptr(shadow) as usize);
    }
    for (shadow, _, _) in picked_written {
        written.push(std::sync::Arc::as_ptr(shadow) as usize);
    }
    for run in runs {
        let def = run.deferred();
        if let Some((_, cb)) = &def.coming_bundle {
            for (shadow, ..) in &cb.spans {
                read.push(std::sync::Arc::as_ptr(shadow) as usize);
            }
        }
        if let Some(s) = def.summary.as_ref()
            && s.copies_len == def.copies.len()
        {
            for (shadow, ..) in &s.spans {
                read.push(std::sync::Arc::as_ptr(shadow) as usize);
            }
            written.extend_from_slice(&s.gpu_writes);
            for &(ptr, ..) in &s.gpu_write_ranges {
                written.push(ptr);
            }
        } else {
            for step in &def.copies {
                match step {
                    Step::Refresh(shadow, ..) => {
                        read.push(std::sync::Arc::as_ptr(shadow) as usize);
                    }
                    Step::GpuWrite(shadow, ..) | Step::GpuWriteResident(shadow, ..) => {
                        written.push(std::sync::Arc::as_ptr(shadow) as usize);
                    }
                    _ => {}
                }
            }
        }
    }
    written.sort_unstable();
    written.dedup();
    read.sort_unstable();
    read.dedup();
    (written, read)
}

/// Bitmask of legacy `D3D12_RESOURCE_STATES` valid on a `D3D12_COMMAND_LIST_TYPE_COMPUTE`
/// command list (`UNORDERED_ACCESS | NON_PIXEL_SHADER_RESOURCE | COPY_DEST | COPY_SOURCE`).
pub(crate) const COMPUTE_STATE_MASK: u32 = 0x8 | 0x40 | 0x400 | 0x800;

/// Clamps a legacy `D3D12_RESOURCE_STATES` bitmask to states legal on a
/// `D3D12_COMMAND_LIST_TYPE_COMPUTE` command list (`0xC0 -> 0x40`, `0x0 -> 0x0`).
#[inline]
pub(crate) fn compute_legal_state(state: u32) -> u32 {
    state & COMPUTE_STATE_MASK
}

/// Whether real host Async Compute (`D3D12_COMMAND_LIST_TYPE_COMPUTE`,
/// `VICTORY_ASYNC_COMPUTE`, opt-in `=1` while multi-scene stability is verified)
/// is enabled and backed by a live host compute queue.
#[inline]
pub(crate) fn async_compute_enabled() -> bool {
    crate::asked_for!("VICTORY_ASYNC_COMPUTE")
        && host().is_some_and(|h| h.compute_queue.is_some() && h.compute_fence.is_some())
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
const RETIRED_SHARDS: usize = 16;
static RETIRED: [Mutex<std::collections::VecDeque<(u64, Retired)>>; RETIRED_SHARDS] =
    [const { Mutex::new(std::collections::VecDeque::new()) }; RETIRED_SHARDS];

fn retired_shard() -> &'static Mutex<std::collections::VecDeque<(u64, Retired)>> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    thread_local! {
        static INDEX: usize = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) & (RETIRED_SHARDS - 1);
    }
    &RETIRED[INDEX.with(|&i| i)]
}
/// Submissions started and finished (waited for).
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A retired object, dropped on whatever thread finishes the submission.
#[allow(dead_code)]
enum Retired {
    Any(Box<dyn std::any::Any>),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    Resource(ID3D12Resource),
}
// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

/// Milliseconds since the first call.
pub(crate) fn now_ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// [`now_ms`] to the system's tick (16 ms): a few nanoseconds, where the
/// performance counter's are 25. For what is noted tens of thousands of
/// times a frame and read in tenths of a second.
pub(crate) fn coarse_ms() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    // The same beginning as `now_ms`.
    static BEGAN: OnceLock<u64> = OnceLock::new();
    // SAFETY: a plain query.
    let now = unsafe { GetTickCount64() };
    now.saturating_sub(*BEGAN.get_or_init(|| now.saturating_sub(now_ms())))
}

/// This moment, for telling later how long ago it was ([`long_ago`]): the
/// frames begun so far (high half, `crate::frame::current`) and tenths of a
/// second since the start. Host copies of title memory, staging buffers and
/// host textures note when they were last used with it.
pub(crate) fn moment() -> u64 {
    (crate::frame::current() << 32) | ((coarse_ms() / 100) & 0xffff_ffff)
}

/// Whether `moment` lies at least `ms` milliseconds and `frames` frames
/// back. Both: at seconds per frame, what every frame uses is not touched
/// for seconds, and at many frames per second not for many frames. (A title
/// that never waits for frames has no frame count: nothing is then idle.)
pub(crate) fn long_ago(moment: u64, ms: u64, frames: u64) -> bool {
    let now = self::moment();
    let tenths = (now & 0xffff_ffff).saturating_sub(moment & 0xffff_ffff);
    (now >> 32).saturating_sub(moment >> 32) >= frames && tenths * 100 >= ms
}

/// For tests (the memory bench, `membench`): the free physical RAM that
/// [`available_physical_ram`] and the pressure of [`crate::residency`] tell,
/// plus one; 0 (the default): the system's. What is kept by free RAM
/// (`ram_idle_ms`) is looked at with it.
#[cfg(test)]
pub(crate) static FREE_RAM_SAID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Available physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
pub(crate) fn available_physical_ram() -> Option<u64> {
    #[cfg(test)]
    if let Some(said) = FREE_RAM_SAID.load(Ordering::Relaxed).checked_sub(1) {
        return Some(said);
    }
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some(m.ullAvailPhys)
}

/// How long host copies of textures the title fills must have been idle to
/// be let go, in milliseconds, and how many bytes of them go at most (the
/// longest idle first): none but those of ten minutes while what is in use
/// of the card (`used`: without what our own blocks have free, with what is
/// kept free for others) is under 88 % of its budget, else enough to come
/// down to 85 %. `VICTORY_TEXTURE_KEEP=0`: [`vram_idle_ms`]' older rule,
/// all that are idle; `=1`: that rule with its two longer times.
///
/// (By those times everything idle for 2.5 s went from 75 % of the budget
/// on: 61,000 of them in the first 300 s of session play-1125-0203, at 78 to
/// 80 %, of which 13,000 were made and uploaded again.)
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn vram_keep(budget: u64, used: u64) -> (u64, u64) {
    vram_keep_below(budget, used, budget / 100 * 90)
}

/// [`vram_keep`] around the texture queue's line `line` (`crate::resource::room_line`)
/// instead of 90 % of the budget: none go while `used` is 2 % of the budget
/// under it or more, those idle 5 s go down to 5 % under it while it is
/// under 5 % over it, those idle 1.5 s above that. (At a line of 90 %: 88,
/// 85 and 95 %, as [`vram_keep`] was.)
pub(crate) use buffers::{VramZone, current_vram_zone, vram_zone, vram_zone_step};

pub(crate) fn vram_keep_below(budget: u64, used: u64, line: u64) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    const IDLE_MS: u64 = 5_000;
    const SHORT_MS: u64 = 1_500;
    if budget == 0 {
        return (IDLE_MS, u64::MAX);
    }
    let step = budget / 100;
    let aim = line.saturating_sub(5 * step);
    let zone = vram_zone_step(current_vram_zone(), budget, used);
    if zone == VramZone::Green && used < line {
        (KEPT_MS, u64::MAX)
    } else if zone == VramZone::Red || used >= line + 5 * step {
        (SHORT_MS, used.saturating_sub(aim))
    } else {
        (IDLE_MS, used.saturating_sub(aim))
    }
}

/// Effective idle timeout (in milliseconds) for VRAM-backed host textures,
/// scaled down under VRAM pressure. Never returns less than 1,000 ms so
/// handles not yet recorded into a list or slot remain protected.
///
/// With room on the card nothing has to go: in session play-1125-0127 88,000
/// of them (31 GB) went after 5 s with 7 GB of the card free, and 24,700
/// (12 GB) had to be made and uploaded again.
/// `VICTORY_TEXTURE_KEEP=0`: 5 s there too, as before.
pub(crate) fn vram_idle_ms(video_memory: Option<[u64; 4]>) -> u64 {
    static KEEP: OnceLock<bool> = OnceLock::new();
    let keep = *KEEP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_KEEP").is_none_or(|v| v != "0"));
    vram_idle_for(video_memory, keep)
}

fn vram_idle_for(video_memory: Option<[u64; 4]>, keep: bool) -> u64 {
    const KEPT_MS: u64 = 600_000;
    const LONG_MS: u64 = 30_000;
    const NORMAL_MS: u64 = 5_000;
    const MODERATE_MS: u64 = 2_500;
    const HIGH_MS: u64 = 1_000;
    let Some([budget, used, ..]) = video_memory else {
        return NORMAL_MS;
    };
    if budget == 0 {
        return NORMAL_MS;
    }
    let used_pct = (u128::from(used) * 100) / u128::from(budget);
    if used_pct >= 85 {
        HIGH_MS
    } else if used_pct >= 75 {
        MODERATE_MS
    } else if !keep {
        NORMAL_MS
    } else if used_pct >= 68 {
        LONG_MS
    } else {
        KEPT_MS
    }
}

/// Whether new memory is made resident, and waited for, before anything can
/// name it (on by default; `VICTORY_WAIT_RESIDENT=0`: as before). A heap or
/// resource of the default kind is resident once it is made, but its
/// mapping into the card's address space is work of the system's that runs
/// later: only lists sent after it wait for it. Lists sent before run on,
/// and read our descriptor heaps as they are: a slot that shows a texture
/// in a new block is a page fault for them until the block is mapped. The
/// device losses of the night of 2026-11-25 were that (run n08: the fault
/// lay in a texture made in the same tenth of a second, in a new block).
fn wait_resident() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAIT_RESIDENT").is_none_or(|v| v != "0"))
}

/// Whether plain buffers are waited for as well ([`wait_resident`]).
/// `VICTORY_WAIT_RESIDENT=textures` waits for texture blocks and textures
/// only: the device losses above lay in texture blocks, and the waits for
/// buffers are most of them (an RTX 4090 run: 59,000 waits, 18.1 s, the
/// longest 1.2 s; on an RTX 3080, 212,000 waits, 60.8 s, Belobug issue #346).
fn wait_resident_buffers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_WAIT_RESIDENT").is_none_or(|v| v != "0" && v != "textures")
        } else {
            // Production defaults to `textures` (wait for texture blocks only;
            // plain buffers stay non-blocking unless explicitly set to `1`/`all`).
            std::env::var_os("VICTORY_WAIT_RESIDENT").is_some_and(|v| v == "1" || v == "all")
        }
    })
}

/// The flag memory is made with that [`resident`] waits for.
pub(crate) fn not_resident() -> D3D12_HEAP_FLAGS {
    if wait_resident() { D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT } else { D3D12_HEAP_FLAG_NONE }
}

/// [`not_resident`], [`resident`] and [`mapped`] for a plain buffer
/// ([`wait_resident_buffers`]).
fn buffer_not_resident() -> D3D12_HEAP_FLAGS {
    if wait_resident_buffers() { not_resident() } else { D3D12_HEAP_FLAG_NONE }
}

fn buffer_resident(device: &ID3D12Device, object: &impl Interface) -> windows::core::Result<()> {
    if wait_resident_buffers() { resident(device, object) } else { Ok(()) }
}

fn buffer_mapped(device: &ID3D12Device) -> windows::core::Result<()> {
    if wait_resident_buffers() { mapped(device) } else { Ok(()) }
}

/// How much new memory is made without zeros (`VICTORY_NOT_ZEROED`, default
/// 0: all of it zeroed). 1: texture blocks and committed textures the title
/// fills, whose every texel is uploaded before anything reads it. 2: render
/// targets and depth buffers too, which the title clears before use. Never
/// unordered-access textures or buffers. The system zeroes memory it hands
/// to a process unless it was that process's own before; in a play
/// run of 2026-11-27 making new memory resident took 2.4 s of the first
/// world frame (29k calls, 23.9 s over the run).
fn zero_level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_NOT_ZEROED").ok().and_then(|v| v.parse().ok()).unwrap_or(0))
}

/// [`not_resident`], plus not zeroed for memory of `level` (see
/// [`zero_level`]: 1 title-filled textures and their blocks, 2 targets and
/// depth).
pub(crate) fn fresh(level: u8) -> D3D12_HEAP_FLAGS {
    if level != 0 && zero_level() >= level {
        not_resident() | D3D12_HEAP_FLAG_CREATE_NOT_ZEROED
    } else {
        not_resident()
    }
}

/// A queue of its own that new memory is waited for with ([`mapped`]).
struct Aside {
    queue: ID3D12CommandQueue,
    list: ID3D12CommandList,
    fence: ID3D12Fence,
    event: windows::Win32::Foundation::HANDLE,
    value: u64,
    _keep: (ID3D12CommandAllocator, [ID3D12Resource; 2]),
}
// SAFETY: D3D12 objects are free-threaded, the event is waited on by one
// thread at a time (the lock).
unsafe impl Send for Aside {}

static ASIDE: Mutex<Option<Aside>> = Mutex::new(None);

/// Lazily initializes the shared NORMAL-priority `COPY` queue used by [`mapped`]
/// and [`with_copy_queue_sync`].
///
/// # Safety
/// Caller holds `ASIDE` lock; `device` is a live D3D12 device.
unsafe fn ensure_aside<'a>(
    device: &ID3D12Device,
    aside: &'a mut Option<Aside>,
) -> windows::core::Result<&'a mut Aside> {
    use windows::Win32::System::Threading::CreateEventW;
    if aside.is_none() {
        let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| -> windows::core::Result<ID3D12Resource> {
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain 256-byte scratch buffer creation on `device`.
            unsafe {
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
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
                    state,
                    None,
                    &mut made,
                )?;
            }
            made.ok_or_else(windows::core::Error::empty)
        };
        let from = buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let to = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST)?;
        // SAFETY: plain NORMAL-priority COPY queue, allocator, list, fence, and Win32 event.
        // NORMAL priority avoids NVIDIA GR/DXR context-switch preemption timeouts (Xid 109 / 0x887A0005).
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                ..Default::default()
            })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            name(&list, || "victory aside mapped copy".into());
            list.CopyBufferRegion(&to, 0, &from, 0, 16);
            list.Close()?;
            *aside = Some(Aside {
                queue,
                list: list.cast()?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                event: CreateEventW(None, false, false, None)?,
                value: 0,
                _keep: (allocator, [from, to]),
            });
        }
    }
    Ok(aside.as_mut().expect("aside initialized"))
}

/// Waits on Win32 event `event` in `10_000 ms` intervals instead of bare
/// `INFINITE`. Normal waits (< 10 s) complete in one kernel call with zero
/// overhead; stalls >= 10 s log `tracing::warn!` with `stage`, elapsed seconds,
/// and `GetDeviceRemovedReason()`, then continue waiting without aborting.
///
/// # Safety
/// `event` must be a valid, live Win32 event handle for the duration of the wait.
pub(crate) unsafe fn wait_event_watchdog(
    device: Option<&ID3D12Device>,
    event: HANDLE,
    stage: &str,
) -> windows::Win32::Foundation::WAIT_EVENT {
    use windows::Win32::Foundation::WAIT_TIMEOUT;
    const POLL_MS: u32 = 10_000;
    let started = std::time::Instant::now();
    loop {
        // SAFETY: caller guarantees `event` is a valid live handle.
        let status = unsafe { WaitForSingleObject(event, POLL_MS) };
        if status != WAIT_TIMEOUT {
            return status;
        }
        let waited_s = started.elapsed().as_secs();
        let removed = device.map(|d| {
            // SAFETY: plain device-removed status query.
            unsafe { d.GetDeviceRemovedReason() }
        });
        tracing::warn!(
            stage,
            waited_s,
            device_removed = ?removed,
            "GPU fence wait exceeded 10s (still waiting)"
        );
    }
}

/// Waits on Win32 event `event` associated with `fence >= target` in `10_000 ms`
/// intervals instead of bare `INFINITE`. Normal waits (< 10 s) complete in one
/// kernel call with zero overhead; stalls >= 10 s log `tracing::warn!` with
/// `stage`, `waited_s`, `completed`, `target`, and `device_removed` (hex), then
/// continue waiting without aborting.
///
/// # Safety
/// `event` must be a valid, live Win32 event handle for the duration of the wait.
pub(crate) unsafe fn wait_fence_watchdog(
    device: Option<&ID3D12Device>,
    fence: &ID3D12Fence,
    target: u64,
    event: HANDLE,
    stage: &str,
) -> windows::Win32::Foundation::WAIT_EVENT {
    use windows::Win32::Foundation::WAIT_TIMEOUT;
    const POLL_MS: u32 = 10_000;
    let started = std::time::Instant::now();
    loop {
        // SAFETY: caller guarantees `event` is a valid live handle.
        let status = unsafe { WaitForSingleObject(event, POLL_MS) };
        if status != WAIT_TIMEOUT {
            return status;
        }
        let waited_s = started.elapsed().as_secs();
        // SAFETY: plain D3D12 fence completion query.
        let completed = unsafe { fence.GetCompletedValue() };
        let removed_hr = device.map_or(0i32, |d| {
            // SAFETY: plain device-removed status query.
            unsafe { d.GetDeviceRemovedReason() }.err().map_or(0, |e| e.code().0)
        });
        tracing::warn!(
            stage,
            waited_s,
            completed,
            target,
            device_removed = format_args!("{:#010x}", removed_hr as u32),
            "GPU fence wait exceeded 10s (still waiting)"
        );
    }
}

/// Failure reason returned by [`wait_fence_checked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FenceWaitError {
    DeviceRemoved,
    SetEventFailed(i32),
    WaitFailed(u32),
    Incomplete { completed: u64, target: u64 },
}

/// Pure verdict helper for [`wait_fence_checked`], separated for unit testing.
#[inline]
pub(crate) fn evaluate_fence_wait(status: u32, completed: u64, target: u64) -> Result<(), FenceWaitError> {
    if completed == u64::MAX {
        return Err(FenceWaitError::DeviceRemoved);
    }
    if status != windows::Win32::Foundation::WAIT_OBJECT_0.0 {
        return Err(FenceWaitError::WaitFailed(status));
    }
    if !flight::fence_reached(completed, target) {
        return Err(FenceWaitError::Incomplete { completed, target });
    }
    Ok(())
}

/// Waits for `fence >= target` using `event` in `10_000 ms` intervals, verifying
/// `GetCompletedValue() != u64::MAX`, `SetEventOnCompletion`, `WAIT_OBJECT_0`,
/// and `fence_reached(completed, target)` so device removal or `WAIT_FAILED`
/// can never silently proceed with incomplete GPU work.
///
/// # Safety
/// `event` must be a valid, live Win32 event handle for the duration of the wait.
pub(crate) unsafe fn wait_fence_checked(
    device: Option<&ID3D12Device>,
    fence: &ID3D12Fence,
    target: u64,
    event: HANDLE,
    stage: &str,
) -> Result<(), FenceWaitError> {
    // SAFETY: plain D3D12 fence query.
    let done = unsafe { fence.GetCompletedValue() };
    if done == u64::MAX {
        return Err(FenceWaitError::DeviceRemoved);
    }
    if flight::fence_reached(done, target) {
        return Ok(());
    }
    // SAFETY: live fence and valid event handle.
    if let Err(e) = unsafe { fence.SetEventOnCompletion(target, event) } {
        return Err(FenceWaitError::SetEventFailed(e.code().0));
    }
    // SAFETY: valid event handle.
    let status = unsafe { wait_fence_watchdog(device, fence, target, event, stage) };
    // SAFETY: plain D3D12 fence query.
    let completed = unsafe { fence.GetCompletedValue() };
    evaluate_fence_wait(status.0, completed, target)
}

/// Lock-free GPU status snapshot for `victory-hang-watch`:
/// `(device_removed_hr, direct_fence_completed, compute_fence_completed, compute_fence_sent)`.
pub(crate) fn hang_watch_gpu_snapshot() -> (i32, u64, u64, u64) {
    let Some(h) = host() else {
        return (0, 0, 0, 0);
    };
    // SAFETY: plain lock-free D3D12 status and fence completion queries on the live host device.
    unsafe {
        let removed_hr = h.device.GetDeviceRemovedReason().err().map_or(0, |e| e.code().0);
        let direct_done = h.fence.GetCompletedValue();
        let compute_done = h.compute_fence.as_ref().map_or(0, |cf| cf.GetCompletedValue());
        let compute_sent = h.compute_sent.load(Ordering::Relaxed);
        (removed_hr, direct_done, compute_done, compute_sent)
    }
}

/// Runs one 16-byte fence-flushing copy on the `ASIDE` NORMAL-priority `COPY`
/// queue to ensure prior page-table updates are visible on the GPU.
fn flush_aside(device: &ID3D12Device, aside: &mut Option<Aside>) -> windows::core::Result<()> {
    // SAFETY: caller holds `ASIDE` lock; objects live inside `Aside`.
    unsafe {
        let a = ensure_aside(device, aside)?;
        #[cfg(feature = "diagnostics")]
        wbi::check_removed_quiet(device, "mapped_before");
        a.queue.ExecuteCommandLists(&[Some(a.list.clone())]);
        a.value += 1;
        a.queue.Signal(&a.fence, a.value)?;
        wait_fence_checked(Some(device), &a.fence, a.value, a.event, "flush_aside")
            .map_err(|_| windows::core::Error::from_hresult(windows::core::HRESULT(0x887A_0005u32 as i32)))?;
        #[cfg(feature = "diagnostics")]
        wbi::check_removed_quiet(device, "mapped_after");
    }
    Ok(())
}

/// New memory of the card is mapped into its address space when this
/// returns: a copy of a few bytes is sent to a NORMAL-priority Copy queue of
/// ours after the memory was made, which the system starts only when all
/// mappings asked for so far are done, and waited for. (`MakeResident` came
/// back before that: run n11 was lost as n08 was with it alone.) Concurrent
/// callers arriving while a flush is in progress coalesce into a single
/// follow-up flush (strictly starting after every coalesced caller created
/// its resource), eliminating multi-thread Copy-queue convoys (from
/// dakisback2/VIctory-Nvidia-Linux 6b440b8 & f2617c2).
pub(crate) fn mapped(device: &ID3D12Device) -> windows::core::Result<()> {
    struct BatchState {
        next_ticket: u64,
        completed_ticket: u64,
        flushing: bool,
    }
    struct FlushGuard<'a> {
        batch: &'a (Mutex<BatchState>, std::sync::Condvar),
        completed: Option<u64>,
    }
    impl Drop for FlushGuard<'_> {
        fn drop(&mut self) {
            let mut st = self.batch.0.lock().unwrap_or_else(|e| e.into_inner());
            st.flushing = false;
            if let Some(ticket) = self.completed {
                st.completed_ticket = st.completed_ticket.max(ticket);
            }
            self.batch.1.notify_all();
        }
    }
    static BATCH: (Mutex<BatchState>, std::sync::Condvar) = (
        Mutex::new(BatchState {
            next_ticket: 0,
            completed_ticket: 0,
            flushing: false,
        }),
        std::sync::Condvar::new(),
    );
    if !wait_resident() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let my_ticket = {
        let mut st = BATCH.0.lock().unwrap_or_else(|e| e.into_inner());
        st.next_ticket += 1;
        st.next_ticket
    };
    let mut did_flush = false;
    loop {
        let batch_ticket = {
            let mut st = BATCH.0.lock().unwrap_or_else(|e| e.into_inner());
            if st.completed_ticket >= my_ticket {
                break;
            }
            if st.flushing {
                drop(BATCH.1.wait(st).unwrap_or_else(|e| e.into_inner()));
                continue;
            }
            st.flushing = true;
            st.next_ticket
        };
        let mut guard = FlushGuard {
            batch: &BATCH,
            completed: None,
        };
        let res = {
            let mut aside = ASIDE.lock().unwrap_or_else(|e| e.into_inner());
            flush_aside(device, &mut aside)
        };
        if res.is_ok() {
            guard.completed = Some(batch_ticket);
        }
        drop(guard);
        res?;
        did_flush = true;
        break;
    }
    if did_flush {
        let us = started.elapsed().as_micros() as u64;
        MAPPED[0].fetch_add(1, Ordering::Relaxed);
        MAPPED[1].fetch_add(us, Ordering::Relaxed);
        MAPPED[2].fetch_max(us, Ordering::Relaxed);
        let n = MAPPED[0].load(Ordering::Relaxed);
        if n == 1 || n.is_multiple_of(200) {
            tracing::info!(
                "new card memory waited for until it is mapped (VICTORY_WAIT_RESIDENT=0: not), since the start: {n} times, {:.1} ms, the longest {:.1} ms",
                MAPPED[1].load(Ordering::Relaxed) as f64 / 1000.0,
                MAPPED[2].load(Ordering::Relaxed) as f64 / 1000.0
            );
        }
    }
    Ok(())
}

/// Times, microseconds and the longest of [`mapped`].
static MAPPED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// New memory (made with [`not_resident`]) is resident when this returns.
pub(crate) fn resident(device: &ID3D12Device, object: &impl Interface) -> windows::core::Result<()> {
    if !wait_resident() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let object: ID3D12Pageable = object.cast()?;
    #[cfg(feature = "diagnostics")]
    let res_tag = if wbi_trace_on() {
        if let Ok(r) = object.cast::<ID3D12Resource>() {
            // SAFETY: live resource descriptor query.
            let d = unsafe { r.GetDesc() };
            if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                format!("buf={} fl={:#x}", d.Width, d.Flags.0)
            } else {
                format!("tex={}x{}x{} f={}", d.Width, d.Height, d.DepthOrArraySize, d.Format.0)
            }
        } else if let Ok(h) = object.cast::<ID3D12Heap>() {
            // SAFETY: live heap descriptor query.
            let d = unsafe { h.GetDesc() };
            format!("heap={} ty={}", d.SizeInBytes, d.Properties.Type.0)
        } else {
            "pageable".to_owned()
        }
    } else {
        String::new()
    };
    #[cfg(feature = "diagnostics")]
    wbi::probe_detail(device, "make_resident_before", || res_tag.clone());
    // SAFETY: a live heap or resource of the device's.
    let made = unsafe { device.MakeResident(&[Some(object)]) };
    #[cfg(feature = "diagnostics")]
    wbi::probe_detail(device, "make_resident_after", || format!("{res_tag} ok={}", made.is_ok()));
    let us = started.elapsed().as_micros() as u64;
    RESIDENT[0].fetch_add(1, Ordering::Relaxed);
    RESIDENT[1].fetch_add(us, Ordering::Relaxed);
    RESIDENT[2].fetch_max(us, Ordering::Relaxed);
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = RESIDENT[0].load(Ordering::Relaxed);
    if n >= 1000 * (SAID.load(Ordering::Relaxed) + 1) {
        SAID.store(n / 1000, Ordering::Relaxed);
        tracing::info!(
            "new memory waited for (VICTORY_WAIT_RESIDENT=0: not), since the start: {n} times, {:.1} ms, the longest {:.1} ms",
            RESIDENT[1].load(Ordering::Relaxed) as f64 / 1000.0,
            RESIDENT[2].load(Ordering::Relaxed) as f64 / 1000.0
        );
    }
    made
}

/// New memory (made with [`not_resident`]) is resident when this returns,
/// and mapped too with `map`.
pub(crate) fn resident_soon(device: &ID3D12Device, object: &impl Interface, map: bool) -> windows::core::Result<()> {
    if !wait_resident() {
        return Ok(());
    }
    resident(device, object)?;
    if map { mapped(device) } else { Ok(()) }
}

/// Times, microseconds and the longest of [`resident`].
static RESIDENT: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Host-RAM pressure zone driven by both process `committed` bytes and system
/// available physical RAM (`M5`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MemoryZone {
    Green,
    Yellow,
    Red,
}

/// Process private committed bytes (`PagefileUsage`, matching `memory_now`).
pub(crate) fn process_committed_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process handle and correctly sized `PROCESS_MEMORY_COUNTERS`.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    ok.then_some(c.PagefileUsage as u64)
}

/// Pure dual-metric watermark classifier (`M5`):
/// - On > 32 GiB hosts (`!limited_ram`) with `>= 12 GiB` free physical RAM:
///   `(Green, 300_000 ms)` (preserves long cache retention on high-RAM hosts).
/// - On `<= 32 GiB` hosts (`limited_ram`) or under `< 12 GiB` free RAM:
///   - **Green** (`committed < 28.5 GiB` and `avail_phys >= 4.0 GiB`): `8,000 ms`.
///   - **Yellow** (`committed in [28.5, 30.0) GiB` or `avail_phys in [2.5, 4.0) GiB`):
///     linear interpolation from `5,000 ms` down to `2,000 ms`.
///   - **Red** (`limited_ram && committed >= 30.0 GiB` or `avail_phys < 2.5 GiB`):
///     `1,500 ms` + incremental LRU eviction of cold `LOOSE` windows (`<= 256 MiB`/sweep).
///
/// Calibrated on 32 GiB live runs with `M1-v2` sparse dedicated files (`opt50`–`opt52`):
/// normal 360-deg rotation working sets reach `27.6–28.3 GiB` `PagefileUsage` while
/// `avail_phys` remains `~14.7 GiB` (`16.9 / 31.6 GiB` physical RAM used). Placing
/// `GREEN_COMMIT` at `28.5 GiB` and `RED_COMMIT` at `30.0 GiB` keeps steady-state and
/// camera-orbit bursts out of `500 ms` Red-zone `LOOSE_CHANGED` eviction thrash while
/// preserving full physical-RAM (`4.0 / 2.5 GiB`) and commit-cliff protection.
pub(crate) fn ram_watermark_for(
    avail_phys: Option<u64>,
    committed: Option<u64>,
    limited_ram: bool,
) -> (MemoryZone, u64) {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    const KEPT_MS: u64 = 300_000;
    const GREEN_MS: u64 = 8_000;
    const YELLOW_START_MS: u64 = 5_000;
    const YELLOW_END_MS: u64 = 2_000;
    const RED_MS: u64 = 1_500;
    const GREEN_COMMIT: u64 = 28 * GIB + 512 * MIB; // 28.5 GiB
    const RED_COMMIT: u64 = 30 * GIB; // 30.0 GiB
    const GREEN_AVAIL: u64 = 4 * GIB; // 4.0 GiB
    const RED_AVAIL: u64 = 2 * GIB + 512 * MIB; // 2.5 GiB

    if !limited_ram && avail_phys.is_some_and(|avail| avail >= 12 * GIB) {
        return (MemoryZone::Green, KEPT_MS);
    }
    let t_commit = if limited_ram {
        match committed {
            Some(c) if c >= RED_COMMIT => 1.0,
            Some(c) if c >= GREEN_COMMIT => (c - GREEN_COMMIT) as f64 / (RED_COMMIT - GREEN_COMMIT) as f64,
            _ => 0.0,
        }
    } else {
        0.0
    };
    let t_avail = match avail_phys {
        Some(a) if a < RED_AVAIL => 1.0,
        Some(a) if a < GREEN_AVAIL => (GREEN_AVAIL - a) as f64 / (GREEN_AVAIL - RED_AVAIL) as f64,
        _ => 0.0,
    };
    let t = t_commit.max(t_avail);
    if t <= 0.0 {
        (MemoryZone::Green, GREEN_MS)
    } else if t >= 1.0 {
        (MemoryZone::Red, RED_MS)
    } else {
        let span = (YELLOW_START_MS - YELLOW_END_MS) as f64;
        let ms = YELLOW_START_MS.saturating_sub((span * t).round() as u64).max(YELLOW_END_MS);
        (MemoryZone::Yellow, ms)
    }
}

/// Current host-RAM watermark zone and effective idle timeout (milliseconds).
pub(crate) fn ram_watermark() -> (MemoryZone, u64) {
    let avail = available_physical_ram();
    let effective = match (avail, crate::residency::headroom()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    ram_watermark_for(effective, process_committed_bytes(), crate::residency::limited_host_ram())
}

/// Effective idle timeout (in milliseconds) for system-RAM caches (staging
/// buffers, loose shadows, and the mapped pipeline library), scaled smoothly
/// by both free physical RAM and process committed bytes (`M5`).
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    let effective = match (avail_phys, crate::residency::headroom()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    ram_watermark_for(effective, process_committed_bytes(), crate::residency::limited_host_ram()).1
}

#[cfg(test)]
fn ram_idle_for(avail_phys: Option<u64>, keep: bool) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const KEPT_MS: u64 = 300_000;
    if keep && avail_phys.is_some_and(|avail| avail >= 12 * GIB) {
        return KEPT_MS;
    }
    const NORMAL_MS: u64 = 10_000;
    const MODERATE_MS: u64 = 5_000;
    const HIGH_MS: u64 = 2_000;
    let Some(avail) = avail_phys else {
        return NORMAL_MS;
    };
    if avail < 2 * GIB {
        HIGH_MS
    } else if avail < 4 * GIB {
        MODERATE_MS
    } else {
        NORMAL_MS
    }
}

/// How many references are held on a host object (its COM count): ours
/// all, since the host's views and commands hold none. A buffer or texture
/// with one is held by its owner alone: no descriptor slot keeps it
/// (`HostHeap::kept`) and no list (`HostList::keep`).
pub(crate) fn references(object: &impl Interface) -> u32 {
    type Method = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let raw = object.as_raw();
    // SAFETY: a live COM object, whose first three methods are those of
    // `IUnknown` (query, add a reference, release one); the pair leaves the
    // count as it was, and the release returns it. The first is not called.
    unsafe {
        let methods = *raw.cast::<*const [Method; 3]>();
        ((*methods)[1])(raw);
        ((*methods)[2])(raw)
    }
}

/// Pressure-only retirement of idle host lists and oversized fetch buffers.
/// A process-wide opt-out for matched measurements and compatibility diagnosis.
fn idle_reclaim() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_IDLE_RECLAIM").is_none_or(|v| v != "0"))
}

/// Triggers [`sweep`] asynchronously on a persistent background thread
/// (`victory-sweep`) so the once-per-second idle/residency sweep never blocks
/// `victory-submit` or creates frame-time spikes.
fn trigger_sweep() {
    static PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static WAKE: OnceLock<Option<std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>>> = OnceLock::new();
    let gate = WAKE.get_or_init(|| {
        let pair = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let worker = pair.clone();
        std::thread::Builder::new()
            .name("victory-sweep".into())
            .spawn(move || {
                crate::cores::keep_off_the_frames_cores("victory-sweep");
                loop {
                    {
                        let mut go = worker.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !*go {
                            go = worker.1.wait(go).unwrap_or_else(|e| e.into_inner());
                        }
                        *go = false;
                    }
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(sweep));
                    PENDING.store(false, Ordering::Release);
                }
            })
            .ok()
            .map(|_| pair)
    });
    match gate {
        Some(pair) => {
            if !PENDING.swap(true, Ordering::AcqRel) {
                *pair.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                pair.1.notify_one();
            }
        }
        None => sweep(),
    }
}

/// Once a second, before a submission starts: lets go of what nothing
/// names any more (copies of windows of title memory, staging buffers,
/// host copies of textures the title fills).
fn sweep() {
    // The in-place probe and census, if asked for (`VICTORY_INPLACE_PROBE`).
    crate::inplace::tick();
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static LAST_SOFT_TRIM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    let (zone, _) = ram_watermark();
    let urgent = crate::residency::critical_commit() || !crate::resource::room_lately();
    let cadence_ms = if zone == MemoryZone::Red && urgent { 750 } else { 2_000 };
    if now < last + cadence_ms
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::residency::refresh();
    let (zone, _) = ram_watermark();
    let urgent = crate::residency::critical_commit() || !crate::resource::room_lately();
    let soft_trim_due = if urgent {
        true
    } else if crate::residency::pressured() || zone != MemoryZone::Green {
        let prev = LAST_SOFT_TRIM.load(Ordering::Relaxed);
        now >= prev.saturating_add(4_000)
            && LAST_SOFT_TRIM
                .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    } else {
        false
    };
    if soft_trim_due {
        if idle_reclaim() {
            crate::list::trim_idle(now);
        }
        trim_spare_uploads();
        trim_spare_chunks();
        crate::texback::trim_read_backs();
        send::trim();
    }
    uav_pool::sweep_uav_spare();
    let video = host().and_then(|h| h.video_memory_fresh());
    crate::pool::room(video);
    memory_now(video);
    crate::pipeline::trim_library();
    crate::pipeline::evict_idle_psos();
    crate::shadow::let_go_idle();
    crate::texture::let_go_idle();
    crate::resource::let_go_idle();
}

/// `VICTORY_MEMORY_OWNER_STATS=1` samples renderer ownership alongside the process totals.
/// The sampling reads CPU-side bookkeeping only.
pub(crate) fn owner_stats_on() -> bool {
    crate::asked_for!("VICTORY_MEMORY_OWNER_STATS")
}

/// Once a second at info: the process's committed memory and the card's
/// memory in use (for the scene-change benchmark's table): whether they
/// climb at scene changes, where residency waits pile up.
fn memory_now(video: Option<[u64; 4]>) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    let [budget, used, _, shared] = video.unwrap_or_default();
    tracing::info!(
        "memory now: committed {} MB, the card's own {} MB in use of a budget of {} MB, the PC's shared with the card {} MB in use",
        c.PagefileUsage >> 20,
        used >> 20,
        budget >> 20,
        shared >> 20
    );
    if owner_stats_on() && let Some(info) = crate::ahead::system_performance() {
        let mib = |pages: usize| (pages as u64).saturating_mul(info.PageSize as u64) >> 20;
        tracing::info!(available_mib = mib(info.PhysicalAvailable), committed_mib = mib(info.CommitTotal),
            commit_limit_mib = mib(info.CommitLimit), "whole-system memory");
    }
    if owner_stats_on() {
        // sweep serializes sampling with its once-per-second gate. Walk texture ranges only every five seconds.
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = now_ms();
        if now.saturating_sub(LAST.load(Ordering::Relaxed)) >= 5000 {
            LAST.store(now, Ordering::Relaxed);
            crate::pool::report_texture_owners();
            uav_pool::report_owners();
            report_retirement_memory();
        }
    }
}

/// The number of the newest submission begun, and of the newest of which all
/// before it have finished too.
pub(crate) fn submissions() -> (u64, u64) {
    (STARTED.load(Ordering::Acquire), FINISHED.load(Ordering::Acquire))
}

/// Drops `object` once every submission running now has finished: at once
/// if none is.
pub(crate) fn retire<T: 'static>(object: T) {
    // (Those the title made and the host has not begun get the next numbers.)
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    retired_shard()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Any(Box::new(object))));
}

/// [`retire`] for a resource.
pub(crate) fn retire_resource(object: ID3D12Resource) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    retired_shard()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Resource(object)));
}

/// Batched [`retire_resource`] under a single shard lock.
pub(crate) fn retire_resources(objects: Vec<ID3D12Resource>) {
    if objects.is_empty() {
        return;
    }
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if bury_lag() == 0 && started <= FINISHED.load(Ordering::Acquire) {
        RETIREMENTS[0].fetch_add(objects.len() as u64, Ordering::Relaxed);
        drop(objects);
        return;
    }
    RETIREMENTS[1].fetch_add(objects.len() as u64, Ordering::Relaxed);
    let mut shard = retired_shard().lock().unwrap_or_else(|e| e.into_inner());
    for object in objects {
        shard.push_back((started, Retired::Resource(object)));
    }
}

/// How many submissions later than it could (the last one that may use it
/// has finished) an object let go is dropped, and a host list that has run
/// is reset, about two frames: the device losses of the night of 2026-11-25
/// were page faults in memory nothing of ours named any more, at no command
/// in particular. Objects let go while nothing runs wait as well: lists
/// recorded and not yet sent may name them. `VICTORY_BURY_LAG=0`: not.
pub(crate) fn bury_lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        std::env::var("VICTORY_BURY_LAG").ok().and_then(|v| v.parse().ok()).unwrap_or(16)
    })
}

/// How many completed landed submissions stay in `line.landed` before their
/// host lists are recycled (default 8; Wave M2 memory trim).
fn landed_lag() -> usize {
    static LAG: OnceLock<usize> = OnceLock::new();
    *LAG.get_or_init(|| {
        std::env::var("VICTORY_LANDED_LAG")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8)
    })
}

/// Drops `done` asynchronously on a dedicated background thread (`victory-bury`)
/// so synchronous WDDM `ID3D12Resource::Release` (`D3DKMTDestroyAllocation`)
/// never stalls `victory-relay` for 7-8 ms/frame. Falls back to inline drop if
/// more than 8 batches are queued so retired memory remains strictly bounded.
fn bury_drop_async(done: Vec<(u64, Retired)>) {
    static PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static TX: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Vec<(u64, Retired)>>>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (send, recv) = std::sync::mpsc::channel::<Vec<(u64, Retired)>>();
        std::thread::Builder::new()
            .name("victory-bury".into())
            .spawn(move || {
                crate::cores::keep_off_the_frames_cores("victory-bury");
                for batch in recv {
                    drop(batch);
                    PENDING.fetch_sub(1, Ordering::Release);
                }
            })
            .ok()
            .map(move |_| Mutex::new(send))
    });
    if let Some(send) = tx
        && PENDING.load(Ordering::Acquire) < 8
    {
        PENDING.fetch_add(1, Ordering::AcqRel);
        if let Err(err) = send.lock().unwrap_or_else(|e| e.into_inner()).send(done) {
            PENDING.fetch_sub(1, Ordering::Release);
            drop(err.0);
        }
        return;
    }
    drop(done);
}

/// Hands an owned value to the background `victory-bury` thread for
/// asynchronous teardown off frame-critical threads (`victory-submit`,
/// `victory-relay`, `victory-sweep`).
pub(crate) fn drop_async<T: Send + 'static>(object: T) {
    bury_drop_async(vec![(0, Retired::Any(Box::new(object)))]);
}

/// Test-only helper that drains all currently queued `RETIRED` entries inline
/// on the calling thread so memory probes observe deterministic COM release.
#[cfg(test)]
pub(crate) fn flush_retired_for_test() {
    let mut done: Vec<(u64, Retired)> = Vec::new();
    for shard in &RETIRED {
        let mut retired = shard.lock().unwrap_or_else(|e| e.into_inner());
        done.extend(retired.drain(..));
    }
    drop(done);
}

/// Drops what waited for submissions up to `finished` ([`bury_lag`]). The
/// numbers come in order within each thread's shard.
fn bury(finished: u64) {
    uav_pool::drain_retired_uavs(finished);
    let finished = finished.saturating_sub(bury_lag());
    let timing = relay_timing().then(Instant::now);
    let mut done: Vec<(u64, Retired)> = Vec::new();
    let mut lock_time = timing.map(|_| Duration::ZERO);
    for shard in &RETIRED {
        let asked = timing.map(|_| Instant::now());
        let mut retired = shard.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(asked), Some(total)) = (asked, lock_time.as_mut()) {
            *total += asked.elapsed();
        }
        let n = retired.iter().take_while(|(at, _)| *at <= finished).count();
        if n > 0 {
            done.extend(retired.drain(..n));
        }
    }
    if done.is_empty() && timing.is_none() {
        return;
    }
    let count = done.len();
    let drained = timing.map(|_| Instant::now());
    if owner_stats_on() {
        BURIED.fetch_add(count as u64, Ordering::Relaxed);
    }
    if !done.is_empty() {
        bury_drop_async(done);
    }
    if let (Some(start), Some(lock_time), Some(drained)) = (timing, lock_time, drained) {
        let total = start.elapsed();
        if total >= Duration::from_millis(5) {
            tracing::info!(
                finished,
                objects = count,
                thread = std::thread::current().name().unwrap_or("unnamed"),
                total_us = total.as_micros() as u64,
                lock_us = lock_time.as_micros() as u64,
                drain_us = drained.duration_since(start).saturating_sub(lock_time).as_micros() as u64,
                release_us = total.saturating_sub(drained.duration_since(start)).as_micros() as u64,
                "slow retirement"
            );
        }
    }
}

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
static RETIREMENTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Of those kept, how many [`bury`] has dropped since the start: counted only
/// with `VICTORY_MEMORY_OWNER_STATS=1`, which is read once, so the difference
/// is the backlog still waiting for its submission and [`bury_lag`].
static BURIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `VICTORY_MEMORY_OWNER_STATS=1`: how many retired objects still wait for the
/// submission gate. Retired objects carry no size here (one allocation may be
/// named by several descriptor references), so this is a count, not bytes.
fn report_retirement_memory() {
    let gated = RETIREMENTS[1].load(Ordering::Relaxed).saturating_sub(BURIED.load(Ordering::Relaxed));
    tracing::info!(gated_entries = gated, lag = bury_lag(), "deferred release queue ownership");
}

/// What the layer did to the host's objects lately, newest last (sweeps
/// that let host copies go, pipeline library calls, saves and trims): said
/// once when the host device is removed ([`log_removal_context`]), with
/// what the submitting thread and the pipeline workers were doing at that
/// moment. A device the driver removes "internally" names no command, and
/// the pass that happens to notice first names only the view it was at:
/// the three such losses of runs 72, 73 and 82 each came within 5 ms of a
/// pipeline library call that no line of the log tied to them.
/// `VICTORY_TRAIL=0`: nothing is kept and nothing is said.
static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> = Mutex::new(std::collections::VecDeque::new());
/// The entries kept.
const TRAIL_MOST: usize = 96;

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]).
pub(crate) fn trail(what: impl FnOnce() -> String) {
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
static SUBMITTING: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Relaxed);
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline library's state and the calls running in it,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions (nothing of ours was running on the card)",
        1 => "preparing a submission (nothing of ours was running on the card)",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote (nothing of ours was running on the card)",
    };
    let mut text = format!(
        "the submitting thread was {phase}, of {} lists, for {:.1} ms; {}; objects let go at once {} and after a running submission {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::library_removal_note(),
        RETIREMENTS[0].load(Ordering::Relaxed),
        RETIREMENTS[1].load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let rt = crate::hwrt::check_summary();
    if !rt.is_empty() {
        let _ = write!(text, "; {rt}");
    }
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(text, "\n  {:.1} ms before, thread {thread}: {what}", ms(*at));
    }
    text
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed. The device-removed data goes first, being what names
/// the command; [`removal_context`] reads the whole mapped pipeline library
/// for lost pages, seconds for one of 900 MB. A second caller waits (up to
/// 30 s) for the first to be done: it is [`fail`] that ends the process, and
/// a thread that failed while another was still writing this ended it with
/// neither line said (memory-rt, 2026-12-01, two threads within 60 ms).
pub(crate) fn log_removal_context() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if SAID.swap(true, Ordering::AcqRel) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !DONE.load(Ordering::Acquire) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        return;
    }
    if dred_any() {
        let data = host().map(|h| h.removal_data(&[])).unwrap_or_default();
        tracing::error!("device-removed data{}", if data.is_empty() { "; none" } else { &data });
    }
    #[cfg(feature = "diagnostics")]
    if wbi_trace_on() {
        let wbi_report = wbi::report();
        if !wbi_report.is_empty() {
            tracing::error!("wbi trace: {wbi_report}");
        }
    }
    tracing::error!("when the host device went: {}", removal_context());
    DONE.store(true, Ordering::Release);
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// Never-reset cumulative microseconds of CPU submission preparation (mirrors
/// `SUBMISSION_US[0]`) for the 2 Hz in-game HUD, so 5-second log resets never
/// glitch HUD deltas.
pub(super) static HUD_CPU_SUBMIT_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Never-reset cumulative microseconds the GPU queue had nothing queued
/// (mirrors `CARD_CLOCK_US[0]`) for the 2 Hz in-game HUD.
pub(super) static HUD_CARD_IDLE_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Never-reset cumulative microseconds the GPU queue sat idle while the
/// submitting thread held the lock and worked (mirrors `CARD_CLOCK_US[1]`).
pub(super) static HUD_CARD_IDLE_BEHIND_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Never-reset cumulative nanoseconds spent in the CPU->GPU transport layer
/// (title-RAM refreshes, non-overlapping copies/fills/plane uploads, under-flight
/// staging, and GPU upload command recording) for the 2 Hz HUD.
pub(super) static HUD_XFER_UP_NS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Never-reset cumulative microseconds spent in the GPU->CPU copy-back
/// transport layer (mirrors `COPY_BACK[0]`) for the 2 Hz HUD.
pub(super) static HUD_XFER_BACK_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// Period accumulators for the card's clock, drained atomically in a single
/// snapshot under `CardClock::state` (`card_clock_line`) so cross-counter
/// ratios (`fg_present_overlap <= idle`, `behind_fg <= behind`) never tear
/// across reporting windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CardClockTotals {
    /// How long the card had nothing of ours queued (`gpu_gap_ms`).
    idle_us: u64,
    /// How much of `idle_us` elapsed while the submitting thread was working (`gpu_gap_behind_ms`).
    behind_us: u64,
    /// How long the submitting thread stood waiting for the card.
    stood_us: u64,
    /// Wall-clock microseconds strictly inside DXGI `Present()` calls (including retry).
    dxgi_present_us: u64,
    /// Exact interval overlap between GPU queue-empty stretches and verified
    /// interpolating FG `Present()` calls (`gpu_gap_fg_present_overlap_ms`).
    fg_present_overlap_us: u64,
    /// Exact interval overlap between GPU queue-empty stretches while the
    /// submitting thread worked and verified interpolating FG `Present()` calls
    /// (`gpu_gap_behind_fg_overlap_ms`).
    behind_fg_overlap_us: u64,
}

impl CardClockTotals {
    fn absorb(&mut self, other: CardClockTotals) {
        self.idle_us = self.idle_us.saturating_add(other.idle_us);
        self.behind_us = self.behind_us.saturating_add(other.behind_us);
        self.stood_us = self.stood_us.saturating_add(other.stood_us);
        self.dxgi_present_us = self.dxgi_present_us.saturating_add(other.dxgi_present_us);
        self.fg_present_overlap_us = self.fg_present_overlap_us.saturating_add(other.fg_present_overlap_us);
        self.behind_fg_overlap_us = self.behind_fg_overlap_us.saturating_add(other.behind_fg_overlap_us);
    }
}

/// Fallback accumulator used only before `CardClock` is created on the first send.
static PRE_CLOCK_TOTALS: Mutex<CardClockTotals> = Mutex::new(CardClockTotals {
    idle_us: 0,
    behind_us: 0,
    stood_us: 0,
    dxgi_present_us: 0,
    fg_present_overlap_us: 0,
    behind_fg_overlap_us: 0,
});

/// Reference to the initialized `CardClock` so `stood()` and `card_clock_line()`
/// can share the exact same single-mutex totals snapshot without needing `&Host`.
static CARD_CLOCK_REF: OnceLock<&'static CardClock> = OnceLock::new();

/// Exact overlap in microseconds between `[a_start, a_end]` and `[b_start, b_end]`:
/// `max(0, min(a_end, b_end) - max(a_start, b_start))`.
#[inline]
fn interval_overlap_us(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> u64 {
    let lo = a_start.max(b_start);
    let hi = a_end.min(b_end);
    hi.saturating_sub(lo)
}

/// A currently open GPU queue-empty stretch.
#[derive(Clone, Copy, Debug)]
struct ActiveIdleInterval {
    id: u64,
    start_instant: std::time::Instant,
    start_us: u64,
    worked_at_start: u64,
    /// Confirmed FG overlap from verified interpolating `Present()` calls that
    /// ended while this idle stretch was still open (flushed atomically when
    /// this idle stretch closes so `fg_present_overlap <= idle` always holds).
    confirmed_fg_overlap_us: u64,
    confirmed_fg_behind_overlap_us: u64,
}

/// An in-flight DXGI `Present()` window registered immediately before
/// `swap_chain.Present()` and closed immediately after `Present()` returns.
/// `CardClock::state` is NEVER held across DXGI `Present()`; exact `[start, end]`
/// timestamps are published lock-free right outside the lock (`P1-05`/`P1-06`)
/// so any number of queue-empty stretches closing during `Present()` stream
/// directly into this struct with O(1) memory, zero cap truncation, and strict
/// clamping to `[start_us, end_us]`.
#[derive(Clone, Copy, Debug, Default)]
struct InflightPresent {
    /// Streaming overlap accumulated from idle stretches that closed while
    /// this `Present()` was in flight.
    closed_fg_overlap_us: u64,
    closed_fg_behind_overlap_us: u64,
}

/// Lock-free start sample returned by [`Host::begin_present_window`] after
/// releasing `CardClock::state` and strictly before invoking DXGI `Present()`.
#[derive(Clone, Copy, Debug)]
pub(super) struct PresentWindowStart {
    start_us: u64,
    worked_at_start: u64,
}

/// Lock-free bounds of the currently active DXGI `Present()` call, loaded
/// atomically inside [`Host::card_sent`] so idle stretches closing concurrently
/// with `Present()` return are clamped strictly to `[start_us, end_us]`.
#[derive(Clone, Copy, Debug)]
struct PresentBounds {
    start_us: u64,
    worked_at_start: u64,
    end_us: Option<u64>,
    worked_at_end: Option<u64>,
}

/// Closed `Present()` measurement awaiting `present_ends()` confirmation of
/// whether FG actually interpolated frames (`present_succeeded && fg_status.is_interpolating()`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ClosedPresentWindow {
    dxgi_present_us: u64,
    closed_fg_overlap_us: u64,
    closed_fg_behind_overlap_us: u64,
    active_idle_id: Option<u64>,
    active_fg_overlap_us: u64,
    active_fg_behind_overlap_us: u64,
}

/// Pure streaming interval-intersection state machine protected by
/// `CardClock::state`.
struct CardClockState {
    sent: u64,
    next_idle_id: u64,
    active_idle: Option<ActiveIdleInterval>,
    inflight_present: Option<InflightPresent>,
    totals: CardClockTotals,
}

impl CardClockState {
    fn new() -> Self {
        Self {
            sent: 0,
            next_idle_id: 1,
            active_idle: None,
            inflight_present: None,
            totals: CardClockTotals::default(),
        }
    }

    fn on_queue_empty(&mut self, target: u64, now_instant: std::time::Instant, now_us_val: u64, worked_now: u64) -> bool {
        if self.sent == target && self.active_idle.is_none() {
            let id = self.next_idle_id;
            self.next_idle_id = self.next_idle_id.wrapping_add(1).max(1);
            self.active_idle = Some(ActiveIdleInterval {
                id,
                start_instant: now_instant,
                start_us: now_us_val,
                worked_at_start: worked_now,
                confirmed_fg_overlap_us: 0,
                confirmed_fg_behind_overlap_us: 0,
            });
            true
        } else {
            false
        }
    }

    /// Closes an active idle stretch AFTER `self.queue.Signal(&clock.fence, target)`
    /// (preserving the exact original HUD `Instant::elapsed()` boundary, `P1-07`)
    /// and streams any overlap with an in-flight `Present()` window clamped
    /// strictly to `present_bounds` (`[start_us, end_us]`).
    /// Returns `Some((idle_us, behind_us))` for the monotonic HUD atomics.
    fn finish_active_idle_after_signal(
        &mut self,
        hud_idle_us: u64,
        end_us: u64,
        worked_now: u64,
        present_bounds: Option<PresentBounds>,
    ) -> Option<(u64, u64)> {
        let active = self.active_idle.take()?;
        let eff_end_us = end_us.max(active.start_us);
        let idle_us = hud_idle_us;
        let behind_us = worked_now.saturating_sub(active.worked_at_start);
        let clamped_behind = behind_us.min(idle_us);

        // Stream overlap directly into any currently in-flight `Present()`
        // window (unlimited count of idle stretches per Present, zero cap).
        // If `Present()` has already published its lock-free `end_us`, clamp
        // strictly to `[pb.start_us, pb.end_us]` so post-Present idle/work
        // time can never bleed into FG overlap (`P1-05`/`P1-06`).
        if let (Some(p), Some(pb)) = (&mut self.inflight_present, present_bounds) {
            let p_hi = pb.end_us.map_or(eff_end_us, |pe| pe.max(pb.start_us).min(eff_end_us));
            let ov = interval_overlap_us(active.start_us, eff_end_us, pb.start_us, p_hi).min(idle_us);
            if ov > 0 {
                let w_lo = if active.start_us >= pb.start_us {
                    active.worked_at_start
                } else {
                    pb.worked_at_start
                };
                let w_hi = match (pb.end_us, pb.worked_at_end) {
                    (Some(pe), Some(we)) if pe <= eff_end_us => we.min(worked_now),
                    _ => worked_now,
                };
                let behind_ov = w_hi.saturating_sub(w_lo).min(ov).min(clamped_behind);
                p.closed_fg_overlap_us = p.closed_fg_overlap_us.saturating_add(ov);
                p.closed_fg_behind_overlap_us = p.closed_fg_behind_overlap_us.saturating_add(behind_ov);
            }
        }

        let fg_ov = active.confirmed_fg_overlap_us.min(idle_us);
        let fg_behind_ov = active
            .confirmed_fg_behind_overlap_us
            .min(clamped_behind)
            .min(fg_ov);
        self.totals.idle_us = self.totals.idle_us.saturating_add(idle_us);
        self.totals.behind_us = self.totals.behind_us.saturating_add(behind_us);
        self.totals.fg_present_overlap_us = self.totals.fg_present_overlap_us.saturating_add(fg_ov);
        self.totals.behind_fg_overlap_us = self.totals.behind_fg_overlap_us.saturating_add(fg_behind_ov);
        Some((idle_us, behind_us))
    }

    /// Registers an in-flight DXGI `Present()` slot before unlocking
    /// `CardClock::state`; the caller publishes lock-free `start_us` /
    /// `worked_start` strictly after unlocking and right before `Present()`.
    fn begin_present(&mut self) {
        self.inflight_present = Some(InflightPresent::default());
    }

    /// Closes the in-flight DXGI `Present()` window using the lock-free
    /// `[start_us, end_us]` timestamps sampled strictly around `swap_chain.Present()`.
    fn end_present(
        &mut self,
        start_us: u64,
        worked_start: u64,
        end_us: u64,
        worked_end: u64,
    ) -> ClosedPresentWindow {
        let Some(p) = self.inflight_present.take() else {
            return ClosedPresentWindow::default();
        };
        let eff_end = end_us.max(start_us);
        let dxgi_present_us = eff_end.saturating_sub(start_us);
        let closed_fg_overlap_us = p.closed_fg_overlap_us.min(dxgi_present_us);
        let closed_fg_behind_overlap_us = p.closed_fg_behind_overlap_us.min(closed_fg_overlap_us);
        let remaining_budget = dxgi_present_us.saturating_sub(closed_fg_overlap_us);
        let (active_idle_id, active_fg_overlap_us, active_fg_behind_overlap_us) =
            if let Some(active) = &self.active_idle {
                let ov = interval_overlap_us(active.start_us, eff_end, start_us, eff_end).min(remaining_budget);
                if ov > 0 {
                    let w_lo = if active.start_us >= start_us {
                        active.worked_at_start
                    } else {
                        worked_start
                    };
                    let behind_ov = worked_end.saturating_sub(w_lo).min(ov);
                    (Some(active.id), ov, behind_ov)
                } else {
                    (None, 0, 0)
                }
            } else {
                (None, 0, 0)
            };
        ClosedPresentWindow {
            dxgi_present_us,
            closed_fg_overlap_us,
            closed_fg_behind_overlap_us,
            active_idle_id,
            active_fg_overlap_us,
            active_fg_behind_overlap_us,
        }
    }

    /// Commits a closed `Present()` window into `totals`. Always accumulates
    /// `dxgi_present_us`; only attributes FG overlap when `fg_interpolating` is
    /// true (`Present` succeeded AND `slDLSSGGetState` verified `> 1` frames).
    fn commit_present(&mut self, win: ClosedPresentWindow, fg_interpolating: bool) {
        self.totals.dxgi_present_us = self.totals.dxgi_present_us.saturating_add(win.dxgi_present_us);
        if !fg_interpolating {
            return;
        }
        self.totals.fg_present_overlap_us = self
            .totals
            .fg_present_overlap_us
            .saturating_add(win.closed_fg_overlap_us);
        self.totals.behind_fg_overlap_us = self
            .totals
            .behind_fg_overlap_us
            .saturating_add(win.closed_fg_behind_overlap_us);
        if let Some(idle_id) = win.active_idle_id {
            if let Some(active) = &mut self.active_idle
                && active.id == idle_id
            {
                active.confirmed_fg_overlap_us = active
                    .confirmed_fg_overlap_us
                    .saturating_add(win.active_fg_overlap_us);
                active.confirmed_fg_behind_overlap_us = active
                    .confirmed_fg_behind_overlap_us
                    .saturating_add(win.active_fg_behind_overlap_us);
            } else {
                // That idle stretch closed in the window between `end_present`
                // and `commit_present`, so its `idle_us` is already in `totals`.
                self.totals.fg_present_overlap_us = self
                    .totals
                    .fg_present_overlap_us
                    .saturating_add(win.active_fg_overlap_us);
                self.totals.behind_fg_overlap_us = self
                    .totals
                    .behind_fg_overlap_us
                    .saturating_add(win.active_fg_behind_overlap_us);
            }
        }
    }

    /// Atomically drains all 6 period accumulators in a single consistent snapshot.
    fn take_totals(&mut self) -> CardClockTotals {
        std::mem::take(&mut self.totals)
    }
}

/// Per-frame summary returned by [`card_clock_line`] for `perf summary`.
#[derive(Clone, Copy, Debug)]
pub(super) struct CardClockSample {
    pub(super) gpu_gap_ms: f64,
    pub(super) gpu_gap_behind_ms: f64,
    pub(super) dxgi_present_ms: f64,
    pub(super) gpu_gap_fg_present_overlap_ms: f64,
    pub(super) gpu_gap_behind_fg_overlap_ms: f64,
}

/// Consistent, tear-free working-time accumulator for the thread holding the
/// submission lock (`P1-06`: replaces unsynchronized dual-atomic read).
struct WorkingClock {
    acc_us: u64,
    since_us: Option<u64>,
}

impl WorkingClock {
    const fn new() -> Self {
        Self {
            acc_us: 0,
            since_us: None,
        }
    }

    fn set(&mut self, on: bool, now: u64) -> bool {
        let was = self.since_us.is_some();
        if let Some(since) = self.since_us.take() {
            self.acc_us = self.acc_us.saturating_add(now.saturating_sub(since));
        }
        if on {
            self.since_us = Some(now);
        }
        was
    }

    fn read(&self, now: u64) -> u64 {
        match self.since_us {
            Some(since) => self.acc_us.saturating_add(now.saturating_sub(since)),
            None => self.acc_us,
        }
    }
}

static WORKING: Mutex<WorkingClock> = Mutex::new(WorkingClock::new());

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let mut w = WORKING.lock().unwrap_or_else(|e| e.into_inner());
    w.set(on, now_us())
}

/// [`WORKING`] as of now: consistent, tear-free microseconds worked so far.
fn worked() -> u64 {
    let w = WORKING.lock().unwrap_or_else(|e| e.into_inner());
    w.read(now_us())
}

/// [`WORKING`] evaluated at a previously captured `at_us` timestamp.
fn worked_at(at_us: u64) -> u64 {
    let w = WORKING.lock().unwrap_or_else(|e| e.into_inner());
    w.read(at_us)
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now.
fn stood(since: std::time::Instant) {
    let us = since.elapsed().as_micros() as u64;
    if let Some(clock) = CARD_CLOCK_REF.get() {
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        state.totals.stood_us = state.totals.stood_us.saturating_add(us);
    } else {
        let mut pre = PRE_CLOCK_TOTALS.lock().unwrap_or_else(|e| e.into_inner());
        pre.stood_us = pre.stood_us.saturating_add(us);
    }
}

/// What the card's clock is measured with.
struct CardClock {
    fence: ID3D12Fence,
    /// Single-mutex state for sent signal count, active idle stretch, streaming
    /// in-flight Present window, and all 6 period summary accumulators.
    state: Mutex<CardClockState>,
    sent: std::sync::Condvar,
    /// Lock-free `Present()` start/end timestamps (`u64::MAX` when unset)
    /// published strictly outside `state` right before/after DXGI `Present()`
    /// so `card_sent()` clamps overlap to the exact `[start, end]` window
    /// (`P1-05`/`P1-06`).
    present_start_us: std::sync::atomic::AtomicU64,
    present_start_worked: std::sync::atomic::AtomicU64,
    present_end_us: std::sync::atomic::AtomicU64,
    present_end_worked: std::sync::atomic::AtomicU64,
}

// SAFETY: a fence (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

/// The clock's thread: waits for the newest signal sent and notes when the
/// card got there with nothing newer behind it.
fn card_clock_watch(clock: &'static CardClock) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.sent == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.sent
        };
        // SAFETY: the clock's fence and this thread's event.
        seen = target;
        if unsafe {
            clock.fence.SetEventOnCompletion(target, event).is_err()
                || wait_fence_watchdog(host().map(|h| &h.device), &clock.fence, target, event, "card_clock")
                    != WAIT_OBJECT_0
                || !(target..u64::MAX).contains(&clock.fence.GetCompletedValue())
        } {
            continue;
        }
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.on_queue_empty(target, std::time::Instant::now(), now_us(), worked()) {
            crate::timeline::point("queue observed empty", target);
        }
    }
}

/// For the frame-rate line: all 6 card-clock accumulators drained in one
/// consistent snapshot, `ms` being the frame's time.
fn card_clock_line(frames: f64, ms: f64) -> CardClockSample {
    let mut totals = std::mem::take(&mut *PRE_CLOCK_TOTALS.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some(clock) = CARD_CLOCK_REF.get() {
        let clock_totals = clock
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_totals();
        totals.absorb(clock_totals);
    }
    let to_ms = |us: u64| us as f64 / 1000.0 / frames;
    let idle = to_ms(totals.idle_us);
    let behind = to_ms(totals.behind_us);
    let stood = to_ms(totals.stood_us);
    let dxgi_present = to_ms(totals.dxgi_present_us);
    let fg_overlap = to_ms(totals.fg_present_overlap_us);
    let behind_fg_overlap = to_ms(totals.behind_fg_overlap_us);
    let (fg_on, fg_presented) = crate::streamline::fg_state_snapshot();
    tracing::info!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest outside marked submit work; \
         the submitting thread stood waiting for the card {stood:.1} ms; \
         dxgi_present {dxgi_present:.2} ms, fg_present_overlap {fg_overlap:.2} ms (behind_fg {behind_fg_overlap:.2} ms; fg_on={fg_on}, fg_presented={fg_presented:?})",
        if ms > 0.0 { (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0) } else { 0.0 }
    );
    CardClockSample {
        gpu_gap_ms: idle,
        gpu_gap_behind_ms: behind,
        dxgi_present_ms: dxgi_present,
        gpu_gap_fg_present_overlap_ms: fg_overlap,
        gpu_gap_behind_fg_overlap_ms: behind_fg_overlap,
    }
}

/// Of the preparing: title memory copies (microseconds, bytes) and texture
/// refreshes (microseconds, bytes hashed), since the last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of run 60,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second allocator and list, made when it
/// first needs one, [`lazy_prelude`]); and, in diagnostics builds, the
/// bytes the process's private memory grew by while lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in run 65, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in run 69: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The process's private bytes (diagnostics: around the making of lists).
#[cfg(feature = "diagnostics")]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// Ends the run on a host GPU failure: what failed, the removal reason and
/// the debug layer's first error, if any (`VICTORY_D3D12_DEBUG=1` in a
/// diagnostics build names the command).
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    let mut text = what.to_string();
    if let Some(host) = host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            text.push_str(&format!("; device removed: {e}"));
            log_removal_context();
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => text.push_str(
                "; a diagnostics build with VICTORY_D3D12_DEBUG=1 names the command",
            ),
            None => {}
        }
    }
    tracing::error!("{text}");
    // Tests have no log: the reason goes to their output.
    #[cfg(test)]
    eprintln!("host GPU failure: {text}");
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

static HOST: OnceLock<Option<Host>> = OnceLock::new();

/// The host GPU if it is made already.
pub(crate) fn made_host() -> Option<&'static Host> {
    HOST.get()?.as_ref()
}

/// Capture the budgets at the failing reset; an earlier periodic sample may
/// describe a different frame. The original error survives unavailable counters.
fn reset_error(part: &str, error: &windows::core::Error) -> String {
    use std::fmt::Write;

    let mut text = format!("a host command {part} did not reset ({error})");
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        if let Some(m) = crate::residency::memory_status() {
            let _ = write!(
                text, "; available RAM {} MiB, available commit {} MiB",
                m.ullAvailPhys >> 20, m.ullAvailPageFile >> 20
            );
        }
        if let Some([local, shared]) = made_host().and_then(Host::video_memory_groups) {
            let _ = write!(
                text, "; DXGI usage/budget: local {}/{} MiB, non-local {}/{} MiB",
                local[1] >> 20, local[0] >> 20, shared[1] >> 20, shared[0] >> 20
            );
        }
    }
    text
}

/// The host GPU, created on first use; `None` without one (a run then
/// behaves as before: nothing executes).
/// The most of the card's memory taken as this process's budget, in bytes, whatever the system
/// gives (`VICTORY_VRAM_BUDGET_MB=<n>`, 2048 at least; not given: the system's budget). The
/// texture queue's line, the card copies of title buffers and what is kept for render targets
/// are all sized from the budget, so a smaller one leaves the rest of the card to other
/// programs, and keeps a card with little memory from being filled to the point where the
/// system moves its memory into the PC's.
fn vram_budget_cap() -> Option<u64> {
    static CAP: OnceLock<Option<u64>> = OnceLock::new();
    *CAP.get_or_init(|| {
        let mb = std::env::var("VICTORY_VRAM_BUDGET_MB").ok()?.trim().parse::<u64>().ok()?;
        let mb = mb.max(2048);
        tracing::info!(mb, "the card's memory: no more than this is taken as the budget (VICTORY_VRAM_BUDGET_MB)");
        Some(mb << 20)
    })
}

/// Resolves effective NVIDIA vendor flag from PCI `VendorId == 0x10DE` and
/// optional `VICTORY_HOST_NVIDIA=1|0` override.
fn host_nvidia_setting(is_nvidia_vendor: bool, env_override: Option<&str>) -> bool {
    match env_override.map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => is_nvidia_vendor,
    }
}

/// The host if it has been made (never makes it).
pub(crate) fn host_made() -> Option<&'static Host> {
    HOST.get().and_then(|h| h.as_ref())
}

pub(crate) fn host() -> Option<&'static Host> {
    HOST.get_or_init(|| match create() {
        Ok(host) => {
            crate::watch::set_gpu_resident_materializer(materialize_gpu_resident_block);
            Some(host)
        }
        Err(e) => {
            tracing::warn!(error = %format_args!("{e:#}"), "no host D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

fn create() -> anyhow::Result<Host> {
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer only in builds with diagnostics.
        let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "no D3D12 debug layer"),
            }
            // GPU-based validation (`VICTORY_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if crate::switch::on("VICTORY_D3D12_GBV")
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
                tracing::info!("GPU-based validation on");
            }
        }
        // Diagnostics: device-removed data (the command that faulted, the
        // faulting address), read when the device is removed.
        if dred_any() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                if dred_on() || dred_light() {
                    dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                }
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                tracing::info!(
                    breadcrumbs = dred_on() || dred_light(),
                    markers = dred_on(),
                    "crash tracing on (device-removed data)"
                );
            } else {
                tracing::warn!("crash tracing asked for and not there: no device-removed data settings");
            }
        }
        let mut device: Option<ID3D12Device> = None;
        // Diagnostics: the software adapter, on which a shader's wild access
        // is an access violation in this process (a crash report with the
        // address and instruction) instead of a GPU fault and driver reset.
        if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_WARP") {
            let adapter = warp_adapter().context("selecting the WARP adapter")?;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)
                .context("D3D12CreateDevice(WARP, FL 12_0, ID3D12Device)")?;
            tracing::info!("host device on the software adapter (WARP)");
        } else {
            // The card the monitor is on, else the one with the most memory (or the one
            // VICTORY_ADAPTER names), not Windows' first adapter, which is
            // often an integrated GPU.
            if let Some((adapter, name, own)) = victory_shader::emit::host::hardware_adapter()
                && D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)
                    .inspect_err(|e| tracing::warn!(adapter = %name, error = %e, "D3D12CreateDevice(selected adapter, FL 12_0, ID3D12Device) failed"))
                    .is_ok()
            {
                tracing::info!(adapter = %name, own_memory_mb = own >> 20, "host device on the card the monitor is on, else the one with the most memory of its own (VICTORY_ADAPTER names another)");
            }
            if device.is_none() {
                D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)
                    .context("D3D12CreateDevice(default adapter, FL 12_0, ID3D12Device)")?;
            }
            // Whether a GPU hang ends the run or freezes the PC (#1054).
            crate::tdr::log();
        }
        let device = device
            .ok_or_else(windows::core::Error::empty)
            .context("D3D12CreateDevice returned an empty device")?;
        require_direct_heaps(&device);
        // Before anything is made with it (`VICTORY_RECORD`).
        #[cfg(feature = "diagnostics")]
        crate::replay::record::from_env(&device);
        // Before anything else has a static sampler (`pipeline::samplers`): the
        // first thing made with the device, in the run as in the tools. Made
        // after Streamline had the device (DLSS loaded, in the run only), the
        // run drew a white-painted material black with the pipelines `victory
        // warm` had compiled (launcher run rel4, 2026-11-27).
        crate::pipeline::samplers::prime(&device);
        // `VICTORY_D3D12_BACKGROUND=0`: the runtime's background work (the
        // driver compiling shaders again on the "D3D Background Thread"s,
        // for minutes after pipelines were made or loaded) is switched off.
        // An experiment: while those threads ran, the same shot took
        // 1,000-1,200 ms a frame, and 830-950 ms from the moment they
        // stopped (run 54, 08:32:01 to 08:32:06). Left as it is by default:
        // whether the card is slower with the shaders it then keeps is not
        // known.
        if std::env::var_os("VICTORY_D3D12_BACKGROUND").is_some_and(|v| v == "0")
            && let Ok(device6) = device.cast::<ID3D12Device6>()
        {
            let set = device6.SetBackgroundProcessingMode(
                D3D12_BACKGROUND_PROCESSING_MODE_DISABLE_BACKGROUND_WORK,
                D3D12_MEASUREMENTS_ACTION_KEEP_ALL,
                None,
                None,
            );
            tracing::info!(ok = set.is_ok(), "the host's background shader work is switched off (VICTORY_D3D12_BACKGROUND=0)");
        }
        // `VICTORY_DRIVER_CACHE=0`: the driver's own shader cache (and the
        // runtime's, for a driver without one) is not used by this run, so a
        // run with an empty `VICTORY_LIBRARY_DIR` makes its pipelines really
        // cold. Needs Windows developer mode. Switched off for this process
        // only, never cleared.
        if std::env::var_os("VICTORY_DRIVER_CACHE").is_some_and(|v| v == "0") {
            let off = device.cast::<ID3D12Device9>().and_then(|device9| {
                device9.ShaderCacheControl(
                    D3D12_SHADER_CACHE_KIND_FLAG_IMPLICIT_DRIVER_MANAGED | D3D12_SHADER_CACHE_KIND_FLAG_IMPLICIT_D3D_CACHE_FOR_DRIVER,
                    D3D12_SHADER_CACHE_CONTROL_FLAG_DISABLE,
                )
            });
            match off {
                Ok(()) => tracing::info!("the driver's shader cache is off for this run (VICTORY_DRIVER_CACHE=0)"),
                Err(e) => tracing::warn!(error = %e, "the driver's shader cache could not be switched off"),
            }
        }
        // the widest wave the GPU runs: 32 (NVIDIA) gets console wave64 compute programs whose
        // cross-lane code stays in 32-lane halves translated for waves of 32
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        if device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32)
            .is_ok()
        {
            tracing::info!(min = o1.WaveLaneCountMin, max = o1.WaveLaneCountMax, "host wave lanes");
            victory_shader::emit::set_host_max_wave(o1.WaveLaneCountMax);
            // (RDNA has waves of 32 and 64, the vendor's older cards of 64 alone.)
            // `VICTORY_HOST_RDNA=1` takes any card for one, to time `VICTORY_RDNA_FLOAT`'s
            // host-neutral bits (2, the legacy products) elsewhere.
            let amd = crate::indirect::amd(&device);
            let forced = std::env::var_os("VICTORY_HOST_RDNA").is_some_and(|v| v == "1");
            victory_shader::emit::set_host_rdna(forced || amd && o1.WaveLaneCountMin == 32 && o1.WaveLaneCountMax == 64);
        }
        // `VICTORY_HOST_NVIDIA=1|0` overrides PCI vendor detection (`0x10DE`)
        // for NVIDIA-specific DXIL workarounds (`USER_ZERO`, `#3894/#3920`).
        let nvidia = host_nvidia_setting(
            crate::indirect::nvidia(&device),
            std::env::var("VICTORY_HOST_NVIDIA").ok().as_deref(),
        );
        victory_shader::emit::set_host_nvidia(nvidia);
        tracing::info!(nvidia, "host vendor flags");
        // Every translated shader is SM 6.6: below it each pipeline is refused (E_INVALIDARG),
        // and the title falls over within seconds (Windows 10's own D3D12, 2026-11-27).
        match crate::streamline::device_shader_model(&device) {
            Some(sm) if sm >= crate::streamline::SHADER_MODEL_NEEDED => {
                let runtime = crate::streamline::d3d12_core_path().map(|p| p.display().to_string());
                tracing::info!(model = %format!("{}.{}", sm.0, sm.1), ?runtime, "host shader model");
            }
            sm => tracing::error!(
                model = %sm.map_or("unknown".to_owned(), |sm| format!("{}.{}", sm.0, sm.1)),
                "host shader model below 6.6: no translated shader can run here. On Windows 10, \
                 `victory play` fetches Microsoft's newer Direct3D 12 runtime (D3D12\\D3D12Core.dll \
                 beside victory.exe); otherwise update the graphics driver"
            ),
        }
        crate::pipeline::refused::read_caps(&device);
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        // Streamline is given the device (DLSS, `VICTORY_DLSS`); for frame
        // generation (`VICTORY_FRAMEGEN`) the direct queue is made through
        // its device proxy.
        let queue: ID3D12CommandQueue = match crate::streamline::device_made(&device) {
            Some(queue) => queue,
            None => device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .context("CreateCommandQueue(DIRECT)")?,
        };
        let fence: ID3D12Fence = device
            .CreateFence(0, D3D12_FENCE_FLAG_NONE)
            .context("CreateFence")?;
        let event = CreateEventW(None, false, false, None).context("CreateEventW")?;
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })
            .context("CreateDescriptorHeap(RTV)")?;
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let dsvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })
            .context("CreateDescriptorHeap(DSV)")?;
        let dsv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        if let Some(ref a) = adapter {
            buffers::reserve_video_memory(a);
        }
        let rtv_start = rtvs.GetCPUDescriptorHandleForHeapStart().ptr;
        let dsv_start = dsvs.GetCPUDescriptorHandleForHeapStart().ptr;
        let (compute_queue, compute_fence, d2c_fence) = {
            let cq = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    ..Default::default()
                })
                .ok();
            let cf = cq
                .as_ref()
                .and_then(|_| device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok());
            let d2c = cf
                .as_ref()
                .and_then(|_| device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok());
            if cq.is_some() && cf.is_some() && d2c.is_some() {
                (cq, cf, d2c)
            } else {
                (None, None, None)
            }
        };
        tracing::info!(
            async_compute = compute_queue.is_some() && crate::asked_for!("VICTORY_ASYNC_COMPUTE"),
            "host D3D12 device ready"
        );
        crate::upload::reserve_early();
        Ok(Host {
            device,
            queue,
            fence,
            submitted: Mutex::new(0),
            event,
            rtvs,
            rtv_start,
            rtv_size,
            dsvs,
            dsv_start,
            dsv_size,
            next_dsv: AtomicU32::new(0),
            messages,
            next_rtv: AtomicU32::new(0),
            presenter: Mutex::new(Presentation::default()),
            adapter,
            fallback_view: OnceLock::new(),
            fallback_sampler: OnceLock::new(),
            relay_copying: OnceLock::new(),
            compute_queue,
            compute_fence,
            d2c_fence,
            d2c_val: std::sync::atomic::AtomicU64::new(0),
            compute_submitted: Mutex::new(0),
            compute_sent: std::sync::atomic::AtomicU64::new(0),
            active_compute: Mutex::new(Vec::new()),
            pending_direct_wait_compute: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

impl Host {
    /// The adapter of the *created* device, matched by LUID at host creation.
    pub(crate) fn adapter_desc(&self) -> Option<DXGI_ADAPTER_DESC1> {
        let adapter = self.adapter.as_ref()?;
        // SAFETY: plain descriptor query on the live adapter.
        unsafe { adapter.GetDesc1() }.ok()
    }

    /// The driver's version, as the system counts it (0: not known).
    pub(crate) fn driver(&self) -> i64 {
        let adapter = self.adapter.as_ref();
        // SAFETY: a plain query.
        adapter.map_or(0, |a| unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0))
    }
}

/// DXGI may return hardware for `EnumWarpAdapter` (notably under Proton).
/// Reject it before creating a device in diagnostics' software-only mode.
pub(crate) fn warp_adapter() -> windows::core::Result<IDXGIAdapter> {
    // SAFETY: plain DXGI adapter queries.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter()?;
        let desc = adapter.cast::<IDXGIAdapter1>()?.GetDesc1()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            tracing::warn!(
                vendor = format_args!("{:#x}", desc.VendorId),
                flags = format_args!("{:#x}", desc.Flags),
                "DXGI did not identify the WARP adapter as software; refusing device"
            );
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        Ok(adapter)
    }
}

#[cfg(test)]
#[path = "../tests/unit/host.rs"]
mod tests;

/// Scratch buffers of batched clamps that lists which have run gave back
/// ([`HostList::reset`]), in the common state, for the next list to batch.
static BATCH_SPARES: Mutex<Vec<ID3D12Resource>> = Mutex::new(Vec::new());
/// How many of them are kept (64 KiB each; the system counts 256 KiB).
const BATCH_SPARES_KEPT: usize = 512;

/// The batches of clamped records in one scratch buffer
/// ([`HostList::batch_place`]).
const BATCHES: u32 = 2;

/// A host command list and its allocator, always used together.
pub(crate) struct HostList {
    /// Its command allocator and when it was made ([`now_ms`]): with
    /// [`allocator_trim`] a reset now and then takes a new one, and the old
    /// one, which keeps the most memory its list ever recorded into it, goes.
    allocator: Mutex<(ID3D12CommandAllocator, u64)>,
    pub(crate) list: ID3D12GraphicsCommandList,
    /// Whether this host list was created as `D3D12_COMMAND_LIST_TYPE_COMPUTE`
    /// (`VICTORY_ASYNC_COMPUTE=1`).
    pub(crate) is_compute: bool,
    /// Cached `ID3D12GraphicsCommandList6` for zero-QI `DispatchMesh`.
    list6: Option<ID3D12GraphicsCommandList6>,
    /// Cached `ID3D12GraphicsCommandList7` when D3D12 Enhanced Barriers are supported.
    list7: Option<ID3D12GraphicsCommandList7>,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// Shared memory for root constant buffers (`fill_scratch`) that the card
    /// may fill too ([`card_steps`]), reused after a reset.
    shared_scratch: Mutex<Scratch>,
    /// Host texture states the list assumes, by host copy: at its start and
    /// at its end. Lists are recorded on many threads and run in submission
    /// order, so the transitions from a texture's real state are made at
    /// submission, in `prelude`. Holding the copies keeps every texture the
    /// list names alive until it is reset, even if the title releases the
    /// resource first.
    states: Mutex<States>,
    /// Enhanced title texture layout transitions recorded on this list as
    /// `(copy, subresource_range, [layout_before, layout_after], written)`.
    /// Applied to each `HostTexture`'s tracked layouts in submission order.
    enhanced_stated: Mutex<Vec<(std::sync::Arc<crate::resource::HostTexture>, [u32; 6], [u32; 2], bool)>>,
    /// Enhanced title textures kept alive until `HostList::reset` without
    /// entering the legacy `states` map (deduplicated via 64-bit bloom + set).
    enhanced_keep: Mutex<list_ops::EnhancedKeep>,
    /// Coalesced Enhanced Barriers waiting to be flushed before the next
    /// GPU command, twin sync, or list close (`VICTORY_COALESCE_LIST_BARRIERS`).
    pending_barriers: Mutex<crate::barriers::Batch>,
    /// Per-`(depth, twin)` sync cache for `VICTORY_TWIN_VERSIONING`.
    synced_twins: Mutex<list_ops::SyncedTwins>,
    /// Per-list device-local constant/SRV staging pool (`CardConstPool`) for
    /// non-256B-aligned or tail-padded promoted static table bindings.
    card_const: Mutex<card_const::CardConstPool>,
    /// Prelude scatter copies from `Shadow::buffer` into `card_const`.
    card_const_scatter: Mutex<Vec<fedscatter::ScatterJob>>,
    /// Set once `card_const` has allocated or cached entries so `reset` and
    /// `invalidate_card_const_range` skip locking on idle lists.
    has_card_const: std::sync::atomic::AtomicBool,
    /// Set once `card_const_scatter` is non-empty so `plan_prelude` skips
    /// locking when no prelude scatter snapshots were recorded.
    has_card_scatter: std::sync::atomic::AtomicBool,
    /// Set once `enhanced_stated` or `enhanced_keep` is non-empty so lists
    /// without Enhanced textures skip locking on submission/reset.
    has_enhanced: std::sync::atomic::AtomicBool,
    /// Set once `pending_barriers` is non-empty so `flush_pending_barriers`
    /// is a single relaxed atomic check when idle.
    has_pending_barriers: std::sync::atomic::AtomicBool,
    /// Monotonic per-list texture write epoch (bumped on reset and whenever an
    /// Enhanced barrier transitions a texture to a write layout).
    tex_write_epoch: AtomicU32,
    /// Monotonic per-list TLAS build/update epoch (bumped on reset and HWRT
    /// TLAS builds for descriptor-table invalidation).
    tlas_epoch: AtomicU32,
    /// What the list does with depth textures that have a colour twin, by
    /// twin ([`TwinUse`]).
    twins: Mutex<std::collections::HashMap<usize, TwinUse>>,
    /// Set once `deferred.prelude_uploads` is non-empty so `prelude_uploads`
    /// skips locking `deferred` on lists with none.
    has_prelude_uploads: std::sync::atomic::AtomicBool,
    /// Set once `twins` is non-empty so `twins_written` skips locking on
    /// lists with no depth twins.
    has_twins: std::sync::atomic::AtomicBool,
    /// Set once `prelude` is populated so `give_prelude` skips locking on
    /// lists that never recorded a prelude.
    has_prelude: std::sync::atomic::AtomicBool,
    /// Set once `coming` is populated so `take_coming`/`reset` skip locking on
    /// the 99% of lists with no background heap-buffer pass attached.
    has_coming: std::sync::atomic::AtomicBool,
    /// The list that runs those transitions just before this one: taken
    /// from [`PRELUDES`] when a submission of the list first needs one, given
    /// back when the list is reset (every submission of it has run).
    /// With it, when its allocator was made ([`allocator_trim`]).
    prelude: Mutex<Option<(Prelude, u64)>>,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// What its indirect executions ran, for the report of a removed device.
    #[cfg(feature = "diagnostics")]
    indirects: indirects::Shared,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps:
    /// a buffer of its own, or with [`budget_pack`] a slot of a shared one.
    budget: OnceLock<Option<Budget>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// Scratch buffers of the batched clamps (`crate::indirect::batch`), and
    /// how many batches of this recording have a place in them.
    batch_args: Mutex<(Vec<ID3D12Resource>, u32)>,
    /// Refreshes of host copies that a thread of ours is still finding, and
    /// where among the list's steps they belong ([`aside`]).
    coming: Mutex<Option<(usize, std::sync::Arc<aside::Coming>)>>,
    /// Another number each time something changes that what a draw reads
    /// depends on ([`HostList::changed_something`]); no two lists have the
    /// same.
    epoch: std::sync::atomic::AtomicU64,
    /// Bumped only on [`HostList::reset`] and title-memory writes
    /// (`deferred.title_written()`): read-only buffer SRVs whose refresh was
    /// already deferred remain valid across texture state transitions and
    /// indirect batch opens.
    /// Monotonic epoch bumped whenever host-list buffer/UAV state changes
    /// (for descriptor-table and root-descriptor caching).
    write_epoch: std::sync::atomic::AtomicU64,
    /// Lightweight monotonic epoch bumped on GPU barriers and same-shadow
    /// buffer UAV writes to invalidate `DATA_STATIC_WHILE_SET_AT_EXECUTE`
    /// root CBV caches in `draw::State::reconcile_root_epochs` without
    /// churning `write_epoch` / `refresh_gen` (`#2095` `P0-3`).
    root_bind_epoch: std::sync::atomic::AtomicU64,
    /// Set by `HostList::pass_plane` when an internal depth-plane graphics
    /// pass clobbers host pipeline/heap/root/OM/RS bindings mid-recording,
    /// consumed by `draw::State::bind` to trigger `replay()` (`#2095` `P0-1`).
    pass_state: std::sync::atomic::AtomicBool,
    /// Monotonic globally-unique token bumped only on [`HostList::new`] and
    /// [`HostList::reset`], letting `draw::State` skip per-draw `first_use`
    /// mutex+hash checks for per-recording state (`WINDOW_USE`, `QUIET_USE`,
    /// `BATCH_USE`, `heap_buffers`, `heap_strides`).
    reset_gen: std::sync::atomic::AtomicU64,
    /// Monotonic token bumped on `reset`, `title_written`, `take_coming`,
    /// `defer_gpu_write`, and non-empty `commit_in_list_writes`. Lets
    /// [`HostList::defer_refresh`] elide `self.deferred()` mutex + HashMap
    /// lookups on duplicate shadow refreshes via a small thread-local cache.
    refresh_gen: std::sync::atomic::AtomicU64,
    /// Fast atomic flag mirroring `!deferred.pending_list_writes.is_empty()`
    /// so `commit_in_list_writes` / `discard_pending_writes` skip locking
    /// `deferred` on the ~95% of draws with no shader UAV writes.
    has_pending_writes: std::sync::atomic::AtomicBool,
    /// Fast lock-free flag: `true` once `deferred.in_list_writes` is non-empty
    /// in this open recording (`reset` clears it).
    has_in_list_writes: std::sync::atomic::AtomicBool,
    /// Fast atomic state mirroring `deferred.batch_writes`:
    /// `0` = `None`, `1` = `Some(empty)`, `2` = `Some(non_empty)`. Lets
    /// `batch_written` and `note_batch_write` skip locking `deferred`.
    batch_write_state: std::sync::atomic::AtomicU8,
    /// The title calls that may record into the list ([`HostList::title_call`]).
    title_calls: std::sync::atomic::AtomicU64,
    /// `title_calls` recorded at the previous `HostList::reset`, used to detect
    /// high-watermark command bursts (`> ALLOCATOR_PEAK_CMDS`) whose
    /// `ID3D12CommandAllocator` grew large and should be refreshed immediately.
    last_reset_calls: std::sync::atomic::AtomicU64,
    /// Whether this recording has any `Step::Placed` copy (`place::HostList::place_constant`).
    has_placed: std::sync::atomic::AtomicBool,
    /// The upscaling (`crate::streamline`) recorded in the list, noted for
    /// the present after its submission; 0 for none.
    upscale: std::sync::atomic::AtomicU64,
    /// The copy of the colour without the interface (`crate::streamline`)
    /// recorded in the list, noted likewise; 0 for none.
    hudless: std::sync::atomic::AtomicU64,
    /// Left open and empty, as made or reset, for the title's next reset
    /// ([`HostList::leave_open`]): that reset finds nothing to undo. The
    /// list's title calls and epoch then, each plus one (0: not left open).
    left_open: [std::sync::atomic::AtomicU64; 2],
    /// A mesh pipeline is bound on the list ([`HostList::leave_mesh`]).
    mesh_bound: std::sync::atomic::AtomicBool,
    /// The times the rest pipeline was bound in place of a mesh pipeline
    /// ([`crate::mesh_rest`]): a draw state that saw another number binds
    /// its pipeline and root signature again.
    rests: std::sync::atomic::AtomicU64,
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The pair of timestamps its run is timed with since its last reset
    /// (`crate::cardmeter`), or none.
    meter: Mutex<crate::cardmeter::Span>,
    /// With `crate::cardmeter::pipelines`: the pair of the pipeline bound
    /// last, open until the next one is bound or the list closes.
    pipeline_meter: Mutex<crate::cardmeter::Span>,
    /// With `VICTORY_GPU_MARKERS=1`: whether a per-pipeline D3D12 `BeginEvent`
    /// is currently open on `self.list` and must be closed before the next bind
    /// or `Close()`.
    marker_open: std::sync::atomic::AtomicBool,
    /// Lock-free 16-entry ring buffer of recent host D3D12 commands for cold
    /// `Close()` failure diagnostics (zero allocs, ~1 ns per recorded op).
    op_ring: list_ops::OpRing,
    /// The texts of the markers `note_op` set, in order (for device-removed
    /// data without marker texts), with the host GPU range a copy reads.
    #[cfg(feature = "diagnostics")]
    notes: std::sync::Arc<Mutex<Vec<Note>>>,
    /// With `VICTORY_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: OnceLock<Option<(ID3D12QueryHeap, ID3D12Resource)>>,
    /// Sequence of this recording in the `WriteBufferImmediate` crash tracker
    /// (`VICTORY_WBI_TRACE=1`, diagnostics builds; `0`: none emitted yet).
    #[cfg(feature = "diagnostics")]
    wbi_list: AtomicU32,
    /// Ordered WBI operation labels recorded into this list while
    /// `VICTORY_WBI_SYNC=1` is active (cleared on reset).
    #[cfg(feature = "diagnostics")]
    wbi_ops: Mutex<Vec<String>>,
}

/// A list's prelude: an allocator and a closed list.
type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// Preludes no list holds. Each host list kept its own from its first
/// submission that needed one until the list went: 1,140 alive in a
/// 25-minute run (leak3), beside 1,526 lists, each pair of an allocator and
/// a list costing the driver about 2.9 MB of the PC's memory at creation. A
/// prelude is used only while its list's submission runs, so a list takes
/// one then and gives it back at its reset; the lists in the air hold
/// theirs. `VICTORY_PRELUDE_POOL=0`: each list keeps its own, as before.
/// (Each with when its allocator was made, for [`allocator_trim`].)
static PRELUDES: Mutex<Vec<(Prelude, u64)>> = Mutex::new(Vec::new());

/// Dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` prelude/epilogue pool for
/// `VICTORY_ASYNC_COMPUTE=1` (strictly separate from `DIRECT` `PRELUDES`).
static COMPUTE_PRELUDES: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());
/// In-flight compute prelude/epilogue allocators retired once `compute_fence >= c_val`.
static COMPUTE_PRELUDE_RETIRE: Mutex<Vec<(u64, Vec<Prelude>)>> = Mutex::new(Vec::new());
/// In-flight `DIRECT -> COMMON` bridge preludes retired once `host.fence >= d_val`.
static DIRECT_BRIDGE_RETIRE: Mutex<Vec<(u64, Prelude)>> = Mutex::new(Vec::new());

/// Returns whether a title `Signal(fence, >= value)` is already queued on an
/// in-flight GPU submission in `LINE` (letting `queue::behind::Ask::Wait` turn
/// cross-queue waits into GPU-side `queue.Wait` without stalling the CPU thread).
pub(crate) fn late_signal_queued(fence: crate::object::This, value: u64) -> bool {
    let line = line();
    line.line.iter().any(|item| matches!(item, Late::Signal(f, v) if f.as_this() == fence && *v >= value))
}

/// Per-frame Async Compute wait diagnostics (`[direct_subs, waited_fence, waited_tex, waited_present]`).
static ASYNC_COMPUTE_WAITS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Records a pending GPU-side `direct_queue.Wait(&compute_fence, producer_cf)`
/// ONLY when the `Late::Run` immediately preceding the matching `Late::Signal`
/// is an async compute flight (`compute_fence > 0`). Never takes the max over
/// earlier unrelated compute flights sitting ahead of a Direct producer in `LINE`!
pub(crate) fn note_cross_queue_wait(fence: crate::object::This, value: u64) {
    let Some(host) = host() else {
        return;
    };
    let producer_cf = {
        let line = line();
        let mut last_cf = 0u64;
        let mut found = 0u64;
        for item in &line.line {
            match item {
                Late::Run(flight) => {
                    last_cf = flight.compute_fence;
                }
                Late::Signal(f, v) if f.as_this() == fence && *v >= value => {
                    found = last_cf;
                    break;
                }
                _ => {}
            }
        }
        found
    };
    if producer_cf > 0 {
        host.pending_direct_wait_compute.fetch_max(producer_cf, Ordering::AcqRel);
    }
}

impl Host {
    /// Reclaims completed compute prelude/epilogue and direct bridge allocators.
    fn reclaim_async_compute_preludes(&self) {
        if let Some(cf) = self.compute_fence.as_ref() {
            // SAFETY: plain fence query.
            let done = unsafe { cf.GetCompletedValue() };
            let mut retired = COMPUTE_PRELUDE_RETIRE.lock().unwrap_or_else(|e| e.into_inner());
            let mut i = 0;
            let mut back = Vec::new();
            while i < retired.len() {
                if retired[i].0 <= done {
                    back.extend(retired.swap_remove(i).1);
                } else {
                    i += 1;
                }
            }
            drop(retired);
            if !back.is_empty() {
                let mut pool = COMPUTE_PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
                for p in back {
                    if pool.len() < 64 {
                        pool.push(p);
                    }
                }
            }
        }
        // SAFETY: plain fence query.
        let d_done = unsafe { self.fence.GetCompletedValue() };
        let mut d_retired = DIRECT_BRIDGE_RETIRE.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        let mut d_back = Vec::new();
        while i < d_retired.len() {
            if d_retired[i].0 <= d_done {
                d_back.push(d_retired.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        drop(d_retired);
        if !d_back.is_empty() {
            let mut pool = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
            let now = now_ms();
            for p in d_back {
                if pool.len() < PRELUDES_KEPT {
                    pool.push((p, now));
                } else {
                    PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn take_compute_prelude(&self) -> Option<Prelude> {
        if let Some(p) = COMPUTE_PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(p);
        }
        // SAFETY: plain D3D12 compute allocator + list creation.
        unsafe {
            let allocator: ID3D12CommandAllocator =
                self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE).ok()?;
            let list: ID3D12GraphicsCommandList =
                self.device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &allocator, None)
                    .ok()?;
            list.Close().ok()?;
            Some((allocator, list))
        }
    }

    /// Records a standalone `COMPUTE` command list emitting legacy `barriers`
    /// and/or Enhanced texture `enhanced` barriers.
    fn record_compute_barriers(
        &self,
        barriers: &[D3D12_RESOURCE_BARRIER],
        enhanced: &[crate::barriers::Texture],
        keep: &mut Vec<Prelude>,
    ) -> Option<ID3D12CommandList> {
        if barriers.is_empty() && enhanced.is_empty() {
            return None;
        }
        let (allocator, list) = self.take_compute_prelude()?;
        // SAFETY: fresh/completed compute allocator & list; textures kept alive by `runs`.
        let ok = unsafe {
            allocator.Reset().is_ok()
                && list.Reset(&allocator, None).is_ok()
                && {
                    if !barriers.is_empty() {
                        crate::barstat::rb(&list, barriers);
                    }
                    if !enhanced.is_empty() {
                        crate::barriers::record_textures(&list, enhanced);
                    }
                    list.Close().is_ok()
                }
        };
        if !ok {
            return None;
        }
        let cl = list.cast::<ID3D12CommandList>().ok()?;
        keep.push((allocator, list));
        Some(cl)
    }

    /// Records a standalone `DIRECT` bridge command list transitioning legacy
    /// and/or Enhanced textures to `COMMON` before `compute_queue` consumes them.
    fn record_direct_bridge_barriers(
        &self,
        barriers: &[D3D12_RESOURCE_BARRIER],
        enhanced: &[crate::barriers::Texture],
    ) -> Option<(ID3D12CommandList, Prelude)> {
        if barriers.is_empty() && enhanced.is_empty() {
            return None;
        }
        let (allocator, list) = PRELUDES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .map(|(p, _)| p)
            .or_else(|| self.make_prelude())?;
        // SAFETY: fresh/completed direct allocator & list; textures kept alive by `runs`.
        let ok = unsafe {
            allocator.Reset().is_ok()
                && list.Reset(&allocator, None).is_ok()
                && {
                    if !barriers.is_empty() {
                        crate::barstat::rb(&list, barriers);
                    }
                    if !enhanced.is_empty() {
                        crate::barriers::record_textures(&list, enhanced);
                    }
                    list.Close().is_ok()
                }
        };
        if !ok {
            return None;
        }
        let cl = list.cast::<ID3D12CommandList>().ok()?;
        Some((cl, (allocator, list)))
    }

    /// Computes the minimum `compute_fence` value a `DIRECT` submission must
    /// wait on before executing on `self.queue` (`0` = zero conflict -> true overlap!).
    ///
    /// Checks explicit cross-queue `Job::Wait` (`pending_direct_wait_compute`),
    /// exact `HostTexture` layout hazards (`ptr`), and exact `Shadow` buffer
    /// WAW/RAW/WAR hazards across in-flight `compute_queue` submissions.
    fn compute_wait_needed(
        &self,
        runs: &[&HostList],
        declared: &[Declared],
        picked_written: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
        extra_written_shadows: &[usize],
        extra_read_shadows: &[usize],
    ) -> u64 {
        ASYNC_COMPUTE_WAITS[0].fetch_add(1, Ordering::Relaxed);
        let fence_need = self.pending_direct_wait_compute.swap(0, Ordering::AcqRel);
        let Some(cf) = self.compute_fence.as_ref() else {
            return 0;
        };
        // SAFETY: plain fence query.
        let done = unsafe { cf.GetCompletedValue() };
        let mut need = if fence_need > done { fence_need } else { 0 };
        if need > 0 {
            ASYNC_COMPUTE_WAITS[1].fetch_add(1, Ordering::Relaxed);
        }
        let mut active = self.active_compute.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|f| f.fence > done);
        if active.is_empty() {
            return need;
        }
        // Check exact `HostTexture` layout hazards and `Shadow` buffer WAW/RAW/WAR hazards.
        const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x400 | 0x1000;
        let mut dir_tex: Vec<(usize, bool)> = Vec::new();
        for run in runs {
            let states = run.states.lock().unwrap_or_else(|e| e.into_inner());
            for (&ptr, &(first, last, _)) in states.iter() {
                let writes = (first & WRITE_STATES) != 0 || (last & WRITE_STATES) != 0;
                dir_tex.push((ptr, writes));
            }
            drop(states);
            if run.has_enhanced.load(Ordering::Relaxed) {
                let enh = run.enhanced_stated.lock().unwrap_or_else(|e| e.into_inner());
                for (copy, _, _, written) in enh.iter() {
                    dir_tex.push((std::sync::Arc::as_ptr(copy) as usize, *written));
                }
                drop(enh);
                let kept = run.enhanced_keep.lock().unwrap_or_else(|e| e.into_inner());
                for copy in kept.iter() {
                    dir_tex.push((std::sync::Arc::as_ptr(copy) as usize, false));
                }
            }
        }
        let (dir_written_shadows, dir_read_shadows) = collect_list_shadows(
            runs,
            declared,
            picked_written,
            extra_written_shadows,
            extra_read_shadows,
        );
        let hazard = active_compute_hazard_fence(
            &active,
            need,
            &dir_tex,
            &dir_written_shadows,
            &dir_read_shadows,
        );
        if hazard > need {
            need = hazard;
            ASYNC_COMPUTE_WAITS[2].fetch_add(1, Ordering::Relaxed);
        }
        if need > done { need } else { 0 }
    }

    /// Emits a GPU-side `self.queue.Wait(&compute_fence, latest_sent)` before
    /// Present if any already-submitted async compute flight is still running.
    /// Reads `compute_sent` (NOT `compute_submitted`) so `victory-send` never
    /// waits on a future compute `Handoff` still sitting behind this Present in `SENDS`.
    fn wait_compute_on_direct_for_present(&self) {
        if !async_compute_enabled() {
            return;
        }
        let (Some(cf), Some(_)) = (self.compute_fence.as_ref(), self.compute_queue.as_ref()) else {
            return;
        };
        let latest = self.compute_sent.load(Ordering::Acquire);
        if latest == 0 {
            return;
        }
        // SAFETY: plain fence query + GPU-side queue wait.
        unsafe {
            if cf.GetCompletedValue() < latest {
                ASYNC_COMPUTE_WAITS[3].fetch_add(1, Ordering::Relaxed);
                let _ = self.queue.Wait(cf, latest);
            }
        }
    }

    /// Waits CPU-side for all submitted `compute_queue` work to finish.
    fn wait_compute_idle(&self) {
        let Some(cf) = self.compute_fence.as_ref() else {
            return;
        };
        let latest = *self.compute_submitted.lock().unwrap_or_else(|e| e.into_inner());
        if latest == 0 {
            return;
        }
        // SAFETY: `self.event` is serialized under `self.submitted`.
        unsafe {
            if cf.GetCompletedValue() < latest {
                wait_host_fence(cf, latest, self.event, "compute_idle");
            }
        }
    }
}

impl HostList {
    /// Read-only check used by `VICTORY_BARRIER_STATS=1` (`Order 1`) to
    /// distinguish first-touch texture barriers deferred to `plan_prelude`
    /// from already-tracked same-state barriers without touching `list_ops.rs`.
    pub(crate) fn has_state_for(&self, resource: crate::object::This) -> bool {
        let Some(copy) = crate::resource::host_copy(resource) else {
            return false;
        };
        let key = std::sync::Arc::as_ptr(&copy) as usize;
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }
}

impl Drop for HostList {
    fn drop(&mut self) {
        let abandoned_hudless = self.take_hudless();
        if abandoned_hudless != 0 {
            crate::streamline::hudless_cancelled(abandoned_hudless);
        }
        crate::cardmeter::cancel_list(&self.list);
        if let Some(p) = self.prelude.get_mut().unwrap_or_else(|e| e.into_inner()).as_ref() {
            crate::cardmeter::cancel_list(&(p.0).1);
            PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        }
        let mut uavs = Vec::new();
        if let Some(card) = self.card_budget.take().flatten() {
            uavs.push((card, uav_pool::CARD_BUDGET_BYTES));
        }
        if let Some(ind) = self.indirect_args.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            uavs.push(ind);
        }
        let batches = std::mem::take(&mut self.batch_args.get_mut().unwrap_or_else(|e| e.into_inner()).0);
        uavs.extend(batches.into_iter().map(|b| (b, uav_pool::BATCH_ARGS_BYTES)));
        uav_pool::retire_uavs(uavs);
    }
}

/// The most preludes [`PRELUDES`] keeps.
const PRELUDES_KEPT: usize = 256;

/// Preludes alive (held by a list or kept), for the memory line.
pub(crate) static PRELUDES_ALIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Since the last frame line: host lists left open, the
/// title's resets that found one so and did nothing to it, and those closed
/// after all (submitted again without a reset, or recorded into before it).
static FRESH_OPEN: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// [`FRESH_OPEN`], for the frame-rate line.
fn fresh_open_line(frames: f64) {
    let [open, kept, closed] = [0, 1, 2].map(|i| FRESH_OPEN[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if open + kept + closed > 0.0 {
        tracing::info!(
            "new host lists for the title's lists left open per frame: {open:.1}, \
             {kept:.1} resets of the title found them so and had nothing to undo, {closed:.2} closed after all"
        );
    }
    let [dir_subs, w_fence, w_tex, w_pres] = [0, 1, 2, 3].map(|i| ASYNC_COMPUTE_WAITS[i].swap(0, Ordering::Relaxed));
    if dir_subs > 0 {
        tracing::info!(
            "async compute direct waits per frame: {:.1} direct subs, {:.1} fence waits, {:.1} tex waits, {:.1} present waits",
            dir_subs as f64 / frames,
            w_fence as f64 / frames,
            w_tex as f64 / frames,
            w_pres as f64 / frames,
        );
    }
}

// Allocator trim: memory stack by skornuta (skornuta/victory-memory-stack 57fb136, GPL-3.0),
// patches 13 and 17.

/// Whether host command allocators are taken anew now and then
/// (`VICTORY_ALLOCATOR_TRIM=1`; off by default), and after how many
/// seconds. A D3D12 command allocator never gives back the memory of the
/// most its list ever recorded into it: a list that once took a loading
/// frame's commands keeps that for the run, and upstream 1,600 of them
/// (host lists and their preludes) held about 2.3 GB of private memory
/// beside the card's own. With the switch a list's reset (and a prelude's,
/// before it records again: the only moments its allocator holds nothing
/// that runs) takes a new allocator when the one it has is
/// `VICTORY_ALLOCATOR_TRIM_S` seconds old (30, 5 to 3600), and the old one
/// goes behind the submissions still running ([`retire`]). Idle pooled
/// lists not taken for that long go too (`crate::list`), and every ten
/// seconds the spare scratch chunks nobody took all that while
/// ([`Spare::trim`]). A title list executed again without a reset keeps
/// its allocator: only resets swap.
pub(crate) fn allocator_trim() -> Option<u64> {
    static S: OnceLock<Option<u64>> = OnceLock::new();
    *S.get_or_init(|| {
        crate::prod_default!("VICTORY_ALLOCATOR_TRIM").then(|| {
            std::env::var("VICTORY_ALLOCATOR_TRIM_S")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(30u64)
                .clamp(5, 3600)
        })
    })
}

/// Coalesces consecutive contiguous readback copies `(buf_key, lo, hi, at)`
/// sharing the same source buffer (`buf_key`), contiguous source offset
/// (`prev_hi == lo`), and contiguous destination offset
/// (`prev_at + prev_len == at`), invoking `emit(first_idx, lo, hi, at)` for
/// each merged span. Zero-alloc and leaves the destination readback buffer
/// layout bit-identical.
#[inline]
pub(crate) fn for_each_coalesced_relay_copy<T, K: Eq>(
    copies: &[T],
    mut unpack: impl FnMut(&T) -> (K, usize, usize, u64),
    mut emit: impl FnMut(usize, usize, usize, u64),
) {
    let mut run: Option<(usize, K, usize, usize, u64)> = None;
    for (idx, item) in copies.iter().enumerate() {
        let (key, lo, hi, at) = unpack(item);
        if lo >= hi {
            continue;
        }
        if let Some((ridx, rkey, rlo, rhi, rat)) = run {
            if rkey == key && rhi == lo && rat.checked_add((rhi - rlo) as u64) == Some(at) {
                run = Some((ridx, rkey, rlo, hi, rat));
                continue;
            }
            emit(ridx, rlo, rhi, rat);
        }
        run = Some((idx, key, lo, hi, at));
    }
    if let Some((ridx, _, rlo, rhi, rat)) = run {
        emit(ridx, rlo, rhi, rat);
    }
}

/// Maximum `HostList::upload_at` byte size suballocated out of the list's
/// persistent 4 MiB scratch chunk (`#267` B4: eliminates mid-frame
/// `CreateCommittedResource` + `ID3D12Resource::Map` WDDM stalls on `victory-list-*`).
pub(crate) const UPLOAD_SUBALLOC_MAX: u64 = 256 << 10;

impl HostList {
    /// Suballocates `size` bytes (`<= UPLOAD_SUBALLOC_MAX`, `align`-byte aligned,
    /// e.g. `512` B for `CopyTextureRegion` footprint alignment) out of the list's
    /// persistent scratch chunk (`shared_scratch` when `card_steps::stage() > 1`,
    /// else `scratch`), avoiding WDDM `CreateCommittedResource` + `Map()` stalls
    /// on `victory-list-*`. Falls back to [`HostList::upload`] above `256 KiB`.
    pub(crate) fn upload_at(&self, host: &Host, size: u64, align: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let align = align.max(256);
        if size <= UPLOAD_SUBALLOC_MAX && crate::asked_for!("VICTORY_UPLOAD_SUBALLOC") {
            let shared = card_steps::stage() > 1;
            let scratch = if shared { &self.shared_scratch } else { &self.scratch };
            let pad = align.saturating_sub(256);
            if let Some((Some(buf), _, at, ptr)) = self.scratch_alloc_from(scratch, size + pad, true) {
                let aligned_at = at.next_multiple_of(align);
                let delta = (aligned_at - at) as usize;
                // SAFETY: `scratch_alloc_from` reserved `size + pad` bytes at `at` and
                // `delta <= pad`, so `[ptr + delta, ptr + delta + size)` is in-bounds.
                let aligned_ptr = unsafe { ptr.add(delta) };
                return Some((buf, aligned_at, aligned_ptr));
            }
        }
        let (buf, ptr) = self.upload(host, size)?;
        Some((buf, 0, ptr))
    }

    /// Like [`HostList::defer_fill_buffer`], targeting byte `offset` inside `buffer`.
    pub(crate) fn defer_fill_buffer_at(
        &self,
        buffer: &ID3D12Resource,
        offset: u64,
        dst: *mut u8,
        src: *const u8,
        len: usize,
    ) {
        if offset == 0 {
            self.defer_fill_buffer(buffer, dst, src, len);
            return;
        }
        let to = (card_steps::stage() > 1).then(|| card_steps::FillTo::Buffer(buffer.clone(), offset));
        self.deferred().copies.push(Step::Fill(dst as usize, src as usize, len, to));
    }

    /// Snapshots an upload whose source buffer may be reused for the next
    /// frame before submission (`hairtables::read_at_recording`).
    pub(crate) fn fill_now(&self, dst: *mut u8, src: *const u8, len: usize) {
        fill_at_recording(dst, src, len);
    }
}

/// Copies `len` bytes from title memory `src` into mapped host upload memory
/// `dst` during command-list recording using the same safe-copy reader as
/// deferred `Step::Fill` uploads.
pub(crate) fn fill_at_recording(dst: *mut u8, src: *const u8, len: usize) {
    mapped_io::copy_mapped(dst, src, len, false);
}

/// Per-recording command count above which `HostList::reset` replaces the
/// `ID3D12CommandAllocator` immediately rather than waiting for the 30 s
/// periodic timer (`M4`: defeats D3D12 allocator high-water ratcheting on
/// multi-MB loading anomalies without recreating gameplay allocators on
/// normal 2K–8K-call command lists every frame).
pub(crate) const ALLOCATOR_PEAK_CMDS: u64 = 8_192;

#[inline]
pub(crate) fn allocator_peak_exceeded(prev_calls: u64, cur_calls: u64) -> bool {
    cur_calls.saturating_sub(prev_calls) > ALLOCATOR_PEAK_CMDS
}

/// Since the start: host list allocators and prelude allocators taken anew
/// ([`allocator_trim`]).
pub(crate) static ALLOCATOR_TRIMS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the start: host list allocators replaced immediately due to a
/// high-watermark command burst (`> ALLOCATOR_PEAK_CMDS`).
pub(crate) static ALLOCATOR_PEAK_TRIMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// With [`allocator_trim`]: `allocator`, made at `made`, is replaced by a
/// new one if it is old enough or if `force_peak` is set, returning the old
/// allocator to drop immediately after `list.Reset(&new, None)` detaches it
/// (dropping 1-by-1 keeps NVIDIA's internal `nvwgf2umx.dll` allocator pool at
/// `N + 1` peak instead of doubling to `2 * N` via deferred `retire()`).
/// To be called only where the allocator's last commands have already run.
fn allocator_refresh_with(
    allocator: &mut ID3D12CommandAllocator,
    made: &mut u64,
    force_peak: bool,
    count: &std::sync::atomic::AtomicU64,
) -> Option<ID3D12CommandAllocator> {
    allocator_refresh_typed(allocator, made, force_peak, count, false)
}

fn allocator_refresh_typed(
    allocator: &mut ID3D12CommandAllocator,
    made: &mut u64,
    force_peak: bool,
    count: &std::sync::atomic::AtomicU64,
    is_compute: bool,
) -> Option<ID3D12CommandAllocator> {
    let now = now_ms();
    if force_peak {
        static PEAK_ENABLED: OnceLock<bool> = OnceLock::new();
        let allow = *PEAK_ENABLED.get_or_init(|| {
            std::env::var_os("VICTORY_ALLOCATOR_TRIM").is_none_or(|v| v != "0")
        });
        if !allow {
            return None;
        }
    } else {
        let secs = allocator_trim()?;
        if now.saturating_sub(*made) < secs * 1000 {
            return None;
        }
    }
    let host = host()?;
    let list_type = if is_compute {
        D3D12_COMMAND_LIST_TYPE_COMPUTE
    } else {
        D3D12_COMMAND_LIST_TYPE_DIRECT
    };
    // SAFETY: plain object creation.
    let fresh: windows::core::Result<ID3D12CommandAllocator> =
        unsafe { host.device.CreateCommandAllocator(list_type) };
    match fresh {
        Ok(fresh) => {
            let old = std::mem::replace(allocator, fresh);
            *made = now;
            count.fetch_add(1, Ordering::Relaxed);
            if force_peak {
                ALLOCATOR_PEAK_TRIMS.fetch_add(1, Ordering::Relaxed);
            }
            Some(old)
        }
        Err(_) => {
            // No new one now: the old one serves on, and is asked again later.
            *made = now;
            None
        }
    }
}

fn allocator_refresh(
    allocator: &mut ID3D12CommandAllocator,
    made: &mut u64,
    count: &std::sync::atomic::AtomicU64,
) -> Option<ID3D12CommandAllocator> {
    allocator_refresh_with(allocator, made, false, count)
}

/// Timestamps per list (diagnostics); commands past them are not timed.
#[cfg(feature = "diagnostics")]
const STAMPS: u32 = 4096;

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
type Note = (String, Option<(u64, u64)>);

type States = std::collections::HashMap<
    usize,
    (u32, u32, std::sync::Arc<crate::resource::HostTexture>),
>;

/// What a list does with a depth texture that has a colour twin
/// ([`crate::resource::Twin`]). Lists are recorded on many threads and run
/// in submission order, so a list cannot know which side an earlier list
/// leaves behind: it notes which sides it uses as it finds them, and its
/// prelude copies one side into the other at submission if that side is
/// behind then. From its first use of a side on, the list knows.
struct TwinUse {
    /// The depth texture (the title resource's host copy) and its twin.
    depth: std::sync::Arc<crate::resource::HostTexture>,
    twin: std::sync::Arc<crate::resource::Twin>,
    /// The sides (depth texture, twin) the list uses as it finds them.
    needs: [bool; 2],
    /// Whether each side lacks what the other was written last, where the
    /// list is now; `None`: as the list found it.
    behind: [Option<bool>; 2],
    /// The draw or dispatch being prepared writes the twin.
    writing: bool,
    /// The depth plane's twin holds what the plane lacks although the list
    /// copied the twins since: the plane's pass waits for the list's close.
    late: bool,
}

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;
const PLANE_STEPS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<uint> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;
const PLANE_FLOATS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<float> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// Per kind of twin and depth format, the root signature and pipeline
/// made when first needed (`None` if the host refused).
struct PlanePass {
    made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

/// A shader-visible heap owned by this twin. Each draw may still read its
/// descriptor when another list records a pass, so populate each (slice,
/// mip) exactly once. Lists retain the twin through their last execution.
fn plane_views(
    device: &ID3D12Device,
    plane: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
    step: u32,
) -> windows::core::Result<ID3D12DescriptorHeap> {
    let mips = u32::from(desc.MipLevels);
    let count = u32::from(desc.DepthOrArraySize) * mips;
    // SAFETY: the live plane supplies the mip and array bounds. Each write
    // goes to its own slot before the heap is published.
    unsafe {
        let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: count,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })?;
        let mut cpu = heap.GetCPUDescriptorHandleForHeapStart();
        for slot in 0..count {
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: if desc.Format == DXGI_FORMAT_R16_TYPELESS { DXGI_FORMAT_R16_UINT } else { DXGI_FORMAT_R32_FLOAT },
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MostDetailedMip: slot % mips,
                        MipLevels: 1,
                        FirstArraySlice: slot / mips,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            };
            device.CreateShaderResourceView(plane, Some(&view), cpu);
            cpu.ptr += step as usize;
        }
        Ok(heap)
    }
}

/// Compiles function `entry` of `source` for `target`: the system's
/// compiler, then DXC ([`crate::hlsl::compile_for`]; Wine's builtin compiler
/// refuses many of these helpers), as the indirect-argument clamp is.
pub(crate) fn compile(
    source: &str,
    entry: windows::core::PCSTR,
    target: windows::core::PCSTR,
) -> windows::core::Result<Vec<u8>> {
    // SAFETY: both are NUL-terminated literals of our own.
    let (entry, target) = unsafe { (entry.to_string().unwrap_or_default(), target.to_string().unwrap_or_default()) };
    crate::hlsl::compile_for("a shader of ours", source, &entry, &target)
}

impl PlanePass {
    /// The root signature and pipeline for a twin of 16-bit steps (`steps`)
    /// or of floats and the depth format `format`.
    fn pipeline(&self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
            return pipeline.clone();
        }
        let pipeline = match Self::make(steps, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    steps,
                    format = format.0,
                    "no pipeline to draw a depth plane from its twin: such planes stay as they are"
                );
                None
            }
        };
        made.push((steps, format.0, pipeline.clone()));
        pipeline
    }

    fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
        use windows::core::s;
        let device = &host().ok_or_else(windows::core::Error::empty)?.device;
        let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
        let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
        // Both stages of one kind: when DXC made the pixel shader (Wine's
        // own compiler leaves out its root signature), it makes this too.
        let vs = if crate::hlsl::is_dxil(&ps) {
            crate::hlsl::dxc_compile_for("the depth planes' corners", PLANE_CORNERS, "corner", "vs_6_0")?
        } else {
            compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?
        };
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        // SAFETY: the root signature is inside the pixel shader; the
        // description points at live data and never releases its pointer.
        unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &ps[..])?;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Every texel is written; stencil stays off.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                DSVFormat: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            Ok((root, pipeline))
        }
    }
}

/// Draws a readable twin into a writable depth plane.
/// A caller that continues recording must restore the guest's bindings.
fn record_plane_pass(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    plane: &ID3D12Resource,
    views: &Mutex<Option<ID3D12DescriptorHeap>>,
) {
    static PASS: PlanePass = PlanePass { made: Mutex::new(Vec::new()) };
    let Some(host) = host() else { return };
    // SAFETY: live resources.
    let (of, twin) = unsafe { (depth.GetDesc(), plane.GetDesc()) };
    // An R16 typeless twin (53) holds steps, read as R16_UINT (57); an R32
    // typeless one floats, read as R32_FLOAT (41). The depth view names
    // the depth-stencil format of the texture's family (44: 45, 19: 20).
    let steps = twin.Format.0 == 53;
    let format = DXGI_FORMAT(match of.Format.0 {
        44 => 45,
        19 => 20,
        typed => typed,
    });
    let Some((root, pipeline)) = PASS.pipeline(steps, format) else {
        return;
    };
    // SAFETY: a plain query on the device that owns the plane and heap.
    let step = unsafe { host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
    let heap = {
        let mut views = views.lock().unwrap_or_else(|e| e.into_inner());
        match views.as_ref() {
            Some(heap) => heap.clone(),
            None => match plane_views(&host.device, plane, &twin, step) {
                Ok(heap) => views.insert(heap).clone(),
                Err(e) => {
                    tracing::warn!(error = %e, "no descriptor heap for a depth-plane twin");
                    return;
                }
            },
        }
    };
    // SAFETY: the list holds this twin and its immutable heap until reset.
    let base = unsafe {
        list.SetDescriptorHeaps(&[Some(heap.clone())]);
        heap.GetGPUDescriptorHandleForHeapStart()
    };
    for slice in 0..u32::from(of.DepthOrArraySize) {
        for mip in 0..u32::from(of.MipLevels) {
            let slot = slice * u32::from(of.MipLevels) + mip;
            let target = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                        MipSlice: mip,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
                ..Default::default()
            };
            let target = host.dsv(depth, Some(&target));
            let (width, height) = ((of.Width >> mip).max(1) as u32, (of.Height >> mip).max(1));
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: base.ptr + u64::from(slot) * u64::from(step) };
            // SAFETY: an open list, immutable SRV and live resources.
            unsafe {
                list.SetGraphicsRootSignature(&root);
                list.SetPipelineState(&pipeline);
                list.SetGraphicsRootDescriptorTable(0, gpu);
                list.OMSetRenderTargets(0, None, false, Some(&target));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                list.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                }]);
                list.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                );
                list.DrawInstanced(3, 1, 0, 0);
            }
            crate::resource::PLANES[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Records into `list` the copy of a depth texture into its colour twin
/// (`colour`) or of the twin into the depth texture, both already in their
/// copy states: whole textures of one size in one format family, which the
/// host copies as they are; or, for the twin of a stencil plane, that plane
/// alone, through the twin's buffer.
fn record_twin_copy(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    twin: &crate::resource::Twin,
    colour: bool,
) {
    let _cm_span = crate::cardmeter::NamedSpanGuard::begin(list, "xfer_depth_twins");
    let (from, to) = if colour {
        (depth, &twin.colour.texture)
    } else {
        (&twin.colour.texture, depth)
    };
    crate::resource::TWINS[2 + usize::from(colour)].fetch_add(1, Ordering::Relaxed);
    // shortcut: the depth plane's twin is not given the plane (that is a
    // pass the other way: the plane read by a shader, the twin as its
    // target). The twin then lacks what draws and clears wrote to the
    // plane since shaders last wrote the twin. In the title
    // nothing writes that plane but the twin's pass (its 192 draws against
    // it only test, run 29), so the twin lacks nothing. Counted.
    if colour && twin.plane.is_some() {
        crate::resource::PLANES[1].fetch_add(1, Ordering::Relaxed);
    }
    let Some(through) = &twin.through else {
        // SAFETY: an open list and two live textures.
        unsafe { list.CopyResource(to, from) };
        return;
    };
    // A stencil plane and its twin: each mip and slice of the plane goes
    // into the buffer, laid out as the host lays the plane out for copies,
    // and from the buffer into the other texture, whole subresources both
    // times. Reuse the immutable footprints cached at `Twin` creation (`Order 2`)
    // instead of querying `GetDesc()` + `GetCopyableFootprints()` + allocating
    // a `Vec` on every sync.
    let rows = &twin.stencil_footprints;
    let planes = rows.len() as u32;
    if planes == 0 {
        return;
    }
    let (first_from, first_to) = if colour { (planes, 0) } else { (0, planes) };
    let subresource = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let placed = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(through) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, source, dest) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer was made as big
    // as these footprints, and rests in the common state between copies.
    unsafe {
        crate::barstat::rb(list, &[transition(through, common, dest)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_from + i as u32;
            list.CopyTextureRegion(&placed(row), 0, 0, 0, &subresource(from, index), None);
        }
        crate::barstat::rb(list, &[transition(through, dest, source)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_to + i as u32;
            list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &placed(row), None);
        }
        crate::barstat::rb(list, &[transition(through, source, common)]);
    }
}

/// Whether device-removed data is on (`VICTORY_D3D12_DRED`, diagnostics
/// builds).
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DRED") && !dred_faults() && !dred_light())
}

/// Breadcrumbs and the faulting address, but no markers and no texts
/// (`VICTORY_D3D12_DRED=light`): which list a removed device stopped in, at
/// which of its commands, and the pipelines the list binds; formatting a text
/// for every command is what makes the whole of it slow.
pub(crate) fn dred_light() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "light")
    })
}

/// Any of the three.
pub(crate) fn dred_any() -> bool {
    dred_on() || dred_light() || dred_faults()
}

/// Whether only the faulting address of a removed device is kept
/// (`VICTORY_D3D12_DRED=faults`): no breadcrumbs, no markers and no texts, so
/// it costs next to nothing and can stay on while the title is played.
pub(crate) fn dred_faults() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "faults")
    })
}

#[cfg(feature = "diagnostics")]
mod wbi;
#[cfg(feature = "diagnostics")]
pub(crate) use wbi::{
    wbi_check_host_removed, wbi_copy_begin, wbi_copy_end, wbi_probe_host_detail, wbi_trace_on,
};
#[cfg(feature = "diagnostics")]
use wbi::{wbi_sync_list, wbi_sync_on};

/// The lists alive while device-removed data is on, by the number their name
/// ends in, with their marker texts and the pipelines they bind: a report made
/// on another thread than the one that submits has no lists of its own.
#[cfg(feature = "diagnostics")]
#[allow(clippy::type_complexity)]
static LIST_NOTES: Mutex<
    std::collections::BTreeMap<
        u32,
        (
            std::sync::Weak<Mutex<Vec<Note>>>,
            std::sync::Weak<Mutex<std::collections::BTreeSet<String>>>,
            std::sync::Weak<Mutex<indirects::Indirects>>,
        ),
    >,
> = Mutex::new(std::collections::BTreeMap::new());

/// The number in the name of a list of ours ("victory host list 7", which the
/// debug layer ends with a note of its own in brackets).
#[cfg(feature = "diagnostics")]
fn list_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("victory host list ")?;
    let digits = rest.split(' ').next()?;
    (rest.len() == digits.len() || rest[digits.len()..].starts_with(" (")).then(|| digits.parse().ok()).flatten()
}

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Indirect records that ran empty for want of their list's budget, and the
/// largest cost of one (told from 2^22 on), likewise.
static BUDGET_NOTES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

mod pool;
pub use pool::trim_spare_chunks;
pub(crate) use pool::{drop_spare_chunks, name};
#[cfg(feature = "diagnostics")]
use pool::{gpu_times, timing};
#[cfg(test)]
use pool::{spare_trim_to, spare_trim_to_for};
#[allow(unused_imports)]
use pool::{
    Budget, Chunk, Counted, SCRATCH_CHUNK, SCRATCH_FIRST, SPARE, SPARE_FLOOR, SPARE_FLOOR_WARM,
    SPARE_MOST, SPARE_SHARED, SPARE_TRIMMED, Scratch, Spare, UPLOAD_RETRIED, UPLOAD_SPARE,
    close_lean, free_all_spares, give_chunks, give_chunks_to, give_uploads, keeps_under_pressure,
    keeps_under_pressure_for, make_or_free_and_retry, name_it, scratch_shared, scratch_wb,
    spare_what_fits, take_chunk, take_chunk_kind,
    take_kept, take_spare_wb, take_upload, trim_spare_uploads, upload_pool_most,
};

mod check;
pub(crate) use check::{
    CARD_COMPARE, CARD_COMPARE_BATCH, CARD_COMPARE_BATCH_SM6, CARD_COMPARE_MULTI_SM6,
    CARD_COMPARE_SM6,
};
#[cfg(test)]
pub(crate) use check::{CARD_MULTI_SLOTS, piece_hash};
#[allow(unused_imports)]
use check::{
    CARD_PASSES, CARD_SHARED, CARD_WORK, CardPlan, CardRange, CardShared, CardWork, PreparedCheck,
    card_compare_multi, card_pass, coalesce_card_exec, rehash_runs, take_card_jobs,
};


/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory, and how
    /// the card could bring the bytes instead.
    Fill(usize, usize, usize, Option<card_steps::FillTo>),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, and the title memory it reads
    /// (from, to; empty for none).
    Host(Box<dyn Fn() + Send>, (usize, usize)),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Shaders write a write-combined GPU-resident range (`VICTORY_WC_NO_BACK`):
    /// tracked in `DeferredSummary::gpu_write_ranges` and committed into
    /// `GPU_RESIDENT_MAP` strictly in `Host::submit` order, excluded from
    /// `CardPlan` / `card_check` / DMA readback.
    GpuWriteResident(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings a texture's staging buffer up to date: once per submission,
    /// whichever lists sample it, until a `Copy` or `Run` intervenes.
    Texture(std::sync::Arc<crate::texture::Staging>),
    /// Reads a CPU-written linear movie plane into a per-list upload buffer.
    Plane((usize, usize), Box<dyn Fn() + Send>),
    /// A title buffer copy that the list does on the card ([`place`]): what
    /// is done on the CPU for it.
    Placed(place::Placed),
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    framegen_camera: crate::streamline::fsr::camera::Recording,
    /// Destination, source, bytes.
    copies: Vec<Step>,
    uploads: Vec<ID3D12Resource>,
    /// Copy sources from [`HostList::upload`]'s pool: the buffer, its size
    /// class, whether it is a shared buffer. Given back to the pool when the
    /// list is reset.
    pooled: Vec<(Chunk, u64, bool)>,
    /// Standalone upload footprints kept through this list's fence (movie planes).
    plane_uploads: Vec<(Chunk, u64)>,
    /// Title textures whose upload the list's prelude records if the check at
    /// submission finds it due (`crate::texture::prelude_uploads`).
    prelude_uploads: Vec<crate::texture::PreludeUpload>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    kept: Vec<windows::core::IUnknown>,
    /// The pipelines and root signatures [`HostList::bind_pipeline`] kept, by address.
    bound: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    refreshed: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Index in `copies` of the latest `Step::Refresh` per shadow pointer in
    /// the current pre-write epoch, letting contained or touching refreshes on
    /// the same shadow coalesce in place without adding gap bytes.
    refreshed_last: std::collections::HashMap<usize, usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Per-shadow bounding box `(min_lo, max_hi)` of ranges refreshed in this
    /// recording, used to invalidate cached buffer reads when a later in-list
    /// GPU write through a *different* shadow overlaps a previously read shadow.
    refreshed_bounds: std::collections::HashMap<usize, (usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Shader writes declared while binding the current Draw/Dispatch/Indirect
    /// command, promoted to `in_list_writes` once the GPU command is recorded.
    pending_list_writes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Chronological GPU writes already recorded into this open command list
    /// `(writer_shadow, lo, hi, write_seq)`, used by inline same-list
    /// cross-shadow RAW forwarding (`VICTORY_SAME_LIST_SYNC`).
    in_list_writes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)>,
    /// Union bounding span `(min_lo, max_hi)` across `in_list_writes` for O(1)
    /// non-overlap rejection before scanning `in_list_writes`.
    in_list_writes_bounds: Option<(usize, usize)>,
    /// Monotonic counter incremented on each committed in-list GPU write batch.
    in_list_write_seq: u64,
    /// Latest `in_list_write_seq` already GPU-copied into `(reader_ptr, lo, hi)`
    /// on this open command list so consecutive reads without an intervening
    /// write do not emit redundant `CopyBufferRegion` calls.
    in_list_synced: std::collections::HashMap<(usize, usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Last revision at which (shadow, address, length, resident) was current.
    gpu_written: std::collections::HashMap<(usize, usize, usize), (u64, bool), std::hash::BuildHasherDefault<AddressHash>>,
    write_revision: u64,
    /// Ranges declared written by shaders since the open batched clamp
    /// ([`HostList::batch_opened`]).
    batch_writes: Option<crate::indirect::batch::WriteLog>,
    /// Scratch memory [`HostList::fill_scratch`] fills since the list last
    /// wrote title memory (source, bytes): its host address.
    filled: std::collections::HashMap<(usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Scratch memory [`HostList::with_constants_held`] (and shared [`HostList::fill_scratch`])
    /// fills since the list last wrote title memory (source, bytes): `(chunk_idx, gpu_va)`.
    /// `chunk_idx` indexes [`Deferred::shared_chunks`] so each unique CBV avoids
    /// an extra COM `ID3D12Resource` clone on insert and release on reset.
    filled_held: std::collections::HashMap<(usize, usize), (u32, u64), std::hash::BuildHasherDefault<AddressHash>>,
    /// Distinct shared-scratch chunk buffers owned by [`Deferred::filled_held`]
    /// and [`Deferred::active_shared`] for the lifetime of this recording.
    shared_chunks: Vec<ID3D12Resource>,
    /// Textures whose contents the list brings up to date.
    textures: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    backs: Vec<(crate::texback::ReadBack, usize, [usize; 3])>,
    /// Title textures of the kinds copied back ([`crate::texback`]) that
    /// the list's shaders write, copied when the list closes.
    back_wanted: Vec<crate::texback::Target>,
    /// Those copies, whose texels go to title memory once the list has run.
    texture_backs: Vec<crate::texback::Back>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    budget_zeroed: bool,
    /// The indirect scratch buffer (`HostList::indirect_args`, by its
    /// interface pointer) that a clamp in this recording left readable as
    /// indirect arguments; 0 if none. It stays readable until the next
    /// clamp into it ([`HostList::indirect_state`]).
    indirect_readable: usize,
    /// Ranges `[dst, dst + len)` written on the GPU by `Step::Placed` in
    /// this recording, in order, with the destination host copy.
    placed_written: Vec<(usize, usize, std::sync::Arc<crate::shadow::Shadow>)>,
    /// Current per-recording GPU buffer `(buffer, capacity, used, legacy_read)`
    /// for inline placed constant snapshots ([`place`]). `legacy_read` is true
    /// only when legacy `ResourceBarrier` left the buffer in `GENERIC_READ`
    /// (requiring a `GENERIC_READ -> COMMON` transition in `HostList::close`
    /// before recycling into [`uav_pool`]).
    placed_cbv: Option<(ID3D12Resource, u64, u64, bool)>,
    /// Active shared scratch chunk `(chunk_idx, base_gpu, base_ptr, cap, used)`
    /// bump-allocated directly under the already-held `deferred` guard in
    /// `with_constants_held` / `fill_scratch_shared` (zero `shared_scratch`
    /// mutex lock and zero extra COM clone per CBV).
    active_shared: Option<(u32, u64, usize, u64, u64)>,
    /// Device-local buffers of `HostList::between` left in `COPY_SOURCE` until
    /// `HostList::close` returns them to `COMMON`.
    between_uavs: Vec<(ID3D12Resource, u64)>,
    /// Device-local scratch buffers already in `COMMON`, recycled on drop.
    retired_uavs: Vec<(ID3D12Resource, u64)>,
    /// Pre-aggregated per-list refresh/write summary built in parallel inside
    /// [`HostList::close`] so [`Batch::copy_spans`] on `victory-submit` merges
    /// ~10x fewer entries instead of scanning raw `copies`.
    summary: Option<DeferredSummary>,
    /// Pre-aggregated bindless heap refresh bundle attached in O(1) by
    /// [`HostList::take_coming`] together with its exact insertion index `at`
    /// into `copies`. Semantics are identical to splicing `Step::Refresh`
    /// entries at `copies[at]`.
    pub(super) coming_bundle: Option<(usize, std::sync::Arc<aside::ComingBundle>)>,
}

/// Compact summary of one closed [`HostList`]'s [`Deferred::copies`] built on
/// the recording worker thread during [`HostList::close`].
struct DeferredSummary {
    /// Length of `Deferred::copies` when summarized (guards against late appends).
    copies_len: usize,
    /// `(shadow, all_from, all_to, pre_from, pre_to, flags)` for each unique
    /// refreshed shadow in this list (`pre_from < pre_to` iff refreshed before
    /// any write in this list that blocks hoisting to `refresh_front`; `flags`
    /// bit 0 = a write inside this list blocked later refreshes of this shadow,
    /// bit 1 = this list itself contains a post-write refresh of this shadow).
    spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, usize, u8)>,
    /// Unique shadow pointers (`Arc::as_ptr as usize`) written by `Step::GpuWrite`.
    gpu_writes: Vec<usize>,
    /// Exact `(shadow_ptr, lo, hi)` write ranges from `Step::GpuWrite` (`len > 0`),
    /// clamped to each shadow's span and built once during `HostList::close()`
    /// so `cross::plan` and `cross::cut_for_intra_raw` never re-lock
    /// `list.deferred()` or rescan `Deferred::copies`.
    gpu_write_ranges: Vec<(usize, usize, usize)>,
    /// All `(dst, end)` write ranges from `Step::Placed` (`len > 0`), including
    /// those after `Step::Run`, so `cross::cut_for_intra_raw` skips scanning
    /// `Deferred::copies`.
    placed_write_ranges: Vec<(usize, usize)>,
    /// Bounding `(min_from, max_to)` across all `spans` entries (`(usize::MAX, 0)`
    /// when empty) for O(1) list rejection in `cross::cut_for_intra_raw`.
    span_bounds: (usize, usize),
    /// Title-memory write ranges `(dst, end)` from `Step::Copy` and `Step::Placed`.
    title_writes: Vec<(usize, usize)>,
    /// Pre-write `Step::Texture` stagings with their `(from, to)` title-memory span.
    textures: Vec<(std::sync::Arc<crate::texture::Staging>, usize, usize)>,
    /// Indices into `Deferred::copies` of every step other than `Step::Refresh`,
    /// built in parallel during `HostList::close()` so `card_steps` and
    /// `run_deferred` skip scanning ~35,000 `Step::Refresh` entries per frame.
    non_refresh: Vec<u32>,
    /// Pre-coalesced `(span_idx, from, to)` for every `Step::Refresh` in this
    /// list that occurs before any local `Copy`/`Placed`/`Run` and before any
    /// local `GpuWrite` of the same shadow. Once `batch.post_write` is true in
    /// `run_deferred`, calling `batch.add` once per unique `hoist_spans` entry
    /// replaces scanning thousands of individual `Step::Refresh` steps.
    #[cfg_attr(feature = "diagnostics", allow(dead_code))]
    hoist_spans: Vec<(usize, usize, usize)>,
    /// Populated only when `has_local_post_refresh` is true: exact indices in
    /// order of all non-refresh steps plus only those `Step::Refresh` steps
    /// blocked by an earlier local `Copy`/`Placed`/`Run` or same-shadow
    /// `GpuWrite`.
    #[cfg_attr(feature = "diagnostics", allow(dead_code))]
    post_steps: Vec<u32>,
    #[cfg_attr(feature = "diagnostics", allow(dead_code))]
    has_local_post_refresh: bool,
    has_copy: bool,
    has_placed: bool,
    has_run: bool,
    /// Pre-merged `(from, to)` ranges for `shadow.asked_ahead()` spans and
    /// `staging.asks_watch()` textures in this list, built on the title's
    /// recording thread so `Host::submit` can kick off `watch::ask_first`
    /// before `Batch::copy_spans` and `card_steps`.
    ask_ranges: Vec<(usize, usize)>,
    /// Spans whose shadows were neither `asked_ahead()` nor `is_guarded()` at
    /// `build_summary()` time (`(flags & 24) == 0`). Checked in `Host::submit`
    /// `ask_first` so a shadow that transitions to `asked_ahead()` between
    /// `HostList::close` and submission is never missed.
    unknown_ask_spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// True iff every step in `Deferred::copies` is `Step::Refresh` (allowing
    /// O(1) list skip in `run_deferred` while `batch.front && !batch.post_write`).
    pure_refresh: bool,
}

impl Deferred {
    #[inline]
    fn has_copy_fast(&self) -> bool {
        if let Some(s) = self.summary.as_ref()
            && s.copies_len == self.copies.len()
        {
            return s.has_copy;
        }
        self.copies.iter().any(|s| matches!(s, Step::Copy(..)))
    }

    #[inline]
    fn has_placed_fast(&self) -> bool {
        if let Some(s) = self.summary.as_ref()
            && s.copies_len == self.copies.len()
        {
            return s.has_placed;
        }
        self.copies.iter().any(|s| matches!(s, Step::Placed(_)))
    }

    #[inline]
    fn is_pure_refresh(&self) -> bool {
        if self.copies.is_empty() {
            return true;
        }
        self.summary
            .as_ref()
            .is_some_and(|s| s.copies_len == self.copies.len() && s.pure_refresh)
    }

    #[inline]
    fn non_refresh_fast(&self) -> Option<&[u32]> {
        self.summary
            .as_ref()
            .filter(|s| s.copies_len == self.copies.len())
            .map(|s| s.non_refresh.as_slice())
    }

    fn build_summary(&mut self) {
        if self.copies.is_empty() {
            self.summary = Some(DeferredSummary {
                copies_len: 0,
                spans: Vec::new(),
                gpu_writes: Vec::new(),
                gpu_write_ranges: Vec::new(),
                placed_write_ranges: Vec::new(),
                span_bounds: (usize::MAX, 0),
                title_writes: Vec::new(),
                textures: Vec::new(),
                non_refresh: Vec::new(),
                hoist_spans: Vec::new(),
                post_steps: Vec::new(),
                has_local_post_refresh: false,
                has_copy: false,
                has_placed: false,
                has_run: false,
                ask_ranges: Vec::new(),
                unknown_ask_spans: Vec::new(),
                pure_refresh: true,
            });
            return;
        }
        struct SummaryScratch {
            at_map: ByCopy<usize>,
            hoist_bounds: Vec<(usize, usize)>,
            gpu_writes_set: ByCopy<()>,
            textures_seen: ByCopy<()>,
        }
        thread_local! {
            static SUMMARY_SCRATCH: std::cell::RefCell<SummaryScratch> = std::cell::RefCell::new(SummaryScratch {
                at_map: ByCopy::default(),
                hoist_bounds: Vec::new(),
                gpu_writes_set: ByCopy::default(),
                textures_seen: ByCopy::default(),
            });
        }
        SUMMARY_SCRATCH.with_borrow_mut(|scratch| {
            scratch.at_map.clear();
            scratch.hoist_bounds.clear();
            scratch.gpu_writes_set.clear();
            scratch.textures_seen.clear();
            let at_map = &mut scratch.at_map;
            let hoist_bounds = &mut scratch.hoist_bounds;
            let gpu_writes_set = &mut scratch.gpu_writes_set;
            let textures_seen = &mut scratch.textures_seen;
            let init_cap = self.copies.len().min(64);
            let mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, usize, u8)> =
                Vec::with_capacity(init_cap);
            let mut gpu_writes: Vec<usize> = Vec::new();
            let mut gpu_write_ranges: Vec<(usize, usize, usize)> = Vec::new();
            let mut placed_write_ranges: Vec<(usize, usize)> = Vec::new();
            let mut span_min = usize::MAX;
            let mut span_max = 0usize;
            let mut title_writes: Vec<(usize, usize)> = Vec::new();
            let mut textures: Vec<(std::sync::Arc<crate::texture::Staging>, usize, usize)> = Vec::new();
            let mut non_refresh: Vec<u32> = Vec::new();
            let mut post_steps: Vec<u32> = Vec::new();
            let mut has_local_post_refresh = false;
            let mut has_copy = false;
            let mut has_placed = false;
            let mut has_run = false;
            let mut pure_refresh = true;
            let mut last = (0usize, 0usize);
            for (step_idx, step) in self.copies.iter().enumerate() {
                match step {
                    Step::Refresh(shadow, address, len) => {
                        let (from, to) = (*address, *address + *len);
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let idx = if last.0 == key && key != 0 {
                            last.1
                        } else {
                            match at_map.entry(key) {
                                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                                std::collections::hash_map::Entry::Vacant(v) => {
                                    let i = spans.len();
                                    v.insert(i);
                                    let mut f = u8::from(gpu_writes_set.contains_key(&key));
                                    if !shadow.carded() && !shadow.in_place() {
                                        f |= 4;
                                    }
                                    if shadow.asked_ahead() {
                                        f |= 8;
                                    } else if shadow.is_guarded() {
                                        f |= 16;
                                    }
                                    spans.push((shadow.clone(), from, to, usize::MAX, 0, f));
                                    hoist_bounds.push((usize::MAX, 0));
                                    i
                                }
                            }
                        };
                        last = (key, idx);
                        if from < to {
                            span_min = span_min.min(from);
                            span_max = span_max.max(to);
                        }
                        let s = &mut spans[idx];
                        s.1 = s.1.min(from);
                        s.2 = s.2.max(to);
                        if !has_run && (s.5 & 1) == 0 {
                            if !title_writes.is_empty() && title_writes.iter().any(|&(a, b)| a < to && b > from) {
                                s.5 |= 3;
                            } else {
                                s.3 = s.3.min(from);
                                s.4 = s.4.max(to);
                            }
                        } else {
                            s.5 |= 2;
                        }
                        // A `Step::Refresh` is safe to hoist to the start of this
                        // list iff no local `Copy`/`Placed`/`Run` (which can write
                        // title memory or 64 KiB aliases and flush all refreshes)
                        // and no local `GpuWrite` to this same shadow preceded it.
                        if has_copy || has_placed || has_run || gpu_writes_set.contains_key(&key) {
                            if !has_local_post_refresh {
                                has_local_post_refresh = true;
                                post_steps = non_refresh.clone();
                            }
                            post_steps.push(step_idx as u32);
                        } else {
                            let hb = &mut hoist_bounds[idx];
                            hb.0 = hb.0.min(from);
                            hb.1 = hb.1.max(to);
                        }
                    }
                    Step::GpuWrite(shadow, at, len) => {
                        pure_refresh = false;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        if let Some(&idx) = at_map.get(&key) {
                            spans[idx].5 |= 1;
                        }
                        if gpu_writes_set.insert(key, ()).is_none() {
                            gpu_writes.push(key);
                        }
                        if *len > 0 {
                            let (s_start, s_len) = shadow.span();
                            let lo = (*at).max(s_start as usize);
                            let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                            if lo < hi {
                                gpu_write_ranges.push((key, lo, hi));
                            }
                        }
                    }
                    Step::GpuWriteResident(shadow, at, len) => {
                        pure_refresh = false;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        if *len > 0 {
                            let (s_start, s_len) = shadow.span();
                            let lo = (*at).max(s_start as usize);
                            let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                            if lo < hi {
                                gpu_write_ranges.push((key, lo, hi));
                            }
                        }
                    }
                    &Step::Copy(dst, _, len) => {
                        pure_refresh = false;
                        has_copy = true;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                        if len > 0 && !has_run {
                            title_writes.push((dst, dst.saturating_add(len)));
                        }
                    }
                    Step::Placed(p) => {
                        pure_refresh = false;
                        has_placed = true;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                        if p.len > 0 {
                            let end = p.dst.saturating_add(p.len);
                            placed_write_ranges.push((p.dst, end));
                            if !has_run {
                                title_writes.push((p.dst, end));
                            }
                        }
                    }
                    Step::Run(_) => {
                        pure_refresh = false;
                        has_run = true;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                    }
                    Step::Texture(staging) => {
                        pure_refresh = false;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                        if !has_run {
                            let key = std::sync::Arc::as_ptr(staging) as usize;
                            if textures_seen.insert(key, ()).is_none() {
                                let (t_from, t_len) = staging.memory();
                                let t_to = t_from.saturating_add(t_len);
                                if !title_writes.iter().any(|&(a, b)| a < t_to && b > t_from) {
                                    textures.push((staging.clone(), t_from, t_to));
                                }
                            }
                        }
                    }
                    _ => {
                        pure_refresh = false;
                        non_refresh.push(step_idx as u32);
                        if has_local_post_refresh {
                            post_steps.push(step_idx as u32);
                        }
                    }
                }
            }
            let hoist_spans: Vec<(usize, usize, usize)> = hoist_bounds
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, (from, _))| from != usize::MAX)
                .map(|(idx, (from, to))| (idx, from, to))
                .collect();
            let mut ask_ranges: Vec<(usize, usize)> = Vec::new();
            let mut unknown_ask_spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
            for (shadow, all_from, all_to, _, _, flags) in &spans {
                if *all_from < *all_to {
                    if (*flags & 8) != 0 {
                        ask_ranges.push((*all_from, *all_to));
                    } else if (*flags & 16) == 0 {
                        unknown_ask_spans.push((shadow.clone(), *all_from, *all_to));
                    }
                }
            }
            for (staging, t_from, t_to) in &textures {
                if staging.asks_watch() && *t_from < *t_to {
                    ask_ranges.push((*t_from, *t_to));
                }
            }
            if ask_ranges.len() > 1 {
                ask_ranges.sort_unstable();
                let mut write = 0usize;
                for read in 1..ask_ranges.len() {
                    let (a, b) = ask_ranges[read];
                    if a <= ask_ranges[write].1 {
                        ask_ranges[write].1 = ask_ranges[write].1.max(b);
                    } else {
                        write += 1;
                        ask_ranges[write] = (a, b);
                    }
                }
                ask_ranges.truncate(write + 1);
            }
            self.summary = Some(DeferredSummary {
                copies_len: self.copies.len(),
                spans,
                gpu_writes,
                gpu_write_ranges,
                placed_write_ranges,
                span_bounds: (span_min, span_max),
                title_writes,
                textures,
                non_refresh,
                hoist_spans,
                post_steps,
                has_local_post_refresh,
                has_copy,
                has_placed,
                has_run,
                ask_ranges,
                unknown_ask_spans,
                pure_refresh,
            });
        });
    }
}

/// Collects watch-asking ranges from a single deferred list into `ranges`,
/// deduplicated through the 256-entry stack direct-mapped 64 KiB page tag cache.
///
/// Uses pre-built `DeferredSummary` (and `ComingBundle`) when present; when a
/// list has no up-to-date summary (notably `own.list()` prepended by
/// `card_steps` with ~16–29 steps), scans `def.copies` inline instead of
/// aborting the fast path and discarding all other title lists' summaries.
fn collect_deferred_ask_ranges(
    def: &Deferred,
    last_cb: &mut usize,
    ranges: &mut Vec<(usize, usize)>,
    dedup_tags: &mut [(usize, usize); 256],
) {
    let push_dedup =
        |ranges: &mut Vec<(usize, usize)>, tags: &mut [(usize, usize); 256], from: usize, to: usize| {
            if from >= to {
                return;
            }
            let first_page = from >> 16;
            let last_page = (to - 1) >> 16;
            let slot = (first_page.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) & 255;
            if tags[slot] == (first_page, last_page) {
                return;
            }
            tags[slot] = (first_page, last_page);
            ranges.push((from, to));
        };
    if let Some((_, cb)) = &def.coming_bundle {
        let cb_ptr = std::sync::Arc::as_ptr(cb) as usize;
        if cb_ptr != *last_cb {
            *last_cb = cb_ptr;
            for &(from, to) in &cb.ask_ranges {
                push_dedup(ranges, dedup_tags, from, to);
            }
            for (shadow, from, to) in &cb.unknown_ask_spans {
                if shadow.asked_ahead() {
                    push_dedup(ranges, dedup_tags, *from, *to);
                }
            }
        }
    }
    if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
        for &(from, to) in &summary.ask_ranges {
            push_dedup(ranges, dedup_tags, from, to);
        }
        for (shadow, from, to) in &summary.unknown_ask_spans {
            if shadow.asked_ahead() {
                push_dedup(ranges, dedup_tags, *from, *to);
            }
        }
    } else if !def.copies.is_empty() {
        for step in &def.copies {
            match step {
                Step::Refresh(shadow, address, len) if *len > 0 && shadow.asked_ahead() => {
                    push_dedup(ranges, dedup_tags, *address, address.saturating_add(*len));
                }
                Step::Texture(staging) if staging.asks_watch() => {
                    let (at, len) = staging.memory();
                    if len > 0 {
                        push_dedup(ranges, dedup_tags, at, at.saturating_add(len));
                    }
                }
                _ => {}
            }
        }
    }
}

impl Deferred {
    /// A repeated declaration is redundant only if no other copy has written
    /// any of those bytes since. Rechecking only the changed suffix avoids
    /// a full list scan for each buffer in a loop over disjoint writes.
    #[inline]
    fn declare_write(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, at: usize, len: usize, resident: bool) {
        if len == 0 {
            return;
        }
        if declare_once() {
            let end = at.saturating_add(len);
            // Compact short runs of alternating resident aliases. Keep every
            // distinct writer for hazard checks, in last-occurrence order.
            // Never move across a refresh, a readback or another kind of step.
            if resident && !self.gpu_written.is_empty() {
                for (i, step) in self.copies.iter().enumerate().rev().take(4) {
                    let Step::GpuWriteResident(w, lo, n) = step else { break };
                    if *lo >= end || at >= lo.saturating_add(*n) {
                        break;
                    }
                    if *lo == at && *n == len && std::sync::Arc::ptr_eq(w, shadow) {
                        if i + 1 < self.copies.len() {
                            self.copies[i..].rotate_left(1);
                            self.write_revision += 1;
                        }
                        return;
                    }
                }
            }

            let key = (std::sync::Arc::as_ptr(shadow) as usize, at, len);
            let stamp = self.gpu_written.entry(key).or_insert((0, resident));
            if stamp.0 != 0 && stamp.1 == resident {
                // Each revision appends one write or moves one to the back.
                // Thus all changes since the stamp are among the last N writes.
                let mut remaining = self.write_revision - stamp.0;
                if remaining == 0 {
                    return;
                }
                for step in self.copies.iter().rev() {
                    if let Step::GpuWrite(w, lo, n) | Step::GpuWriteResident(w, lo, n) = step {
                        if *lo < end && at < lo.saturating_add(*n) && !std::sync::Arc::ptr_eq(w, shadow) {
                            break;
                        }
                        remaining -= 1;
                        if remaining == 0 {
                            stamp.0 = self.write_revision;
                            return;
                        }
                    }
                }
            }
            self.write_revision += 1;
            *stamp = (self.write_revision, resident);
        }
        self.copies.push(if resident {
            Step::GpuWriteResident(shadow.clone(), at, len)
        } else {
            Step::GpuWrite(shadow.clone(), at, len)
        });
    }

    /// Holds `buffer` (`size` bytes of upload memory) until the list is
    /// reset.
    fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(buffer);
    }

    /// The steps recorded last write title memory: what was brought up to
    /// date before them is not any more.
    fn title_written(&mut self) {
        self.refreshed.clear();
        self.refreshed_last.clear();
        self.refreshed_bounds.clear();
        self.gpu_written.clear();
        self.filled.clear();
        self.filled_held.clear();
    }
    /// Clears all recorded entries while preserving heap allocations for reuse.
    fn clear(&mut self) {
        give_chunks(std::mem::take(&mut self.plane_uploads));
        give_uploads(std::mem::take(&mut self.pooled));
        // As on drop: the list's device-local scratch buffers go back to
        // the pool (`uav_pool`).
        let mut uavs = std::mem::take(&mut self.retired_uavs);
        uavs.append(&mut self.between_uavs);
        if let Some((buf, cap, _, false)) = self.placed_cbv.take() {
            uavs.push((buf, cap));
        }
        uav_pool::retire_uavs(uavs);
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
        self.copies.clear();
        self.uploads.clear();
        self.prelude_uploads.clear();
        self.upload_bytes = 0;
        self.kept.clear();
        self.bound.clear();
        self.refreshed.clear();
        self.refreshed_last.clear();
        self.refreshed_bounds.clear();
        self.pending_list_writes.clear();
        self.in_list_writes.clear();
        self.in_list_writes_bounds = None;
        self.in_list_write_seq = 0;
        self.in_list_synced.clear();
        self.gpu_written.clear();
        self.filled.clear();
        self.filled_held.clear();
        self.shared_chunks.clear();
        self.batch_writes = None;
        self.textures.clear();
        self.writes.clear();
        self.backs.clear();
        self.back_wanted.clear();
        self.texture_backs.clear();
        self.budget_zeroed = false;
        self.indirect_readable = 0;
        self.framegen_camera = Default::default();
        self.placed_written.clear();
        self.active_shared = None;
        self.summary = None;
        self.coming_bundle = None;
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.plane_uploads));
        give_uploads(std::mem::take(&mut self.pooled));
        let mut uavs = std::mem::take(&mut self.retired_uavs);
        uavs.append(&mut self.between_uavs);
        if let Some((buf, cap, _, false)) = self.placed_cbv.take() {
            uavs.push((buf, cap));
        }
        uav_pool::retire_uavs(uavs);
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
    }
}

/// Whether a queue's submissions go to the card without a wait for each
/// (`VICTORY_LATE_WAIT=1` to `3`; stage 3 by default wherever the relay is on, which it is unless `VICTORY_RELAY=0`, [`late_stage`]; off in the timing run, which
/// waits for every list on its own).
///
/// Every submission was prepared, sent, waited for and copied back before
/// the next one was looked at, so the card stood idle while we prepared
/// and we stood idle while it ran: in run 86 a frame of 446 ms is 134 ms of
/// preparing, 194 ms of waiting and 78 ms of copying back, one after the
/// other, on the one thread that submits.
///
/// With the switch a queue's submission is sent and joins a line of
/// "flights" ([`Flight`]); the thread goes on to the next one while the
/// card runs. The flights are settled together ([`Host::settle`]: one wait
/// for the card, what their shaders wrote copied back once per byte, then
/// their bottom-of-pipe writes and the fence signals behind them, in
/// order) at the next point where the title, or our own preparing, can
/// observe what they do. Those points, exactly:
///
/// 1. a synchronous submission of ours ([`Host::execute`]): a present, a
///    read-back or map of a texture, a clear or upload run at once;
/// 2. the next submission reads title memory that a flight's shaders may
///    write: a title buffer copy, a fill of upload memory, a texture's
///    memory, any step that runs code of ours on title memory
///    ([`late_blocked`]);
/// 3. the next submission refreshes a range of a host copy that a flight's
///    shaders may write, and the title wrote a page of it since it was last
///    copied ([`stale_under_flights`]): the refresh leaves such a range
///    alone until the flight's writes are back, as it always did within a
///    submission;
/// 4. a queue stands at a wait for a memory value that no flight's
///    bottom-of-pipe write is known to satisfy, at an address a flight may
///    write ([`late_met`]);
/// 5. the title blocks on a fence without an event;
/// 6. the card has run every flight (a thread of ours waits for that:
///    [`late_helper`]), or the flights hold [`late_most`] host lists.
///
/// What the title is told (bottom-of-pipe writes, fence values) is told
/// when the card has really run the work, later than before and never
/// earlier; a fence signalled on a queue while flights are in the air is
/// set behind them. A wait for a memory value that a flight's
/// bottom-of-pipe write satisfies counts as met: the waiting part goes to
/// the card behind that flight, which is the order the wait asks for.
///
/// What it assumes beyond today: memory the title rewrites between two of
/// its submissions, without waiting for the first, may be seen by the
/// first's shaders (as on the console, where the card reads title memory
/// when it runs, not when the list is submitted).
pub(crate) fn late() -> bool {
    late_stage() > 0
}

/// `VICTORY_LATE_WAIT`: 0 (off), 1, or 2 ([`late_exact`]).
fn late_stage() -> u8 {
    static STAGE: OnceLock<u8> = OnceLock::new();
    *STAGE.get_or_init(|| {
        if std::env::var_os("VICTORY_GPU_TIMING").is_some() {
            return 0;
        }
        match std::env::var("VICTORY_LATE_WAIT").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            Ok("3") => 3,
            // The relay alone: on top of stage 3.
            Err(_) if crate::shadow::relay() => 3,
            _ => 0,
        }
    })
}

/// Stage 2 of [`late`] (`VICTORY_LATE_WAIT=2`): point 3 of its list is no
/// longer a point. Where the title wrote a page that lies in a range a
/// flight's shaders may write, the bytes the title changed are found (the
/// page as it is now against what the copy held when the flight was
/// prepared) and put into the copy, and only those: what the flight's
/// shaders write beside them stays (`Shadow::merge_under_writes`). The
/// flights are settled for it only where that cannot be done: memory that
/// is not write-watched, or a copy in the card's memory with more changed
/// runs than a submission should send up one by one.
///
/// In run 92 (stage 1) this point settled the flights five times a frame
/// of twelve, each time with the card's work still to wait for: 172 ms a
/// frame of waiting were left of 200.
///
/// What differs from settling first: a byte both the title and a flight's
/// shader wrote is the title's if the shader wrote it first, the shader's
/// if it wrote it afterwards; settled first it was always the shader's.
/// The title writing a byte a shader of its own is writing is a race on
/// the console too.
fn late_exact() -> bool {
    late_stage() > 1
}

/// Stage 3 of [`late`] (`VICTORY_LATE_WAIT=3`: stage 2, and the present is
/// no longer a point where flights are settled). The copy to the back
/// buffer is sent as a flight of its own (`Host::execute_own`, a list of
/// its own for each present in the air) and the swap chain is told to
/// present behind it; the queue's call returns, and the card finishes the
/// frame while the title records the next one. What the title is told
/// about the frame (bottom-of-pipe writes, fences) is told when the card
/// has run it, by the settling thread.
///
/// What is left out with it: the look whether the presented frame is black
/// (diagnostics; it reads the frame back at once). A frame that is saved
/// or listed is presented the old way. Once every second and a half a
/// submission settles the flights all the same, for the sweep that lets
/// idle host objects go (it needs nothing in the air).
pub(crate) fn late_free_present() -> bool {
    late_stage() > 2
}

/// The sweep of [`late_free_present`] goes on with flights in the air
/// (`VICTORY_SWEEP_AHEAD=1`; off by default): no settle every second and a
/// half to make a moment with nothing in the air for it.
///
/// That settle stood the submitting thread until the card had run all it
/// was given.
///
/// Why it holds: each part of the sweep lets go only of what no list holds
/// (a list in the air keeps what it names until it is settled and reset)
/// and drops it by [`retire`], which waits for the submissions running.
/// With `VICTORY_UPCOPY_CHECK=1` the settle stays: its look needs the card
/// at rest.
fn sweep_ahead() -> bool {
    crate::prod_default!("VICTORY_SWEEP_AHEAD")
}

/// The relay's first stage (`VICTORY_RELAY=1`; the relay is on by default, at its second stage, [`relay_exact`]; it turns
/// [`late`] on at stage 3 unless `VICTORY_LATE_WAIT` says another stage,
/// and is off with it, in the timing run and with kept snapshots).
///
/// With [`late`] alone every settle does three things on the thread that
/// holds the submission lock: it waits for everything in the air, copies
/// back with the card standing, and only then goes on preparing. The frame
/// stays a relay: the card works about 242 ms of it and one thread
/// prepares, waits and copies back for about 220.
///
/// With the switch a thread of its own ([`relay_worker`]) lands flights as
/// soon as the card has run them, in the order they were sent and without
/// the submission lock: it fetches and merges what their shaders wrote to
/// copies in the card's memory, compares and merges the other copies,
/// frees the flights' ranges, and then does their read-backs, their
/// bottom-of-pipe writes and the fence signals behind them, in the line's
/// order. The submitting thread meanwhile prepares and sends the next
/// submissions. [`Host::settle`] no longer settles anything: it waits until
/// that thread has landed everything in the air, at the same points as
/// before (the list in [`late`]), so whoever can observe title memory, a
/// fence or a present still does so only after the flights before it are
/// merged.
///
/// What makes that safe is in `crate::shadow::relay` (ranges counted per
/// flight; a merge that never stores into memory the card may be writing;
/// sends to card copies numbered) and here: flights land in the order of
/// [`LINE`] by one thread, so a later flight's results never reach title
/// memory before an earlier flight's; the compare on the card stores the
/// hash it made, so each flight's compare flags exactly what changed since
/// the compare before it, however late the pieces are fetched; the fetch
/// goes to the queue under [`QUEUE_ORDER`], which says which sends of
/// title bytes the card had received when it ran.
pub(crate) fn relay() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| late_stage() > 0 && crate::shadow::relay())
}

/// The relay's second stage (`VICTORY_RELAY=2`): a submission that reads
/// title memory a flight's shaders may write (a title buffer copy, a fill
/// of upload memory, a texture) waits only until the flights that declared
/// that memory have landed, not for everything in the air; and at
/// [`late_most`] lists in the air it waits until there are fewer. At `1`
/// both wait for everything.
fn relay_exact() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Stage 2 unless `VICTORY_RELAY=1` asks for the first one (the default
    // since the walls of the first room were found drawn in every run with
    // this set and in fewer than half without it).
    *ON.get_or_init(|| relay() && std::env::var_os("VICTORY_RELAY").is_none_or(|v| v == "2"))
}

/// Whether the pieces the relay fetches from the card's memory come over the
/// card's copy queue (`VICTORY_RELAY_COPY=1`) and not over the queue that
/// draws.
///
/// On the drawing queue a fetch runs behind whatever was sent meanwhile,
/// and with the relay that is most of a frame: the thread that lands flights
/// stood 48 ms of a 120 ms frame waiting for seven fetches of 94 MB in all,
/// a few milliseconds of copying, and everything that waits for a landing
/// (the title's fences, reads of memory flights may write) waited with it.
///
/// What changes: the fetch runs when its flights are done and beside later
/// submissions, so of the sends of title bytes it is only known to have run
/// behind those its own flights ran behind (`CardPlan::sent_as`). Bytes sent
/// later are left out of the merge (`Shadow::card_merge_relay`): they are
/// the title's, newer than what the flights wrote. A later flight's bytes
/// may be in what is fetched, as before.
fn relay_copy() -> bool {
    crate::prod_default!("VICTORY_RELAY_COPY")
}

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`relay`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues hold.
static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`relay`]): who waits for that looks
/// again.
static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// With [`relay`], the order of what we put on the queue: the number of
/// sends of changed ranges to copies in the card's memory so far
/// (`Host::card_before`). Held from the taking of the ranges until their
/// list is on the queue, and while a fetch of pieces goes to the queue: a
/// fetch sent with the count at N ran behind sends 1..N and ahead of every
/// later one.
static QUEUE_ORDER: Mutex<u64> = Mutex::new(0);

/// Since the last frame-rate line, of the thread that lands flights
/// ([`relay`]): landings, flights landed, microseconds it waited for the
/// card with nothing to land, microseconds it waited for fetches of card
/// copies' pieces, microseconds of landing in all.
static RELAY_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Waits for landings given up with the line empty ([`relay_wait`]), since
/// the start.
static RELAY_IDLE_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Of the line's things in order (a flight: the value signalled on the
/// host's fence behind it; a write or a signal behind a flight: `None`):
/// how many, from the front, can be landed when the card has reached
/// `completed`: everything ahead of the first flight it has not run. A
/// later flight never lands before an earlier one, and what follows a
/// flight (its bottom-of-pipe writes, signals) never before the flight.
#[cfg_attr(not(test), allow(dead_code))]
fn landable(line: &[Option<u64>], completed: u64) -> usize {
    line.iter().position(|f| f.is_some_and(|f| f > completed)).unwrap_or(line.len())
}

/// Pure prefix selector for early-signaling pure-read / present flights in
/// `relay_land`: given `kinds` (`None` = `Late::Write`/`Late::Signal`,
/// `Some(false)` = `Late::Run` with zero pending GPU->CPU writebacks,
/// `Some(true)` = `Late::Run` with card/buffer/texture writebacks), returns
/// the length of the leading no-writeback prefix that can be landed and
/// signalled BEFORE `relay_card_back` blocks on a later writeback flight.
/// Returns `0` when there is no trailing writeback flight or no leading
/// write/signal to unblock, preserving strict FIFO fence ordering.
fn early_signal_prefix(kinds: &[Option<bool>]) -> usize {
    let prefix = kinds.iter().take_while(|k| !matches!(k, Some(true))).count();
    if prefix > 0 && prefix < kinds.len() && kinds[..prefix].iter().any(Option::is_none) {
        prefix
    } else {
        0
    }
}

/// Zero-alloc predicate matching [`collect_flagged_range`]: returns `true`
/// iff at least one piece in `span` is flagged in `differs` (or wanted by
/// `suspects`).
fn range_has_flagged(
    span: FlaggedSpan,
    differs: &[u32],
    suspects: Option<&torn::Suspects>,
) -> bool {
    if !span.compared {
        return span.pieces > 0;
    }
    let start = span.at as usize;
    let count = span.pieces as usize;
    if start + count <= differs.len() {
        let slice = &differs[start..start + count];
        return match suspects.filter(|s| !s.is_empty()) {
            None => slice.iter().any(|&d| torn::flagged(d)),
            Some(s) => slice
                .iter()
                .enumerate()
                .any(|(p, &d)| s.wanted((span.id, span.first + p as u32), torn::flagged(d))),
        };
    }
    (0..span.pieces).any(|p| {
        let flagged = differs.get((span.at + p) as usize).is_none_or(|&d| torn::flagged(d));
        suspects.map_or(flagged, |s| s.wanted((span.id, span.first + p), flagged))
    })
}

/// Wave 11 Rank #1 Layer 2: lazy `PAGE_NOACCESS` GPU-resident piece tracking
/// for `BESIDE` physical-page views, plus permanent fault-once `CPU_EAGER_SET`
/// promotion and a dedicated deadlock-free `LAZY_FETCH` Copy-Queue readback.
struct LazyPiece {
    shadow: std::sync::Weak<crate::shadow::Shadow>,
    shadow_id: u64,
    piece: u32,
    off_lo: usize,
    off_hi: usize,
    title_lo: usize,
}

const LAZY_PIECE_BYTES: usize = 64 << 10;

static CPU_EAGER_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CPU_EAGER_SET: OnceLock<std::sync::RwLock<std::collections::HashSet<(u64, u32)>>> = OnceLock::new();
static GPU_RESIDENT_BLOCKS: OnceLock<
    std::sync::RwLock<std::collections::HashMap<usize, LazyPiece, std::hash::BuildHasherDefault<AddressHash>>>,
> = OnceLock::new();
/// `[0]` = lazy-skipped pieces, `[1]` = VEH fault-materialized pieces, `[2]` = promoted eager keys.
static LAZY_STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn cpu_eager_set() -> &'static std::sync::RwLock<std::collections::HashSet<(u64, u32)>> {
    CPU_EAGER_SET.get_or_init(|| std::sync::RwLock::new(std::collections::HashSet::new()))
}

fn gpu_resident_blocks()
-> &'static std::sync::RwLock<std::collections::HashMap<usize, LazyPiece, std::hash::BuildHasherDefault<AddressHash>>> {
    GPU_RESIDENT_BLOCKS.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::default()))
}

#[inline]
fn is_cpu_eager(shadow_id: u64, piece: u32) -> bool {
    CPU_EAGER_COUNT.load(Ordering::Acquire) != 0
        && cpu_eager_set()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(shadow_id, piece))
}

fn promote_cpu_eager(shadow_id: u64, piece: u32) {
    let mut set = cpu_eager_set().write().unwrap_or_else(|e| e.into_inner());
    if set.insert((shadow_id, piece)) {
        CPU_EAGER_COUNT.store(set.len(), Ordering::Release);
        LAZY_STATS[2].fetch_add(1, Ordering::Relaxed);
    }
}

/// Independent opt-in switch for Layer 2 `BESIDE` `PAGE_NOACCESS` lazy parking
/// (`VICTORY_LAZY_BACK_BESIDE=1`, default OFF — Layer 1 `WC_NO_BACK_MIN_KB=64` +
/// `GPU_RESIDENT_MAP` + Layer 3 `LearnedPieces` remain default ON via `VICTORY_LAZY_BACK`).
#[inline]
fn lazy_back_beside() -> bool {
    crate::shadow::lazy_back() && crate::asked_for!("VICTORY_LAZY_BACK_BESIDE")
}

static HWRT_SOURCE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static HWRT_SOURCE_BLOCKS: OnceLock<
    std::sync::RwLock<std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>>,
> = OnceLock::new();

fn hwrt_source_blocks()
-> &'static std::sync::RwLock<std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>> {
    HWRT_SOURCE_BLOCKS.get_or_init(|| std::sync::RwLock::new(std::collections::HashSet::default()))
}

#[inline]
fn is_hwrt_source_block(block_va: usize) -> bool {
    HWRT_SOURCE_COUNT.load(Ordering::Acquire) != 0
        && hwrt_source_blocks()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&block_va)
}

/// Wave 11B-2: marks 64 KiB blocks in `[lo, hi)` as CPU-read HWRT geometry
/// source ranges so `stage_lazy_piece` never stamps `PAGE_NOACCESS` on them,
/// and materializes any already-parked block in `[lo, hi)` once.
pub(crate) fn mark_hwrt_source_range(lo: usize, hi: usize) {
    if lo >= hi || (!cfg!(test) && !lazy_back_beside()) {
        return;
    }
    let first = lo & !(LAZY_PIECE_BYTES - 1);
    let mut b = first;
    let mut added_any = false;
    while b < hi {
        if !is_hwrt_source_block(b) {
            let mut set = hwrt_source_blocks().write().unwrap_or_else(|e| e.into_inner());
            if set.insert(b) {
                HWRT_SOURCE_COUNT.store(set.len(), Ordering::Release);
                added_any = true;
            }
        }
        let Some(next) = b.checked_add(LAZY_PIECE_BYTES) else {
            break;
        };
        b = next;
    }
    if added_any {
        crate::watch::materialize_gpu_resident_range(lo, hi);
    }
}

/// Returns `true` iff `block_va` (64 KiB aligned) is currently parked as
/// GPU-resident and owned by `shadow_id`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_gpu_resident_owner(block_va: usize, shadow_id: u64) -> bool {
    let Some(blocks) = GPU_RESIDENT_BLOCKS.get() else {
        return false;
    };
    blocks
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&block_va)
        .is_some_and(|e| e.shadow_id == shadow_id)
}

/// Dedicated deadlock-free Copy-Queue readback engine for Layer 2 VEH fault
/// materialization. Shares ZERO locks with `Host::submitted`, `relay::LINE`,
/// `RelayFetch`, or `Shadow::copy_lock`.
struct LazyFetch {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: HANDLE,
    fence_val: u64,
    readback: ID3D12Resource,
    mapped: *const u8,
}

// SAFETY: `LazyFetch` is guarded by a `Mutex` and its D3D12 objects + Win32
// event handle are exclusively used under that lock.
unsafe impl Send for LazyFetch {}

impl LazyFetch {
    fn create(device: &ID3D12Device) -> Option<Self> {
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COPY,
            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: valid D3D12 Copy-Queue, allocator, list, fence, event, and
        // 64 KiB `READBACK` buffer creation on live `device`.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&queue_desc).ok()?;
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).ok()?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None).ok()?;
            let _ = list.Close();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: LAZY_PIECE_BYTES as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut readback: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .ok()?;
            let readback = readback?;
            let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).ok()?;
            Some(Self {
                queue,
                allocator,
                list,
                fence,
                event,
                fence_val: 0,
                readback,
                mapped: ptr.cast(),
            })
        }
    }

    fn fetch_piece(&mut self, src: &ID3D12Resource, src_off: u64, len: usize) -> Option<&[u8]> {
        if len == 0 || len > LAZY_PIECE_BYTES {
            return None;
        }
        // SAFETY: `self` is exclusively locked; `src` is a live GPU buffer
        // whose writing flight has already completed its main-queue GPU fence.
        unsafe {
            self.allocator.Reset().ok()?;
            self.list.Reset(&self.allocator, None).ok()?;
            self.list.CopyBufferRegion(&self.readback, 0, src, src_off, len as u64);
            self.list.Close().ok()?;
            let cmd: ID3D12CommandList = self.list.cast().ok()?;
            crate::residency::execute_command_lists(&self.queue, &[Some(cmd)]);
            self.fence_val += 1;
            self.queue.Signal(&self.fence, self.fence_val).ok()?;
            wait_fence_checked(host().map(|h| &h.device), &self.fence, self.fence_val, self.event, "lazy_fetch_piece")
                .ok()?;
            Some(std::slice::from_raw_parts(self.mapped, len))
        }
    }
}

static LAZY_FETCH: Mutex<Option<LazyFetch>> = Mutex::new(None);

/// Returns `Some((block_va, off_lo, off_hi))` iff `(shadow, piece)` is eligible
/// for Layer 2 lazy `PAGE_NOACCESS` GPU-residency (`BESIDE` physical-page view
/// ONLY, carded, not yet in `CPU_EAGER_SET`, not in `suspects`).
fn is_lazy_eligible(
    shadow: &std::sync::Arc<crate::shadow::Shadow>,
    piece: u32,
    span: &crate::shadow::CardSpan,
    suspects: Option<&torn::Suspects>,
) -> Option<(usize, usize, usize)> {
    if !lazy_back_beside() || upcheck::on() || !shadow.carded() {
        return None;
    }
    if is_cpu_eager(shadow.id(), piece) {
        return None;
    }
    if suspects.is_some_and(|s| s.wanted((shadow.id(), piece), false)) {
        return None;
    }
    let p = piece.checked_sub(span.first)?;
    let (lo, hi) = shadow.card_piece(span, p);
    if lo >= hi {
        return None;
    }
    let title_lo = shadow.span().0 as usize + lo;
    let title_hi = shadow.span().0 as usize + hi;
    let block_va = title_lo & !(LAZY_PIECE_BYTES - 1);
    if title_hi > block_va + LAZY_PIECE_BYTES {
        return None;
    }
    if is_hwrt_source_block(block_va) {
        return None;
    }
    crate::inplace::beside_page(block_va)?;
    Some((block_va, lo, hi))
}

/// Stages a flagged `BESIDE` piece as GPU-resident (`GPU_RESIDENT_BLOCKS` +
/// `GPU_RESIDENT_MAP`), appending `block_va` to `pending_blocks` ONLY if it is
/// not already `PAGE_NOACCESS` so the caller can protect contiguous runs via
/// ONE coalesced `watch::mark_gpu_resident_blocks(&pending_blocks)` call.
fn stage_lazy_piece(
    shadow: &std::sync::Arc<crate::shadow::Shadow>,
    piece: u32,
    span: &crate::shadow::CardSpan,
    suspects: Option<&torn::Suspects>,
    pending_blocks: &mut Vec<usize>,
) -> bool {
    let Some((block_va, off_lo, off_hi)) = is_lazy_eligible(shadow, piece, span, suspects) else {
        return false;
    };
    let title_lo = shadow.span().0 as usize + off_lo;
    let title_hi = shadow.span().0 as usize + off_hi;
    {
        let mut blocks = gpu_resident_blocks().write().unwrap_or_else(|e| e.into_inner());
        blocks.insert(
            block_va,
            LazyPiece {
                shadow: std::sync::Arc::downgrade(shadow),
                shadow_id: shadow.id(),
                piece,
                off_lo,
                off_hi,
                title_lo,
            },
        );
    }
    crate::shadow::gpu_resident_record(shadow, title_lo, title_hi);
    if !crate::watch::is_gpu_resident(block_va) {
        pending_blocks.push(block_va);
    }
    LAZY_STATS[0].fetch_add(1, Ordering::Relaxed);
    true
}

/// Layer 2 VEH materializer callback registered with `watch.rs`. Called under
/// `watch`'s per-shard `LAZY_LOCK` while `block_va` (and all aliases) remain
/// `PAGE_NOACCESS`: DMA-reads the 64 KiB piece from VRAM via the deadlock-free
/// `LAZY_FETCH` Copy-Queue, merges into `inplace::beside_page(block_va)`, and
/// permanently promotes `(shadow_id, piece)` to `CPU_EAGER_SET`.
pub(crate) fn materialize_gpu_resident_block(block_va: usize) {
    let entry = gpu_resident_blocks()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&block_va);
    crate::shadow::gpu_resident_invalidate_range(block_va, block_va + LAZY_PIECE_BYTES);
    let Some(entry) = entry else {
        return;
    };
    promote_cpu_eager(entry.shadow_id, entry.piece);
    let Some(shadow) = entry.shadow.upgrade() else {
        return;
    };
    let Some((beside_va, _)) = crate::inplace::beside_page(block_va) else {
        return;
    };
    let beside_ptr = beside_va as *mut u8;
    let Some(host) = host_made() else {
        return;
    };
    let mut fetch_guard = LAZY_FETCH.lock().unwrap_or_else(|e| e.into_inner());
    let fetch = match fetch_guard.as_mut() {
        Some(f) => f,
        None => {
            *fetch_guard = LazyFetch::create(&host.device);
            let Some(f) = fetch_guard.as_mut() else {
                return;
            };
            f
        }
    };
    let len = entry.off_hi.saturating_sub(entry.off_lo);
    if let Some(gpu_bytes) = fetch.fetch_piece(&shadow.buffer, entry.off_lo as u64, len) {
        let block_off = entry.title_lo.saturating_sub(block_va);
        // SAFETY: `beside_ptr` is a valid writable 64 KiB `beside_page` alias
        // and `watch`'s `LAZY_LOCK` keeps `block_va` `PAGE_NOACCESS`.
        unsafe {
            shadow.lazy_merge_into_beside(entry.off_lo, gpu_bytes, beside_ptr, block_off);
        }
        LAZY_STATS[1].fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether `flight` has any GPU->CPU card/buffer/texture writeback work that
/// must complete before following `Late::Write`/`Late::Signal` items fire.
///
/// Inspects the already-completed `CARD_SHARED.differs` dwords in SysRAM so
/// pure-upload, 0-changed, or Layer-2 lazy-only `CardPlan` flights do NOT block
/// leading fence signals behind a later flight's Copy-Queue DMA + CPU merge.
fn flight_needs_writeback(
    flight: &Flight,
    differs: Option<&[u32]>,
    suspects: Option<&torn::Suspects>,
) -> bool {
    if flight.order.iter().any(|&i| !flight.lists[i].host().deferred().texture_backs.is_empty()) {
        return true;
    }
    if flight.back.iter().any(|(shadow, _)| !shadow.carded()) {
        return true;
    }
    if let Some(plan) = &flight.card {
        if upcheck::on() {
            return true;
        }
        let Some(differs) = differs else {
            return true;
        };
        let lazy_on = lazy_back_beside();
        let mut probe: Vec<(usize, u32)> = Vec::new();
        for r in plan.ranges.iter().filter(|r| !r.picked) {
            let span = FlaggedSpan {
                copy: std::sync::Arc::as_ptr(&r.shadow) as usize,
                id: r.shadow.id(),
                first: r.span.first,
                pieces: r.span.pieces,
                at: r.at,
                compared: r.compared,
            };
            if !range_has_flagged(span, differs, suspects) {
                continue;
            }
            if !lazy_on {
                return true;
            }
            probe.clear();
            collect_flagged_range(
                &mut probe,
                FlaggedSpan {
                    copy: std::sync::Arc::as_ptr(&r.shadow) as usize,
                    id: r.shadow.id(),
                    first: r.span.first,
                    pieces: r.span.pieces,
                    at: r.at,
                    compared: r.compared,
                },
                differs,
                suspects,
            );
            for &(_, piece) in &probe {
                if is_lazy_eligible(&r.shadow, piece, &r.span, suspects).is_none() {
                    return true;
                }
            }
        }
    }
    false
}

/// For one plan of copies in the card's memory, with [`relay`]: `flags`
/// holds, for every piece of every range of the plan, the copy, the
/// piece's number in the copy and whether the compare flagged it there (or
/// did not run). The pieces to fetch, under whichever range, in order: all
/// of them flagged under any. Two ranges of a plan may hold parts of the same
/// 64 KiB piece; the compare hashes the whole piece for each and stores
/// the hash, so the second of them may find it stored already and not
/// flag it.
#[cfg(test)]
fn flagged_pieces(flags: &[(usize, u32, bool)]) -> Vec<(usize, u32)> {
    let mut pieces: Vec<(usize, u32)> = flags.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect();
    pieces.sort_unstable();
    pieces.dedup();
    pieces
}

struct FlaggedSpan {
    copy: usize,
    id: u64,
    first: u32,
    pieces: u32,
    at: u32,
    compared: bool,
}

fn collect_flagged_range(
    out: &mut Vec<(usize, u32)>,
    span: FlaggedSpan,
    differs: &[u32],
    suspects: Option<&torn::Suspects>,
) {
    if !span.compared {
        out.extend((0..span.pieces).map(|p| (span.copy, span.first + p)));
        return;
    }
    let start = span.at as usize;
    let count = span.pieces as usize;
    if start + count <= differs.len() {
        let slice = &differs[start..start + count];
        match suspects.filter(|s| !s.is_empty()) {
            None => {
                for (p, &d) in slice.iter().enumerate() {
                    if torn::flagged(d) {
                        out.push((span.copy, span.first + p as u32));
                    }
                }
            }
            Some(s) => {
                for (p, &d) in slice.iter().enumerate() {
                    if s.wanted((span.id, span.first + p as u32), torn::flagged(d)) {
                        out.push((span.copy, span.first + p as u32));
                    }
                }
            }
        }
        return;
    }
    for p in 0..span.pieces {
        let flagged = differs.get((span.at + p) as usize).is_none_or(|&d| torn::flagged(d));
        let wanted = suspects.map_or(flagged, |s| s.wanted((span.id, span.first + p), flagged));
        if wanted {
            out.push((span.copy, span.first + p));
        }
    }
}

fn flagged_in_range(fetched: &[(usize, u32)], copy: usize, first: u32, pieces: u32) -> &[(usize, u32)] {
    if fetched.is_empty() || pieces == 0 {
        return &[];
    }
    let end = first.saturating_add(pieces);
    let lo = fetched.partition_point(|&(c, p)| c < copy || (c == copy && p < first));
    let mut hi = lo;
    while hi < fetched.len() && fetched[hi].0 == copy && fetched[hi].1 < end {
        hi += 1;
    }
    &fetched[lo..hi]
}

#[cfg(test)]
#[path = "../tests/unit/host/relay_tests.rs"]
mod relay_tests;

mod flight;
#[cfg(feature = "diagnostics")]
pub(crate) use flight::wide_write;
pub use flight::{land_before_remap, written_hull_may_overlap};
pub(crate) use flight::{JOIN_STOP, WHY_SYNC, async_present_enabled_for, flights_in_air, joinable, joins, late_met, late_met_known, late_signal, note_title_memory_remapped, off_line, publish_present, settle_for_fence, settle_for_present, settle_now, wait_direct_fence, wait_direct_queue_idle, wait_fence_on_host, wait_published_sent, will_meet};
#[allow(unused_imports)]
use flight::*;
pub(crate) use flight::send_present_pace_on;

pub(crate) mod aside;
mod frame_log;
#[cfg(test)]
#[path = "../tests/unit/host/bus.rs"]
mod bus;
mod card_const;
mod card_steps;
mod cross;
mod fedscatter;
#[cfg(feature = "diagnostics")]
pub(crate) mod indirects;
mod font;
pub mod hud;
mod live_config;
pub(crate) mod markers;
#[cfg(test)]
#[path = "../tests/unit/host/membench.rs"]
mod membench;
pub(crate) mod place;
mod pacing;
mod recorder;
mod recycle;

/// A buffer of at least `size` bytes for one recording of a list: taken
/// again from [`recycle`] (`VICTORY_BUFFER_POOL=1`) or made by `make`. Its
/// bytes may be another recording's: for callers that write all they read.
fn recycled(
    kind: recycle::Kind,
    size: u64,
    make: impl FnOnce(u64) -> Option<(ID3D12Resource, *mut u8)>,
) -> Option<(ID3D12Resource, *mut u8)> {
    let Some(class) = recycle::class(size).filter(|_| recycle::on()) else {
        return make(size);
    };
    if let Some(taken) = recycle::take(kind, class) {
        return Some(taken);
    }
    let (buffer, data) = make(class)?;
    recycle::keep(kind, class, &buffer, data);
    Some((buffer, data))
}
mod send;
pub(crate) use send::goes_as_words;
mod torn;
#[cfg(feature = "diagnostics")]
mod traffic;
pub(crate) mod upcheck;
mod uav_pool;
#[cfg(feature = "diagnostics")]
mod stamps;
#[cfg(feature = "diagnostics")]
pub(crate) use stamps::{timeline_ready, timeline_restart, timeline_stamps};

#[cfg(test)]
#[path = "../tests/unit/host/late_tests.rs"]
mod late_tests;

/// Whether a title buffer copy that continues the one recorded before it
/// in its list becomes one step with it (`VICTORY_JOIN_COPIES=1`; off by
/// default).
///
/// Each copy is done at submission through the kernel, which reports a
/// page that is not there instead of faulting (`copy_mapped`), tells the
/// write watch and the guards, and ends the refreshes gathered so far: a
/// call into the kernel for some 480 bytes, 14,042 times a frame in run 86
/// (6.8 MB; "moves 19 ms" with the refreshes' own reads). How many of them
/// continue the one before is counted either way and said on its own line
/// with the frame rate; the switch is worth that many kernel calls.
///
/// Joined, the same bytes move: [`continues`] joins only copies whose
/// ranges, taken together, do not overlap, and nothing is recorded between
/// two steps that follow each other. What differs: a page that is not
/// mapped now fails the joined copy as a whole (it then goes page by page,
/// zeros for what cannot be read, as a single copy does), where before
/// only the copy that held it did.
fn join_copies() -> bool {
    crate::prod_default!("VICTORY_JOIN_COPIES")
}

/// Since the last frame-rate line: title buffer copies recorded, and those
/// that continue the one before ([`join_copies`]).
static COPIES_JOINED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether the copy `next` (destination, source, bytes) goes on exactly
/// where `last` ended, source and destination both, and the two as one do
/// not overlap (source over destination): then one copy of both moves the
/// bytes the two would move in turn.
fn continues(last: (usize, usize, usize), next: (usize, usize, usize)) -> bool {
    let ((d, s, n), (dst, src, len)) = (last, next);
    let Some(all) = n.checked_add(len) else {
        return false;
    };
    d.checked_add(n) == Some(dst)
        && s.checked_add(n) == Some(src)
        && (d.checked_add(all).is_some_and(|end| end <= s) || s.checked_add(all).is_some_and(|end| end <= d))
}

/// See [`HostList::defer_gpu_write`].
pub(crate) fn declare_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DECLARE_ONCE").map_or(true, |v| v != "0"))
}

#[derive(Default)]
struct DeclaredScratch {
    places: ByCopy<usize>,
    seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
}

thread_local! {
    /// Empty tables reused by consecutive collections on this thread.
    static SPARE_DECLARED: std::cell::Cell<Option<DeclaredScratch>> = const { std::cell::Cell::new(None) };
}

/// The ranges the shaders of `runs` may write, per host copy, as declared.
/// One list's lock at a time: a submission may name a list twice.
fn declared_writes(runs: &[&HostList]) -> Vec<Declared> {
    let mut back: Vec<Declared> = Vec::new();
    let mut scratch = SPARE_DECLARED.take().unwrap_or_default();
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::GpuWrite(shadow, address, len) = step {
                let key = std::sync::Arc::as_ptr(shadow) as usize;
                if !scratch.seen.insert((key, *address, *len)) {
                    continue;
                }
                let i = *scratch.places.entry(key).or_insert_with(|| {
                    back.push((shadow.clone(), Vec::new()));
                    back.len() - 1
                });
                back[i].1.push((*address, *address + *len));
            }
        }
    }
    scratch.places.clear();
    scratch.seen.clear();
    SPARE_DECLARED.set(Some(scratch));
    back
}

/// The walls trace (`VICTORY_WALLS_TRACE=1` or `2`; off by default): log
/// lines that say what the title's CPU was given while it decided whether
/// the camera is in a room. The values of the small read-backs
/// ([`read_backs`]), the frame's main pass by scissor rectangle with its
/// culling dispatches (`draw.rs`, `walls_census`), the shader-written
/// buffers merged into title memory (`shadow.rs`, `walls_merged`), host
/// copies found stale after their refresh (`shadow.rs`; only with
/// `VICTORY_REFRESH_CHECK=1` as well: it costs about 100 ms a frame), and, in the
/// runtime, the read requests that fail (with 2: every request).
pub(crate) fn walls_trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WALLS_TRACE").is_some_and(|v| v == "1" || v == "2"))
}

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`late`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
fn read_backs(list: &HostList) {
    // Textures shaders wrote that the title reads on the CPU
    // ([`crate::texback`]).
    for back in &list.deferred().texture_backs {
        crate::texback::land(back);
    }
    for (buffer, at, [row, rows, pitch]) in &list.deferred().backs {
        let stride = row.next_multiple_of(256);
        let needed = rows.saturating_sub(1) * stride + *row;
        if needed > buffer.capacity() as usize {
            continue;
        }
        let from = buffer.data();
        // SAFETY: a persistently mapped read-back buffer of ours, written by
        // the list that has run; the title's destination holds every row
        // (checked when the copy was recorded).
        unsafe {
            for line in 0..*rows {
                std::ptr::copy_nonoverlapping(from.add(line * stride), (*at as *mut u8).add(line * pitch), *row);
            }
            if *rows > 0 && *row > 0 {
                let len = (*rows - 1).saturating_mul(*pitch).saturating_add(*row);
                crate::watch::landed_direct_range(*at, len);
            }
            // The walls trace: what the title is handed (one row of at
            // most 24 values: its 5x1 and 1x1 float targets).
            if walls_trace() && *rows == 1 && *row <= 96 {
                let mut values = [0f32; 24];
                std::ptr::copy_nonoverlapping(from, values.as_mut_ptr().cast::<u8>(), *row & !3);
                tracing::info!(
                    frame = crate::frame::current(),
                    to = format_args!("{:#x}", *at),
                    bytes = *row,
                    values = ?&values[..*row / 4],
                    "walls trace: a read-back lands in title memory"
                );
            }
        }
    }
}

/// After the card ran what declared `back`: what shaders wrote there goes
/// into title memory, and the ranges are done with.
fn hand_back(back: &[Declared]) {
    if crate::shadow::wide_back() {
        // Every range first (the pieces that differ, found on several
        // threads), then the merges, in order, as below.
        let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
        for (shadow, declared) in back {
            if shadow.carded() {
                continue;
            }
            let mut sorted = declared.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
        }
        #[cfg(feature = "diagnostics")]
        let scanning = std::time::Instant::now();
        let found = crate::shadow::find_all(&work);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
        for ((shadow, from, to), found) in work.iter().zip(found) {
            let written = shadow.copy_back_with(*from, to - from, Some(found));
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written);
        }
        for (shadow, declared) in back {
            shadow.copy_back_done(declared);
        }
        return;
    }
    for (shadow, declared) in back {
        if shadow.carded() {
            // Done before (`Host::card_back`).
            shadow.copy_back_done(declared);
            continue;
        }
        // Each byte compared once: the world declares dozens of views
        // of its 174 MB heap that overlap almost entirely, and comparing
        // every one whole was gigabytes a frame (0.3-0.5 s) for the few
        // MB shaders wrote. Only ranges that overlap or touch are
        // joined: what lies between two was not given to shaders (the
        // snapshot does not hold it).
        let mut sorted = declared.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        for (from, to) in spans {
            let written = shadow.copy_back(from, to - from);
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
        }
        shadow.copy_back_done(declared);
    }
}

impl Host {
    /// Whether the host runs mesh shaders at shader model 6.6 (translated
    /// mesh shaders need both); logged once.
    pub(crate) fn mesh_shaders(&self) -> bool {
        static MESH: OnceLock<bool> = OnceLock::new();
        *MESH.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
                HighestShaderModel: D3D_SHADER_MODEL_6_6,
            };
            // SAFETY: each query writes its own structure of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS7,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
                    && self
                        .device
                        .CheckFeatureSupport(
                            D3D12_FEATURE_SHADER_MODEL,
                            (&raw mut model).cast(),
                            size_of_val(&model) as u32,
                        )
                        .is_ok()
            };
            let mesh = ok
                && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
                && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
            tracing::info!(mesh, "host mesh shader support");
            mesh
        })
    }

    /// Whether the host GPU supports the depth bounds test; logged once.
    pub(crate) fn depth_bounds(&self) -> bool {
        static BOUNDS: OnceLock<bool> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS2,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.DepthBoundsTestSupported.as_bool();
            tracing::info!(supported, "host depth bounds support");
            supported
        })
    }

    /// Whether the adapter supports D3D12 relaxed format casting (`ID3D12Device10::CreateCommittedResource3`),
    /// allowing `R32_UINT`/`R32_TYPELESS` UAVs to be sampled zero-copy as `R9G9B9E5_SHAREDEXP`.
    pub(crate) fn relaxed_format_casting(&self) -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS12,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.RelaxedFormatCastingSupported.as_bool();
            tracing::info!(supported, "host relaxed format casting support");
            supported
        })
    }

    /// A new list, open for recording.
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list_typed(false);
        LISTS[0].fetch_add(1, Ordering::Relaxed);
        // (May shrink while a list is made, on another thread's account:
        // added as it is, the sum is what counts.)
        #[cfg(feature = "diagnostics")]
        LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::HostLists, 1);
            add(C::HostListNs, started.elapsed().as_nanos() as u64);
        }
        list
    }

    /// A new `D3D12_COMMAND_LIST_TYPE_COMPUTE` list, open for recording
    /// (`VICTORY_ASYNC_COMPUTE=1`).
    pub(crate) fn new_compute_list(&self) -> Option<HostList> {
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list_typed(true).ok();
        if list.is_some() {
            LISTS[0].fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::HostLists, 1);
                add(C::HostListNs, started.elapsed().as_nanos() as u64);
            }
        }
        list
    }

    /// An allocator and a closed list for a prelude.
    fn make_prelude(&self) -> Option<Prelude> {
        // SAFETY: plain object creation.
        let made: windows::core::Result<Prelude> = unsafe {
            (|| {
                let allocator: ID3D12CommandAllocator =
                    self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList =
                    self.device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                if dred_on() || dred_light() {
                    static NUM: AtomicU32 = AtomicU32::new(0);
                    let n = NUM.fetch_add(1, Ordering::Relaxed);
                    name(&list, || format!("victory prelude list {n}"));
                }
                list.Close()?;
                Ok((allocator, list))
            })()
        };
        LISTS[1].fetch_add(1, Ordering::Relaxed);
        match made {
            Ok(prelude) => {
                PRELUDES_ALIVE.fetch_add(1, Ordering::Relaxed);
                Some(prelude)
            }
            Err(e) => {
                tracing::warn!(error = %e, "no host list for a prelude");
                None
            }
        }
    }

    fn make_list_typed(&self, is_compute: bool) -> windows::core::Result<HostList> {
        let list_type = if is_compute {
            D3D12_COMMAND_LIST_TYPE_COMPUTE
        } else {
            D3D12_COMMAND_LIST_TYPE_DIRECT
        };
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(list_type)?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                list_type,
                &allocator,
                None,
            )?;
            let prelude = Mutex::new(None);
            #[cfg(feature = "diagnostics")]
            let notes = std::sync::Arc::<Mutex<Vec<Note>>>::default();
            let pipelines = std::sync::Arc::<Mutex<std::collections::BTreeSet<String>>>::default();
            #[cfg(feature = "diagnostics")]
            let indirects = indirects::Shared::default();
            #[cfg(feature = "diagnostics")]
            if dred_on() || dred_light() {
                static NUMBER: AtomicU32 = AtomicU32::new(0);
                let number = NUMBER.fetch_add(1, Ordering::Relaxed);
                name(&list, || format!("victory host list {number}"));
                let mut all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                if number.is_multiple_of(256) {
                    all.retain(|_, l| l.0.strong_count() > 0);
                }
                all.insert(
                    number,
                    (
                        std::sync::Arc::downgrade(&notes),
                        std::sync::Arc::downgrade(&pipelines),
                        std::sync::Arc::downgrade(&indirects),
                    ),
                );
            }
            // The list is open and empty: its run is timed from here.
            let meter_kind = if is_compute {
                crate::cardmeter::Kind::ComputeLists
            } else {
                crate::cardmeter::Kind::Lists
            };
            let meter = crate::cardmeter::begin(&list, meter_kind);
            #[cfg(feature = "diagnostics")]
            let wbi_list = AtomicU32::new(wbi::alloc_and_begin_list(&list));
            let list6 = list.cast::<ID3D12GraphicsCommandList6>().ok();
            let list7 = self
                .enhanced_barriers()
                .then(|| list.cast::<ID3D12GraphicsCommandList7>().ok())
                .flatten();
            Ok(HostList {
                allocator: Mutex::new((allocator, now_ms())),
                list,
                is_compute,
                list6,
                list7,
                deferred: Mutex::default(),
                scratch: Mutex::default(),
                shared_scratch: Mutex::new(Scratch::shared()),
                states: Mutex::default(),
                enhanced_stated: Mutex::default(),
                enhanced_keep: Mutex::default(),
                pending_barriers: Mutex::default(),
                synced_twins: Mutex::default(),
                card_const: Mutex::default(),
                card_const_scatter: Mutex::default(),
                has_card_const: std::sync::atomic::AtomicBool::new(false),
                has_card_scatter: std::sync::atomic::AtomicBool::new(false),
                has_enhanced: std::sync::atomic::AtomicBool::new(false),
                has_pending_barriers: std::sync::atomic::AtomicBool::new(false),
                tex_write_epoch: AtomicU32::new(0),
                tlas_epoch: AtomicU32::new(0),
                twins: Mutex::default(),
                has_prelude_uploads: std::sync::atomic::AtomicBool::new(false),
                has_twins: std::sync::atomic::AtomicBool::new(false),
                has_prelude: std::sync::atomic::AtomicBool::new(false),
                has_coming: std::sync::atomic::AtomicBool::new(false),
                prelude,
                pipelines,
                #[cfg(feature = "diagnostics")]
                indirects,
                budget: OnceLock::new(),
                card_budget: OnceLock::new(),
                indirect_args: Mutex::default(),
                batch_args: Mutex::default(),
                coming: Mutex::default(),
                epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
                write_epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
                root_bind_epoch: std::sync::atomic::AtomicU64::new(0),
                pass_state: std::sync::atomic::AtomicBool::new(false),
                reset_gen: std::sync::atomic::AtomicU64::new(next_epoch()),
                refresh_gen: std::sync::atomic::AtomicU64::new(next_epoch()),
                has_pending_writes: std::sync::atomic::AtomicBool::new(false),
                has_in_list_writes: std::sync::atomic::AtomicBool::new(false),
                batch_write_state: std::sync::atomic::AtomicU8::new(0),
                title_calls: std::sync::atomic::AtomicU64::new(0),
                last_reset_calls: std::sync::atomic::AtomicU64::new(0),
                has_placed: std::sync::atomic::AtomicBool::new(false),
                upscale: std::sync::atomic::AtomicU64::new(0),
                hudless: std::sync::atomic::AtomicU64::new(0),
                left_open: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
                mesh_bound: std::sync::atomic::AtomicBool::new(false),
                rests: std::sync::atomic::AtomicU64::new(0),
                _alive: Counted::new(),
                meter: Mutex::new(meter),
                pipeline_meter: Mutex::new(crate::cardmeter::Span::NONE),
                marker_open: std::sync::atomic::AtomicBool::new(false),
                op_ring: list_ops::OpRing::new(),
                #[cfg(feature = "diagnostics")]
                notes,
                #[cfg(feature = "diagnostics")]
                stamps: OnceLock::new(),
                #[cfg(feature = "diagnostics")]
                wbi_list,
                #[cfg(feature = "diagnostics")]
                wbi_ops: Mutex::default(),
            })
        }
    }

    /// The card's clock ([`CARD_CLOCK_US`]), made at the first send.
    fn card_clock(&self) -> Option<&'static CardClock> {
        static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
        static WATCH: std::sync::Once = std::sync::Once::new();
        let clock = CLOCK
            .get_or_init(|| {
                // SAFETY: a plain fence on our device.
                let fence = unsafe { self.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
                Some(CardClock {
                    fence,
                    state: Mutex::new(CardClockState::new()),
                    sent: std::sync::Condvar::new(),
                    present_start_us: std::sync::atomic::AtomicU64::new(u64::MAX),
                    present_start_worked: std::sync::atomic::AtomicU64::new(0),
                    present_end_us: std::sync::atomic::AtomicU64::new(u64::MAX),
                    present_end_worked: std::sync::atomic::AtomicU64::new(u64::MAX),
                })
            })
            .as_ref()?;
        let _ = CARD_CLOCK_REF.set(clock);
        WATCH.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("victory-card-clock".into()).spawn(move || card_clock_watch(clock)) {
                tracing::warn!(error = %e, "no thread for the card's clock: the frame line's idle times stay 0");
            }
        });
        Some(clock)
    }

    /// Lists of ours just went to the queue: the clock's signal goes
    /// behind them, and an idle stretch of the card, if one was under way,
    /// ends here (preserving the exact original HUD `Instant::elapsed()`
    /// boundary strictly after `self.queue.Signal`, `P1-07`).
    fn card_sent(&self) {
        let Some(clock) = self.card_clock() else {
            return;
        };
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        // Invalidate an older observation even if the new signal fails. The watcher can
        // only open the next gap after observing this value with no later send.
        state.sent += 1;
        let target = state.sent;
        // SAFETY: our queue and the clock's fence.
        let _ = unsafe { self.queue.Signal(&clock.fence, target) };
        if let Some(start_instant) = state.active_idle.map(|a| a.start_instant) {
            crate::timeline::point("queue empty interval ends", target);
            let hud_idle_us = start_instant.elapsed().as_micros() as u64;
            let end_us = now_us();
            let worked_now = worked();
            let p_start = clock.present_start_us.load(Ordering::Acquire);
            let present_bounds = (p_start != u64::MAX).then(|| {
                let worked_at_start = clock.present_start_worked.load(Ordering::Relaxed);
                let p_end_raw = clock.present_end_us.load(Ordering::Acquire);
                let (end_us_opt, worked_at_end) = if p_end_raw != u64::MAX {
                    let w_end_raw = clock.present_end_worked.load(Ordering::Acquire);
                    let w_end = if w_end_raw != u64::MAX {
                        w_end_raw
                    } else {
                        worked_at(p_end_raw)
                    };
                    (Some(p_end_raw), Some(w_end))
                } else {
                    (None, None)
                };
                PresentBounds {
                    start_us: p_start,
                    worked_at_start,
                    end_us: end_us_opt,
                    worked_at_end,
                }
            });
            if let Some((idle_us, behind_us)) =
                state.finish_active_idle_after_signal(hud_idle_us, end_us, worked_now, present_bounds)
            {
                HUD_CARD_IDLE_US.fetch_add(idle_us, Ordering::Relaxed);
                HUD_CARD_IDLE_BEHIND_US.fetch_add(behind_us, Ordering::Relaxed);
            }
        }
        drop(state);
        clock.sent.notify_one();
    }

    /// Registers an in-flight DXGI `Present()` window, releases
    /// `CardClock::state`, and samples + publishes the exact start timestamp
    /// strictly after unlocking and immediately before `swap_chain.Present()`
    /// (`P1-05`/`P1-06`).
    pub(super) fn begin_present_window(&self) -> PresentWindowStart {
        if let Some(clock) = self.card_clock() {
            clock.present_start_us.store(u64::MAX, Ordering::Relaxed);
            clock.present_end_us.store(u64::MAX, Ordering::Relaxed);
            clock.present_end_worked.store(u64::MAX, Ordering::Relaxed);
            {
                let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
                state.begin_present();
            }
            let worked_start = worked();
            let start_us = now_us();
            clock.present_start_worked.store(worked_start, Ordering::Relaxed);
            clock.present_start_us.store(start_us, Ordering::Release);
            PresentWindowStart {
                start_us,
                worked_at_start: worked_start,
            }
        } else {
            PresentWindowStart {
                start_us: now_us(),
                worked_at_start: 0,
            }
        }
    }

    /// Captures and immediately publishes `present_end_us` lock-free right
    /// after `swap_chain.Present()` returns (strictly BEFORE acquiring
    /// `WORKING` or `CardClock::state`), then samples `worked_at(end_us)` and
    /// closes the in-flight window under lock (`P1-05`/`P1-06`).
    pub(super) fn end_present_window(&self, start: PresentWindowStart) -> ClosedPresentWindow {
        let end_us = now_us();
        if let Some(clock) = self.card_clock() {
            clock.present_end_us.store(end_us, Ordering::Release);
            let worked_end = worked_at(end_us);
            clock.present_end_worked.store(worked_end, Ordering::Release);
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            let win = state.end_present(start.start_us, start.worked_at_start, end_us, worked_end);
            clock.present_start_us.store(u64::MAX, Ordering::Relaxed);
            clock.present_end_us.store(u64::MAX, Ordering::Relaxed);
            clock.present_end_worked.store(u64::MAX, Ordering::Relaxed);
            win
        } else {
            ClosedPresentWindow {
                dxgi_present_us: end_us.saturating_sub(start.start_us),
                ..Default::default()
            }
        }
    }

    /// Commits a closed DXGI `Present()` window into the single-lock
    /// `CardClock` accumulators once `present_ends()` confirms whether FG
    /// actually interpolated frames.
    pub(super) fn commit_present_window(&self, win: ClosedPresentWindow, fg_interpolating: bool) {
        if let Some(clock) = self.card_clock() {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            state.commit_present(win, fg_interpolating);
        } else {
            let mut pre = PRE_CLOCK_TOTALS.lock().unwrap_or_else(|e| e.into_inner());
            pre.dxgi_present_us = pre.dxgi_present_us.saturating_add(win.dxgi_present_us);
        }
    }

    /// Whether the host has what copies in the card's memory need (three
    /// lists and the compare).
    /// A copy goes to the card's memory only if it has: a buffer made before
    /// then keeps its copy in the PC's memory.
    pub(crate) fn card_ready(&self) -> bool {
        static READY: OnceLock<Option<()>> = OnceLock::new();
        READY
            .get_or_init(|| match host()?.make_card_work() {
                Ok((shared, work)) => {
                    let _ = CARD_SHARED.set(shared);
                    *CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()) = Some(work);
                    Some(())
                }
                Err(e) => {
                    tracing::warn!(error = %e, "no host copies in the card's memory: the compare could not be made");
                    None
                }
            })
            .is_some()
    }

    fn make_card_work(&self) -> windows::core::Result<(CardShared, CardWork)> {
        // Prefer SM 6.0 wave-shuffle reduction (`cs_6_0`, 3 barriers + 2 KiB
        // groupshared vs 9 barriers + 4 KiB) when DXC is available; fall back
        // to the bit-identical `cs_5_1` shaders otherwise.
        let code = crate::hlsl::compile_compute_sm6("card compare sm6", CARD_COMPARE_SM6)
            .or_else(|_| crate::hlsl::compile_for("card compare", CARD_COMPARE, "main", "cs_5_1"))?;
        let batch_code = crate::hlsl::compile_compute_sm6("card compare batch sm6", CARD_COMPARE_BATCH_SM6)
            .or_else(|_| crate::hlsl::compile_for("card compare batch", CARD_COMPARE_BATCH, "main", "cs_5_1"))?;
        let multi_code = crate::hlsl::compile_compute_sm6("card compare multi sm6", CARD_COMPARE_MULTI_SM6).ok();
        let list = || self.make_prelude().ok_or_else(windows::core::Error::empty);
        // A megabyte of results: 262,144 pieces, 16 GB of declared ranges
        // in one submission. Four times that so 16-byte multi-buffer jobs fit
        // every piece without spilling.
        const RESULTS: u64 = 1 << 20;
        const JOBS: u64 = RESULTS * 4;
        let (differs, data) = self.shared_buffer(RESULTS).ok_or_else(windows::core::Error::empty)?;
        name(&differs, || "card compare results".into());
        let differs_vram = self.uav_buffer_local(RESULTS).ok_or_else(windows::core::Error::empty)?;
        name(&differs_vram, || "card compare results vram".into());
        let (jobs, jobs_data) = self
            .mapped_card_buffer_local(JOBS, false)
            .or_else(|| self.upload_buffer_own(JOBS))
            .ok_or_else(windows::core::Error::empty)?;
        name(&jobs, || "card compare batch jobs".into());
        let (check_jobs, check_jobs_data) = self
            .mapped_card_buffer_local(JOBS, false)
            .or_else(|| self.upload_buffer_own(JOBS))
            .ok_or_else(windows::core::Error::empty)?;
        name(&check_jobs, || "card compare check batch jobs".into());
        // SAFETY: the blobs' own bytes; each root signature is inside its
        // shader.
        unsafe {
            let bytes = code.as_slice();
            let root: ID3D12RootSignature = self.device.CreateRootSignature(0, bytes)?;
            let pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            })?;
            let batch_bytes = batch_code.as_slice();
            let batch_root: ID3D12RootSignature = self.device.CreateRootSignature(0, batch_bytes)?;
            let batch_pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&batch_root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: batch_bytes.as_ptr().cast(),
                    BytecodeLength: batch_bytes.len(),
                },
                ..Default::default()
            })?;
            #[cfg(feature = "diagnostics")]
            name(&pso, || crate::replay::play::COMPARE.into());
            #[cfg(feature = "diagnostics")]
            name(&batch_pso, || crate::replay::play::COMPARE_BATCH.into());
            let multi = multi_code.and_then(|mc| {
                let mb = mc.as_slice();
                let m_root: ID3D12RootSignature = self.device.CreateRootSignature(0, mb).ok()?;
                let m_pso: ID3D12PipelineState = self
                    .device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&m_root),
                        CS: D3D12_SHADER_BYTECODE {
                            pShaderBytecode: mb.as_ptr().cast(),
                            BytecodeLength: mb.len(),
                        },
                        ..Default::default()
                    })
                    .ok()?;
                Some((m_root, m_pso))
            });
            Ok((
                CardShared {
                    root,
                    pso,
                    batch_root,
                    batch_pso,
                    multi,
                    jobs: (jobs, jobs_data as usize, JOBS),
                    check_jobs: (check_jobs, check_jobs_data as usize, JOBS),
                    differs: (differs, data as usize, RESULTS),
                    differs_vram,
                },
                CardWork {
                    sync: {
                        let p = list()?;
                        name(&p.1, || "victory card_sync list".into());
                        vec![p]
                    },
                    check: {
                        let p = list()?;
                        name(&p.1, || "victory card_check list".into());
                        vec![p]
                    },
                    fetch: {
                        let p = list()?;
                        name(&p.1, || "victory card_back list".into());
                        p
                    },
                    fetched: None,
                    fetched_large_at: 0,
                    jobs_taken: 0,
                    check_jobs_taken: 0,
                    taken: 0,
                    out: 0,
                },
            ))
        }
    }
}

impl Host {
    /// With [`relay_copy`]: the card's copy queue and the list that goes to
    /// it, for the fetches of [`Host::relay_card_back`]; `None` if they could
    /// not be made (said once), and the fetches go to the drawing queue.
    /// Made once, by whoever asks first: the thread that lands flights at
    /// its first fetch, as before, or [`split_send`] before anything is
    /// published, which must know that the fetches will not be on the
    /// drawing queue. Only the thread that lands flights uses the list.
    fn relay_copying(&self) -> Option<&(Prelude, ID3D12CommandQueue)> {
        self.relay_copying
            .get_or_init(|| {
                // SAFETY: plain object creation.
                let made = unsafe {
                    (|| -> windows::core::Result<(Prelude, ID3D12CommandQueue)> {
                        let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                        let list: ID3D12GraphicsCommandList =
                            self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                        list.Close()?;
                        // NORMAL priority avoids NVIDIA GR/DXR context-switch preemption timeouts
                        // (Xid 109 / silent 0x887A0005 under hardware RT; dakisback2 f2617c2).
                        let queue: ID3D12CommandQueue = self.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                            Type: D3D12_COMMAND_LIST_TYPE_COPY,
                            Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                            ..Default::default()
                        })?;
                        Ok(((allocator, list), queue))
                    })()
                };
                made.inspect_err(|e| {
                    tracing::warn!(error = %e, "no copy queue: what shaders wrote to the card's memory is fetched on the drawing queue");
                })
                .ok()
            })
            .as_ref()
    }

    /// The relay's own list, fence, event for [`Host::relay_card_back`].
    fn make_relay_fetch(&self) -> Option<RelayFetch> {
        let copying = if relay_copy() { self.relay_copying() } else { None };
        let (list, queue) = match copying {
            Some((list, queue)) => (list.clone(), Some(queue.clone())),
            None => (self.make_prelude()?, None),
        };
        // SAFETY: plain objects of our own.
        unsafe {
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(RelayFetch {
                list,
                queue,
                fence,
                event,
                sent: 0,
                buffer: None,
                buffer_large_at: 0,
                suspects: torn::Suspects::default(),
                had: crate::land::Had::default(),
            })
        }
    }

    /// Reuse ordinary fetch capacity; release a peak only after two seconds
    /// below that size and under memory pressure. Called between completed
    /// fetch/merge operations, never while GPU or CPU users hold the mapping.
    fn resize_fetch(
        &self,
        buffer: &mut Option<(ID3D12Resource, usize, u64)>,
        large_at: &mut u64,
        needed: u64,
    ) {
        let now = now_ms();
        let capacity = buffer.as_ref().map_or(0, |b| b.2);
        let wanted = needed.next_multiple_of(16 << 20);
        let grow = needed > capacity;
        if wanted >= capacity {
            *large_at = now;
        }
        let shrink = idle_reclaim() && crate::residency::pressured()
            && wanted < capacity && now.saturating_sub(*large_at) >= 2_000;
        if grow || shrink {
            if wanted == 0 {
                *buffer = None;
            } else if grow {
                // The old one, too small, is let go first: its memory may be
                // what the new one needs (the last fetch on it was waited
                // for). The new one steps down when refused (`fetchmem`);
                // failed growth keeps the caller's allocation-failure path.
                *buffer = None;
                *buffer = self.fetch_buffer(needed);
            } else if let Some(replacement) = self.shared_buffer(wanted).map(|(b, p)| (b, p as usize, wanted)) {
                // Failed shrinking leaves a usable old allocation.
                *buffer = Some(replacement);
            }
            *large_at = now;
        }
    }

    /// [`relay`], on the thread that lands flights: for the plans of the
    /// flights being landed (the card has run them), the pieces their
    /// compares flagged are fetched, once each, with a list and a wait of
    /// this thread's own, and what shaders wrote in them goes into title
    /// memory (`Shadow::card_merge_relay`). As [`Host::card_back`], but:
    /// no submission lock; a piece flagged under one range of a plan is
    /// fetched under all ([`flagged_pieces`]); the fetch runs behind
    /// whatever was sent meanwhile, so it may bring a later flight's
    /// bytes, which that flight's landing then finds merged already; and
    /// nothing is sent back up. `plans` come with the value signalled behind
    /// their flight. `meanwhile` is called while the fetch is on its way, if
    /// there is one.
    fn relay_card_back(
        &self,
        plans: Vec<(CardPlan, u64)>,
        max_flight_num: u64,
        fetch: &mut Option<RelayFetch>,
        meanwhile: &mut dyn FnMut(),
        fetch_fence_time: Option<&mut Duration>,
    ) {
        use crate::land;
        let gathering = std::time::Instant::now();
        let differs = CARD_SHARED.get().map(|s| (s.differs.1, (s.differs.2 / 4) as usize));
        let mut pieces: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        if let (Some(fetch), Some(first)) = (fetch.as_mut(), plans.iter().map(|p| p.1).min()) {
            fetch.had.landing(first);
        }
        // SAFETY: the mapping of the results. The compares of these plans
        // have run, and their dwords are given to no other plan before
        // `card_done` runs below (strictly after this scope ends).
        let differs = differs.map(|(differs, dwords)| unsafe { std::slice::from_raw_parts(differs as *const u32, dwords) });
        if let Some(differs) = differs {
            // Pieces caught while a later flight was at them (`torn`).
            let suspects = fetch.as_ref().map(|f| &f.suspects);
            let mut seen: std::collections::HashSet<(usize, usize, usize)> =
                std::collections::HashSet::new();
            let mut fetched: Vec<(usize, u32)> = Vec::new();
            let mut lazy_blocks: Vec<usize> = Vec::new();
            for (plan, behind) in &plans {
                let behind = *behind;
                plan.picked_found(differs);
                fetched.clear();
                for r in plan.ranges.iter().filter(|r| !r.picked) {
                    collect_flagged_range(
                        &mut fetched,
                        FlaggedSpan {
                            copy: std::sync::Arc::as_ptr(&r.shadow) as usize,
                            id: r.shadow.id(),
                            first: r.span.first,
                            pieces: r.span.pieces,
                            at: r.at,
                            compared: r.compared,
                        },
                        differs,
                        suspects,
                    );
                }
                fetched.sort_unstable();
                fetched.dedup();
                for r in plan.ranges.iter().filter(|r| !r.picked) {
                    let copy = std::sync::Arc::as_ptr(&r.shadow) as usize;
                    if upcheck::on() {
                        upcheck::declared(r.shadow.id(), r.span.from as usize, r.span.to as usize);
                    }
                    for &(_, piece) in flagged_in_range(&fetched, copy, r.span.first, r.span.pieces) {
                        r.shadow.note_gpu_written_piece(piece);
                        let p = piece - r.span.first;
                        let (lo, hi) = r.shadow.card_piece(&r.span, p);
                        if lo < hi && seen.insert((copy, lo, hi)) {
                            if stage_lazy_piece(&r.shadow, piece, &r.span, suspects, &mut lazy_blocks) {
                                continue;
                            }
                            let key = (r.shadow.id(), r.shadow.span().0 as usize + lo, hi - lo);
                            if fetch.as_ref().is_some_and(|f| f.had.holds(behind, key)) {
                                land::count(land::stat::HAD, 1);
                                land::count(land::stat::HAD_BYTES, (hi - lo) as u64);
                                if land::skip_on() {
                                    continue;
                                }
                            }
                            if upcheck::on() {
                                upcheck::fetched(r.shadow.id(), lo);
                            }
                            pieces.push((r.shadow.clone(), lo, hi, total));
                            total += (hi - lo) as u64;
                        }
                    }
                    r.shadow.note_card_plan_completed();
                    crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
                }
            }
            if !lazy_blocks.is_empty() {
                let _ = crate::watch::mark_gpu_resident_blocks(&lazy_blocks);
            }
        }
        if land::on() {
            // In the order they are landed, each byte of a copy once.
            let keys: Vec<land::Piece> =
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)).collect();
            total = 0;
            pieces = land::ordered(&keys)
                .into_iter()
                .map(|(i, title, len)| {
                    let shadow = &pieces[i].0;
                    let lo = title - shadow.span().0 as usize;
                    let at = total;
                    total += len as u64;
                    (shadow.clone(), lo, lo + len, at)
                })
                .collect();
        }
        land::spent(land::stat::GATHER, gathering);
        if fetch.is_none() {
            *fetch = self.make_relay_fetch();
        }
        // On the copy queue a later flight may be at a piece while it is
        // fetched: the pieces come down whole, to be hashed.
        let check = (torn::on() && fetch.as_ref().is_some_and(|f| f.queue.is_some()))
            .then(|| torn::Check::new(plans.iter().map(|p| &p.0), differs.unwrap_or_default(), &mut pieces));
        if let Some(check) = &check {
            total = check.total;
        }
        #[cfg(feature = "diagnostics")]
        for (shadow, lo, hi, _) in &pieces {
            traffic::moved(traffic::FETCHED, shadow.span(), std::iter::once((*lo, *hi)));
        }
        // The sends these flights ran behind, all a fetch on the copy queue
        // is known to have run behind.
        let behind = plans.iter().map(|p| p.0.sent_as).max().unwrap_or(0);
        // `differs` is no longer read and every copy buffer is strongly held by
        // `pieces`: return `plans` to `CARD_WORK` + BAR send pool as soon as the
        // fetch is submitted (overlapping PCIe Copy-Queue DMA) or right away.
        let mut done_plans: Vec<CardPlan> = plans.into_iter().map(|(p, _)| p).collect();
        let prof = crate::watch::prof_refresh();
        let return_done_plans = |plans: &mut Vec<CardPlan>| {
            if plans.is_empty() {
                return;
            }
            let t_cd = prof.then(Instant::now);
            for plan in plans.drain(..) {
                self.card_done(plan);
            }
            if let Some(t) = t_cd {
                RELAY_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        };
        if let Some(f) = fetch.as_mut() {
            // The preceding fetch and its CPU readers finished on this same
            // relay thread before this call; none refers to the old mapping now.
            self.resize_fetch(&mut f.buffer, &mut f.buffer_large_at, total);
            #[cfg(test)]
            membench::RELAY_FETCH.store(f.buffer.as_ref().map_or(0, |b| b.2), Ordering::Relaxed);
        }
        if pieces.is_empty() {
            return_done_plans(&mut done_plans);
            // Nothing to fetch: every send so far is older than the next
            // fetch, if that goes to the queue the sends went to.
            let after = match fetch.as_ref().is_some_and(|f| f.queue.is_some()) {
                true => behind,
                false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
            };
            crate::shadow::relay_fetched(after);
            return;
        }
        let Some(f) = fetch.as_mut() else {
            return_done_plans(&mut done_plans);
            fail(format_args!("no list, fence or event to fetch what shaders wrote to the card's memory (VICTORY_RELAY=1)"));
        };
        let Some((buffer, data, _)) = f.buffer.clone() else {
            return_done_plans(&mut done_plans);
            // Not fatal: the pieces stay as they
            // were in title memory until a later fetch of them, and the sends
            // so far are older than that fetch, as when there is nothing to
            // fetch.
            crate::fetchmem::skipped("relay", total, pieces.len());
            let after = match f.queue.is_some() {
                true => behind,
                false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
            };
            crate::shadow::relay_fetched(after);
            return;
        };
        f.sent += 1;
        let ((allocator, list), fence, event, sent) = (f.list.clone(), f.fence.clone(), f.event, f.sent);
        crate::hang_watch::note_relay_fetch_sent(sent);
        let copy_queue = f.queue.clone();
        let waiting = std::time::Instant::now();
        // The flights the fetch runs behind: those in the line by now have
        // been given to the queue. On the copy queue, those landed here.
        let ahead = match copy_queue {
            Some(_) => 0,
            None => line().target,
        };
        let fetch_stage = if copy_queue.is_some() {
            "relay_fetch_copy"
        } else {
            "relay_fetch_direct"
        };
        let wait_for_fetch = || -> windows::core::Result<()> {
            crate::hang_watch::set_relay(if copy_queue.is_some() {
                crate::hang_watch::RelayStage::FetchWaitCopy
            } else {
                crate::hang_watch::RelayStage::FetchWaitDirect
            });
            let waiting = fetch_fence_time.is_some().then(Instant::now);
            // SAFETY: this thread owns the event and fence for this fetch.
            unsafe { wait_fence_checked(Some(&self.device), &fence, sent, event, fetch_stage) }.map_err(|err| {
                tracing::warn!(?err, stage = fetch_stage, target = sent, "relay fetch fence wait failed");
                windows::core::Error::from_hresult(windows::core::HRESULT(0x887A_0005u32 as i32))
            })?;
            crate::hang_watch::note_relay_fetch_done(sent);
            if let (Some(waiting), Some(elapsed)) = (waiting, fetch_fence_time) {
                *elapsed = waiting.elapsed();
            }
            Ok(())
        };
        crate::hang_watch::set_relay(crate::hang_watch::RelayStage::FetchBuild);
        // SAFETY: the list's last run was waited for by this thread; live
        // buffers (the copies are held by `pieces`); the fence and the
        // event are this thread's.
        let ran = unsafe {
            (|| -> windows::core::Result<u64> {
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
                #[cfg(feature = "diagnostics")]
                let wbi_copy_tok = if copy_queue.is_some() {
                    wbi::copy_begin(0, &list, || {
                        format!("relay_copy pieces={} bytes={total}", pieces.len())
                    })
                } else {
                    0
                };
                #[cfg(feature = "diagnostics")]
                let wbi_direct_tok = if copy_queue.is_none() {
                    wbi::begin_standalone(&list, || {
                        format!("relay_fetch_direct pieces={} bytes={total}", pieces.len())
                    })
                } else {
                    (0, 0)
                };
                let copies = check.as_ref().map_or(&pieces, |c| &c.copies);
                for_each_coalesced_relay_copy(
                    copies,
                    |(shadow, lo, hi, at)| (shadow.buffer.as_raw() as usize, *lo, *hi, *at),
                    |idx, lo, hi, at| {
                        // SAFETY: `list` is open on this relay thread, `buffer` is the live
                        // readback staging resource, and `copies[idx].0.buffer` is strongly held
                        // by `copies` for the entire copy-queue submission; coalescing only merges
                        // contiguous source and destination spans of the same `ID3D12Resource`.
                        list.CopyBufferRegion(&buffer, at, &copies[idx].0.buffer, lo as u64, (hi - lo) as u64);
                    },
                );
                #[cfg(feature = "diagnostics")]
                if copy_queue.is_some() {
                    wbi::copy_end(0, &list, wbi_copy_tok);
                } else {
                    wbi::end_standalone(&list, wbi_direct_tok, "relay_fetch_direct");
                }
                list.Close()?;
                let lists = [Some(list.cast::<ID3D12CommandList>()?)];
                let _fetching = crate::timeline::span("landing: fetching pieces");
                if let Some(queue) = &copy_queue {
                    #[cfg(feature = "diagnostics")]
                    wbi::probe_detail(&self.device, "relay_copy_before", || {
                        format!("pieces={} bytes={total}", pieces.len())
                    });
                    crate::residency::execute_command_lists(queue, &lists);
                    queue.Signal(&fence, sent)?;
                    return_done_plans(&mut done_plans);
                    meanwhile();
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(None);
                    wait_for_fetch()?;
                    #[cfg(feature = "diagnostics")]
                    wbi::check_removed(&self.device, "after_relay_copy");
                    return Ok(behind);
                }
                // In the order of the queue: the sends of title bytes so
                // far are ahead of this fetch, every later one behind it.
                let order = QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
                #[cfg(feature = "diagnostics")]
                wbi::probe_detail(&self.device, "relay_direct_before", || {
                    format!("pieces={} bytes={total}", pieces.len())
                });
                crate::residency::execute_command_lists(&self.queue, &lists);
                let after = *order;
                drop(order);
                self.card_sent();
                self.queue.Signal(&fence, sent)?;
                return_done_plans(&mut done_plans);
                meanwhile();
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(None);
                wait_for_fetch()?;
                #[cfg(feature = "diagnostics")]
                wbi::check_removed(&self.device, "after_relay_direct");
                Ok(after)
            })()
        };
        let after = match ran {
            Ok(after) => after,
            Err(e) => fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e}, VICTORY_RELAY=1)")),
        };
        let us = waiting.elapsed().as_micros() as u64;
        RELAY_STATS[3].fetch_add(us, Ordering::Relaxed);
        {
            use crate::shadow::CARD_STATS;
            CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
            CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
            CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
            CARD_STATS[6].fetch_add(us, Ordering::Relaxed);
        }
        let merging = std::time::Instant::now();
        let _merging = crate::timeline::span("landing: merging fetched pieces");
        crate::hang_watch::set_relay(crate::hang_watch::RelayStage::LandingMerge);
        // Prune any piece sub-ranges whose title VA was unmapped/freed after
        // `land_before_remap` and before `relay_card_back` merged (~1 ns when empty).
        let stale_remaps = flight::snapshot_stale_remaps();
        if !stale_remaps.is_empty() {
            let mut pruned = Vec::with_capacity(pieces.len());
            let mut surviving = Vec::new();
            for (shadow, lo, hi, at) in pieces {
                let base = shadow.span().0 as usize;
                flight::subtract_stale_remaps(base + lo, base + hi, max_flight_num, &stale_remaps, &mut surviving);
                for &(s_lo, s_hi) in &surviving {
                    let sub_lo = s_lo - base;
                    let sub_hi = s_hi - base;
                    let sub_at = at + (sub_lo - lo) as u64;
                    pruned.push((shadow.clone(), sub_lo, sub_hi, sub_at));
                }
            }
            pieces = pruned;
        }
        let mut written = 0;
        if land::on() {
            let titles: Vec<(usize, usize)> =
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.span().0 as usize + lo, hi - lo)).collect();
            let jobs = land::jobs(&titles);
            let put = std::sync::atomic::AtomicU64::new(0);
            let job_notes: Vec<std::sync::Mutex<land::Notes>> = (0..jobs.len()).map(|_| std::sync::Mutex::new(land::Notes::default())).collect();
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                if let Some(check) = &check {
                    for i in jobs[j].clone() {
                        // SAFETY: as below.
                        unsafe { check.look(i, data) };
                    }
                }
                let mut notes = land::Notes::default();
                for run in pieces[jobs[j].clone()].chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0)) {
                    let addressed: Vec<(usize, usize, usize)> =
                        run.iter().map(|(_, lo, hi, at)| (*lo, *hi, data + *at as usize)).collect();
                    // SAFETY: the mapping of the fetched bytes, `total` of
                    // them; the copy into it has run, and the next waits
                    // for this call.
                    put.fetch_add(unsafe { run[0].0.land_card(&addressed, after, &mut notes) }, Ordering::Relaxed);
                }
                *job_notes[j].lock().unwrap_or_else(|e| e.into_inner()) = notes;
                land::spent(land::stat::CARD_ALL, working);
            });
            let mut merged_notes = land::Notes::default();
            for slot in job_notes {
                merged_notes.extend_from(slot.into_inner().unwrap_or_else(|e| e.into_inner()));
            }
            merged_notes.flush();
            land::count(land::stat::JOBS, jobs.len() as u64);
            written = put.into_inner();
        } else {
            let mut title = Vec::new();
            for (i, (shadow, lo, hi, at)) in pieces.iter().enumerate() {
                if let Some(check) = &check {
                    // SAFETY: as below.
                    unsafe { check.look(i, data) };
                }
                // SAFETY: the mapping of the fetched bytes, `total` of them;
                // the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((data + *at as usize) as *const u8, hi - lo) };
                let merged = shadow.card_merge_relay(*lo, gpu, after, &mut title);
                shadow.walls_merged(gpu.len(), merged);
                written += merged as u64;
            }
        }
        land::spent(land::stat::CARD, merging);
        COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
        if let Some(f) = fetch.as_mut() {
            if let Some(check) = &check {
                check.done(&mut f.suspects);
            }
            f.had.fetched(
                ahead,
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)),
            );
        }
        // Sends up to `after` are of no use to any later merge.
        crate::shadow::relay_fetched(after);
    }

    /// [`relay`], on the thread that lands flights: `items` are the first
    /// things of the line, flights the card has run and what follows them.
    /// What their shaders wrote goes into title memory (copies in the
    /// card's memory first, then the others, each byte once whichever
    /// flights declared it); then every flight's ranges are done with;
    /// then, in the line's order, each flight's read-backs, its
    /// bottom-of-pipe writes and the fence signals behind it. Title memory
    /// is complete before the title is told anything.
    fn relay_land(&self, mut items: Vec<Late>, fetch: &mut Option<RelayFetch>) {
        let landing = std::time::Instant::now();
        let trace = relay_timing();
        let mut fetch_fence_time = Duration::ZERO;
        let item_count = items.len();
        let mut stage = crate::timeline::span("landing: what is to be looked through");
        let prof = crate::watch::prof_refresh();
        // Early-signal leading pure-read / present flights before `relay_card_back`
        // blocks ~4.5ms on a *later* flight's Copy-Queue DMA fetch + CPU merge,
        // preserving strict FIFO fence & read-back ordering.
        let mut early_landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)> = Vec::new();
        {
            let early_differs_raw = CARD_SHARED.get().map(|s| (s.differs.1, (s.differs.2 / 4) as usize));
            // SAFETY: every `Late::Run(flight)` in `items` has already completed
            // its GPU fence (`completed >= flight.fence`), so its compare dwords
            // in `CARD_SHARED.differs` are final and not reused until `card_done`
            // runs on that flight below (and each flight owns disjoint dwords).
            let early_differs = early_differs_raw
                .map(|(ptr, dwords)| unsafe { std::slice::from_raw_parts(ptr as *const u32, dwords) });
            let early_suspects = fetch.as_ref().map(|f| &f.suspects);
            let kinds: Vec<Option<bool>> = items
                .iter()
                .map(|item| match item {
                    Late::Run(flight) => Some(flight_needs_writeback(flight, early_differs, early_suspects)),
                    Late::Write(..) | Late::Signal(..) => None,
                })
                .collect();
            let early_n = early_signal_prefix(&kinds);
            if early_n > 0 {
                let has_run = items.iter().any(|l| matches!(l, Late::Run(_)));
                // SAFETY: a plain query.
                if has_run && unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = items
                        .iter()
                        .filter_map(|l| match l {
                            Late::Run(f) => Some(f),
                            _ => None,
                        })
                        .flat_map(|f| f.order.iter().map(|&i| f.lists[i].host()))
                        .collect();
                    #[cfg(feature = "diagnostics")]
                    wbi::log_failed_runs(&runs);
                    fail(format_args!(
                        "host GPU device removed after submissions sent ahead (VICTORY_RELAY=1) of {} lists{}{}",
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                let mut early_last = 0u64;
                let mut early_dynamic: Vec<(usize, u64, u32, u32)> = Vec::new();
                let mut telling = std::time::Instant::now();
                for item in items.drain(..early_n) {
                    telling = match item {
                        Late::Run(mut flight) => {
                            early_last = flight.number;
                            if let Some(own) = flight.own.take() {
                                own.landed();
                            }
                            for detached in &mut flight.lists {
                                detached.release_landed_slots();
                                detached.take_tables(&mut early_dynamic);
                                detached.release_scratch();
                            }
                            for &i in &flight.order {
                                read_backs(flight.lists[i].host());
                            }
                            if let Some(card) = flight.card.take() {
                                if let Some(d) = early_differs {
                                    if lazy_back_beside() {
                                        let mut early_probe: Vec<(usize, u32)> = Vec::new();
                                        let mut early_lazy_blocks: Vec<usize> = Vec::new();
                                        for r in card.ranges.iter().filter(|r| !r.picked) {
                                            early_probe.clear();
                                            collect_flagged_range(
                                                &mut early_probe,
                                                FlaggedSpan {
                                                    copy: std::sync::Arc::as_ptr(&r.shadow) as usize,
                                                    id: r.shadow.id(),
                                                    first: r.span.first,
                                                    pieces: r.span.pieces,
                                                    at: r.at,
                                                    compared: r.compared,
                                                },
                                                d,
                                                early_suspects,
                                            );
                                            for &(_, piece) in &early_probe {
                                                r.shadow.note_gpu_written_piece(piece);
                                                let _ = stage_lazy_piece(
                                                    &r.shadow,
                                                    piece,
                                                    &r.span,
                                                    early_suspects,
                                                    &mut early_lazy_blocks,
                                                );
                                            }
                                            r.shadow.note_card_plan_completed();
                                        }
                                        if !early_lazy_blocks.is_empty() {
                                            let _ = crate::watch::mark_gpu_resident_blocks(&early_lazy_blocks);
                                        }
                                    }
                                    card.picked_found(d);
                                }
                                self.card_done(card);
                            }
                            for (shadow, ranges) in &flight.back {
                                shadow.copy_back_done(ranges);
                            }
                            if let Some(cross) = flight.cross {
                                cross::give_back(cross);
                            }
                            for cross in flight.mid_cross {
                                cross::give_back(cross);
                            }
                            if let Some(preludes) = flight.preludes {
                                give_back_preludes(preludes);
                            }
                            early_landed.push((flight.lists, flight.order));
                            crate::land::spent(crate::land::stat::READ_BACKS, telling)
                        }
                        Late::Write(at, what, bytes) => {
                            what.write(at as *mut u8, bytes);
                            if bytes > 0 {
                                crate::watch::landed_direct_range(at, bytes);
                            }
                            crate::land::spent(crate::land::stat::TOLD, telling)
                        }
                        Late::Signal(fence, value) => {
                            crate::fence::set(fence.as_this(), value);
                            crate::land::spent(crate::land::stat::TOLD, telling)
                        }
                    };
                }
                if !early_dynamic.is_empty() {
                    crate::list::coalesce_dynamic_ranges(&mut early_dynamic);
                    crate::descriptor::release_dynamic_batch(&early_dynamic, true);
                }
                if early_last > 0 {
                    FINISHED.store(early_last, Ordering::Release);
                    bury(early_last);
                }
            }
        }
        {
            let mut flights: Vec<&mut Flight> = items
                .iter_mut()
                .filter_map(|l| match l {
                    Late::Run(flight) => Some(flight),
                    _ => None,
                })
                .collect();
            if !flights.is_empty() {
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = flights.iter().flat_map(|f| f.order.iter().map(|&i| f.lists[i].host())).collect();
                    #[cfg(feature = "diagnostics")]
                    wbi::log_failed_runs(&runs);
                    fail(format_args!(
                        "host GPU device removed after {} submissions sent ahead (VICTORY_RELAY=1) of {} lists{}{}",
                        flights.len(),
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                // Gather texture/buffer readbacks and dynamic descriptor ranges
                // up front so they overlap with the Copy-Queue DMA fetch below
                // (every flight's main-queue GPU fence has already completed).
                let mut tex_backs_owned: Vec<crate::texback::Back> = Vec::new();
                let mut dynamic_ranges: Vec<(usize, u64, u32, u32)> = Vec::new();
                let mut owns_done = Vec::new();
                for flight in &mut flights {
                    if let Some(own) = flight.own.take() {
                        owns_done.push(own);
                    }
                    for &i in &flight.order {
                        let list = flight.lists[i].host();
                        let mut def = list.deferred();
                        if !def.texture_backs.is_empty() {
                            tex_backs_owned.append(&mut def.texture_backs);
                        }
                    }
                    for detached in &mut flight.lists {
                        detached.release_landed_slots();
                        detached.take_tables(&mut dynamic_ranges);
                    }
                }
                // Release coalesced dynamic descriptor slots immediately so
                // concurrent `list::thin` threads can reuse them without waiting
                // for Copy-Queue DMA.
                let t_rel = prof.then(Instant::now);
                crate::list::coalesce_dynamic_ranges(&mut dynamic_ranges);
                if !dynamic_ranges.is_empty() {
                    crate::descriptor::release_dynamic_batch(&dynamic_ranges, true);
                }
                if let Some(t) = t_rel {
                    RELAY_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                let plans: Vec<(CardPlan, u64)> = flights
                    .iter_mut()
                    .filter_map(|f| Some((f.card.take()?, f.fence)))
                    .collect();
                // (Each byte once: the ranges are joined.)
                let mut back: Vec<Declared> = Vec::new();
                for flight in &flights {
                    for (shadow, ranges) in flight.back.iter().filter(|(shadow, _)| !shadow.carded()) {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => all.extend_from_slice(ranges),
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                let mut hand_back = relay_hand_back(&back);
                let mut overlap_work = || {
                    let t_own = prof.then(Instant::now);
                    for own in owns_done.drain(..) {
                        own.landed();
                    }
                    if let Some(t) = t_own {
                        RELAY_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    let t_rb = prof.then(Instant::now);
                    if !tex_backs_owned.is_empty() {
                        crate::texback::land_batch(&tex_backs_owned);
                        for back in tex_backs_owned.drain(..) {
                            back.recycle();
                        }
                    }
                    if let Some(t) = t_rb {
                        RELAY_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                };
                let max_flight_num = flights.iter().map(|f| f.number).max().unwrap_or(0);
                stage.next("landing: copies in the card's memory");
                self.relay_card_back(
                    plans,
                    max_flight_num,
                    fetch,
                    &mut || {
                        overlap_work();
                        if crate::land::on() {
                            let _looking = crate::timeline::span("landing: looking through copies, beside the fetch");
                            hand_back.look(crate::land::stat::SCAN_BESIDE);
                        }
                    },
                    trace.then_some(&mut fetch_fence_time),
                );
                // If `relay_card_back` had nothing to fetch, run the deferred
                // landing work now (idempotent because vectors are drained).
                overlap_work();
                // Release scratch only after `own.landed()` has finished
                // reading upload memory (`card_steps::late::landed_cpu`).
                for flight in &mut flights {
                    for detached in &mut flight.lists {
                        detached.release_scratch();
                    }
                }
                stage.next("landing: copies in the PC's memory");
                hand_back.merge();
                stage.next("landing: ranges done with");
                let finishing = std::time::Instant::now();
                // Only now, and flight by flight: a range another flight
                // in the air declared too stays closed to refreshes.
                for flight in &flights {
                    for (shadow, ranges) in &flight.back {
                        shadow.copy_back_done(ranges);
                    }
                }
                crate::land::spent(crate::land::stat::DONE, finishing);
                let back_us = landing.elapsed().as_micros() as u64;
                COPY_BACK[0].fetch_add(back_us, Ordering::Relaxed);
                HUD_XFER_BACK_US.fetch_add(back_us, Ordering::Relaxed);
                RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
                RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
            }
        }
        // In the order given: what tells the title the card is done.
        stage.next("landing: read-backs, telling the title");
        let mut last = 0;
        let mut landed = early_landed;
        let mut telling = std::time::Instant::now();
        let copy_back_time = trace.then(|| telling.duration_since(landing));
        for item in items {
            telling = match item {
                Late::Run(flight) => {
                    last = flight.number;
                    let t_b = prof.then(Instant::now);
                    for &i in &flight.order {
                        read_backs(flight.lists[i].host());
                    }
                    if let Some(t) = t_b {
                        RELAY_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    let t_cd = prof.then(Instant::now);
                    if let Some(card) = flight.card {
                        self.card_done(card);
                    }
                    if let Some(cross) = flight.cross {
                        cross::give_back(cross);
                    }
                    for cross in flight.mid_cross {
                        cross::give_back(cross);
                    }
                    if let Some(preludes) = flight.preludes {
                        give_back_preludes(preludes);
                    }
                    if let Some(t) = t_cd {
                        RELAY_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    landed.push((flight.lists, flight.order));
                    crate::land::spent(crate::land::stat::READ_BACKS, telling)
                }
                Late::Write(at, what, bytes) => {
                    what.write(at as *mut u8, bytes);
                    if bytes > 0 {
                        crate::watch::landed_direct_range(at, bytes);
                    }
                    crate::land::spent(crate::land::stat::TOLD, telling)
                }
                Late::Signal(fence, value) => {
                    crate::fence::set(fence.as_this(), value);
                    crate::land::spent(crate::land::stat::TOLD, telling)
                }
            };
        }
        let retire_started = trace.then(Instant::now);
        if last > 0 {
            FINISHED.store(last, Ordering::Release);
            bury(last);
        }
        let retire_time = retire_started.map(|start| start.elapsed());
        stage.next("landing: the rest");
        self.log_messages();
        crate::land::spent(crate::land::stat::REST, telling);
        RELAY_STATS[4].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
        let line_started = trace.then(Instant::now);
        {
            crate::hang_watch::set_relay(crate::hang_watch::RelayStage::LandingLock);
            let mut line = line();
            let Line {
                line: items,
                written,
                lists,
                settling,
                poke,
                landed: kept,
                in_hand,
                landing,
                landed_items,
                taking,
                ..
            } = &mut *line;
            kept.extend(landed);
            *landed_items += std::mem::take(taking);
            in_hand.clear();
            landing.clear();
            // What is still in the air, from the flights that are.
            written.clear();
            *lists = 0;
            let mut ranges = Vec::new();
            for item in items.iter() {
                if let Late::Run(flight) = item {
                    *lists += flight.order.len().max(1);
                    ranges.extend(flight.back.iter().flat_map(|(_, r)| r.iter().copied()));
                    ranges.extend(flight.texture_back_ranges.iter().copied());
                    ranges.extend(flight.back_copy_ranges.iter().copied());
                }
            }
            join_ranges(written, ranges);
            flight::sync_written_hull(written);
            crate::hang_watch::set_flights_in_air(*lists);
            *settling = false;
            // The landed lists are reset, and what queues hold looked at,
            // by the helper thread (they take locks a waiter may hold).
            *poke = true;
        }
        LINE_MOVED.notify_all();
        LINE_LANDED.notify_all();
        if let (Some(copy_back_time), Some(retire_time), Some(line_started)) =
            (copy_back_time, retire_time, line_started)
        {
            let finished = Instant::now();
            let total = finished.duration_since(landing);
            if total >= Duration::from_millis(5) {
                tracing::info!(
                    items = item_count,
                    last_flight = last,
                    total_us = total.as_micros() as u64,
                    copy_back_cpu_us = copy_back_time.saturating_sub(fetch_fence_time).as_micros() as u64,
                    fetch_fence_us = fetch_fence_time.as_micros() as u64,
                    publish_us = total.saturating_sub(copy_back_time).as_micros() as u64,
                    retire_us = retire_time.as_micros() as u64,
                    line_update_us = finished.duration_since(line_started).as_micros() as u64,
                    "slow relay landing"
                );
            }
        }
    }

    /// After a submission ran, for copies in the card's memory: the pieces
    /// of the declared ranges that the compare found differing (all of a
    /// range it did not compare) are fetched, with one more wait for the
    /// card, and what shaders wrote in them goes into title memory.
    /// `submitted` is the last value signalled on the fence. `seen` holds
    /// the pieces fetched already since the card was last waited for
    /// (several submissions settled together name the same ones).
    fn card_back(
        &self,
        plan: &CardPlan,
        submitted: &mut u64,
        seen: &mut std::collections::HashSet<(usize, usize, usize)>,
    ) {
        if plan.ranges.is_empty() {
            return;
        }
        let Some(shared) = CARD_SHARED.get() else {
            return;
        };
        let mut work_guard = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work_guard.as_mut() else {
            return;
        };
        // SAFETY: the mapping of the results, which the compare (it has
        // run) wrote.
        let differs = unsafe { std::slice::from_raw_parts(shared.differs.1 as *const u32, (shared.differs.2 / 4) as usize) };
        // The pieces to fetch: the range, the offsets in its copy, and
        // where the bytes come down.
        let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        plan.picked_found(differs);
        for (i, r) in plan.ranges.iter().enumerate().filter(|(_, r)| !r.picked) {
            for p in 0..r.span.pieces {
                if r.compared && !torn::flagged(differs[(r.at + p) as usize]) {
                    continue;
                }
                let (lo, hi) = r.shadow.card_piece(&r.span, p);
                if lo < hi && seen.insert((std::sync::Arc::as_ptr(&r.shadow) as usize, lo, hi)) {
                    pieces.push((i, lo, hi, total));
                    total += (hi - lo) as u64;
                }
            }
            crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
        }
        let mut written = vec![0usize; plan.ranges.len()];
        // Serialized by CARD_WORK and the submission lock; the previous copy
        // fence and CPU merge were waited for before returning.
        self.resize_fetch(&mut work.fetched, &mut work.fetched_large_at, total);
        if !pieces.is_empty() {
            let Some((fetched, data, _)) = &work.fetched else {
                // Not fatal: nothing is merged, and
                // the pieces stay as they were in title memory until a later
                // fetch of them.
                crate::fetchmem::skipped("card back", total, pieces.len());
                return;
            };
            let waiting = std::time::Instant::now();
            let (allocator, list) = &work.fetch;
            // SAFETY: the list's last run was waited for; live buffers; the
            // fence and event are ours, under the submission lock.
            let ran = unsafe {
                (|| -> windows::core::Result<()> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    #[cfg(feature = "diagnostics")]
                    let wbi_tok = wbi::begin_standalone(list, || {
                        format!("card_back pieces={} bytes={total}", pieces.len())
                    });
                    for &(i, lo, hi, at) in &pieces {
                        list.CopyBufferRegion(fetched, at, &plan.ranges[i].shadow.buffer, lo as u64, (hi - lo) as u64);
                    }
                    #[cfg(feature = "diagnostics")]
                    wbi::end_standalone(list, wbi_tok, "card_back");
                    list.Close()?;
                    #[cfg(feature = "diagnostics")]
                    wbi::probe_detail(&self.device, "card_back_before", || {
                        format!("pieces={} bytes={total}", pieces.len())
                    });
                    crate::residency::execute_command_lists(&self.queue, &[Some(list.cast()?)]);
                    self.card_sent();
                    *submitted += 1;
                    self.queue.Signal(&self.fence, *submitted)?;
                    let was_working = working(false);
                    let waited = wait_fence_checked(Some(&self.device), &self.fence, *submitted, self.event, "card_back");
                    stood(waiting);
                    working(was_working);
                    waited.map_err(|_| {
                        windows::core::Error::from_hresult(windows::core::HRESULT(0x887A_0005u32 as i32))
                    })?;
                    #[cfg(feature = "diagnostics")]
                    wbi::check_removed(&self.device, "card_back_after");
                    Ok(())
                })()
            };
            if let Err(e) = ran {
                fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})"));
            }
            {
                use crate::shadow::CARD_STATS;
                CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
                CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
                CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
                CARD_STATS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            let (_fetched_buf, fetched_data) = (fetched.clone(), *data);
            drop(work_guard);
            let mut title = Vec::new();
            for &(i, lo, hi, at) in &pieces {
                // SAFETY: the mapping of the fetched bytes, `total` of
                // them; the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((fetched_data + at as usize) as *const u8, hi - lo) };
                let merged = plan.ranges[i].shadow.card_merge(lo, gpu, &mut title);
                plan.ranges[i].shadow.walls_merged(gpu.len(), merged);
                written[i] += merged;
            }
        } else {
            drop(work_guard);
        }
        for (r, written) in plan.ranges.iter().zip(written) {
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            let (from, to) = r.declared;
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
            let _ = (from, to);
        }
    }

    /// Runs closed lists and waits for them, and with [`late`] for
    /// everything sent to the card before them, which is settled first.
    pub(crate) fn execute(&self, runs: &[&HostList]) {
        // Behind what the title's queues were given before it.
        crate::queue::before_sync();
        let _ = self.submit(runs, &[], false, false);
    }

    /// Runs a closed internal upload-only host list synchronously without
    /// draining title queues (`queue::before_sync`), so it is deadlock-safe
    /// when invoked from `VICTORY_THIN=1` worker threads. Settles in-flight
    /// GPU work and waits for the upload list's fence before returning.
    pub(crate) fn execute_sync_internal(&self, list: &HostList) {
        let _ = self.submit(&[list], &[], false, false);
    }

    /// Probe only (`upscaler-check --combined`, `VICTORY_CHECK_SR_ASYNC=1`):
    /// a closed list of raw barriers and SDK calls goes to the direct queue
    /// behind everything sent before it and is not waited for; `fence` is
    /// signalled with `value` once it has run. No host state tracking or
    /// settling applies: the caller keeps the list's resources alive and
    /// waits for `value` before resetting the list or releasing them. Later
    /// work on the same queue (the compositor's present) runs after it.
    pub(crate) fn execute_unwaited(&self, list: &HostList, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
        // One sender at a time, as for every other submission to this queue.
        let _order = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        let cm_batch = crate::cardmeter::prepare_submit_graphics(crate::cardmeter::QueueKind::Direct, &list.list);
        // SAFETY: a closed list on our queue; the caller keeps it and what it names alive until `value`.
        unsafe {
            crate::residency::execute_command_lists(&self.queue, &[Some(list.list.cast()?)]);
            // Execution has already been submitted. Returning an error here
            // would let the caller release resources without a completion
            // marker. Use the host's fatal GPU path; do not unwind teardown.
            if let Err(e) = self.queue.Signal(fence, value) {
                cm_batch.abandon_after_exec();
                fail(format_args!("combined SR: queue Signal({value}) failed after submission: {e}"));
            }
            cm_batch.commit_external_fence(fence.clone(), value);
            Ok(())
        }
    }

    /// A queue's submission with [`late`]: the host lists `lists`, taken
    /// from the title's, go to the card in `order` and are not waited for.
    /// They join the line of flights and are settled, with the others in
    /// the air, at the next point where what they do can be observed
    /// ([`late`] lists those points); their host lists are reset and kept
    /// for reuse then, as a queue does for the lists it ran.
    pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>) {
        self.execute_parts(lists, order, &[]);
    }

    /// [`Host::execute_late`] of parts of submissions in one: another begins
    /// at each place of `order` in `parts` ([`joins`]).
    pub(crate) fn execute_parts(&self, mut lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        let extra = crate::draw::take_pending_texture_lists();
        if !extra.is_empty() {
            let n = extra.len();
            let mut combined = extra;
            combined.append(&mut lists);
            let mut new_order = Vec::with_capacity(n + order.len());
            new_order.extend(0..n);
            new_order.extend(order.into_iter().map(|i| i + n));
            let shifted_parts: Vec<usize> = parts.iter().map(|&p| p + n).collect();
            return self.execute_parts_inner(combined, new_order, &shifted_parts);
        }
        self.execute_parts_inner(lists, order, parts);
    }

    fn execute_parts_inner(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        if order.is_empty() {
            crate::list::recycle(lists, &order);
            return;
        }
        let prof_go = crate::watch::prof_refresh();
        let t_pre = prof_go.then(std::time::Instant::now);
        for &i in &order {
            let list = lists[i].host();
            if list.has_coming.load(Ordering::Acquire) {
                list.take_coming();
            }
        }
        if let Some(t) = t_pre {
            JOB_GAP_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        late_threads();
        let t_cut = prof_go.then(std::time::Instant::now);
        if let Some(cut) = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            let mixed_compute = async_compute_enabled()
                .then(|| {
                    let first = runs.first()?.is_compute;
                    runs.iter().position(|r| r.is_compute != first)
                })
                .flatten();
            let res = [card_steps::cut_for(&runs), cross::cut_for_intra_raw(&runs), mixed_compute]
                .into_iter()
                .flatten()
                .min();
            if let Some(t) = t_cut {
                JOB_GAP_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            res
        } {
            match split(lists, order, cut) {
                Ok([(lists, order), (more, behind)]) => {
                    let first: Vec<usize> = parts.iter().copied().filter(|&p| p < cut).collect();
                    let second: Vec<usize> = parts.iter().filter(|&&p| p > cut).map(|p| p - cut).collect();
                    self.execute_parts_inner(lists, order, &first);
                    self.execute_parts_inner(more, behind, &second);
                }
                Err((lists, order)) => self.send_late(lists, order, parts),
            }
            return;
        }
        self.send_late(lists, order, parts);
    }

    fn send_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        let apart = split_send();
        let sent = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            self.submit(&runs, parts, true, apart)
        };
        let Some((mut submitted, sent)) = sent else {
            // (Not reached: a submission sent ahead always comes back.)
            crate::list::recycle(lists, &order);
            return;
        };
        let after = std::time::Instant::now();
        let sizes = crate::memory::asked_sizes(order.iter().map(|&i| lists[i].host()));
        let most = {
            let mut line = line();
            line.joined(&sent.back, &sent.texture_back_ranges, &sent.back_copy_ranges);
            let Line { line: items, lists: flying, target, .. } = &mut *line;
            *flying += order.len();
            crate::hang_watch::set_flights_in_air(*flying);
            *target = *submitted;
            crate::hang_watch::note_direct_fence_sent(*target);
            items.push(Late::Run(Flight {
                number: sent.number,
                fence: *target,
                compute_fence: sent.compute_fence,
                lists,
                order,
                card: sent.card,
                back: sent.back,
                own: sent.own,
                cross: sent.cross,
                mid_cross: sent.mid_cross,
                preludes: sent.preludes,
                noncarded_reads: sent.noncarded_reads,
                back_copy_ranges: sent.back_copy_ranges,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
            *flying >= late_most()
        };
        // Published: in the air from here on; the sender sends it.
        if let Some(handoff) = sent.handoff {
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::SendSplit);
            publish(handoff);
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        RELAY_MOVED.notify_one();
        if sizes {
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::LateWait);
            self.settle(&mut submitted, WHY_READ);
        } else if most && relay_exact() {
            // Until there are fewer, not until there are none.
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::LateWait);
            relay_wait(WHY_MOST, |line| line.lists < late_most());
        } else if most {
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::LateWait);
            self.settle(&mut submitted, WHY_MOST);
        } else {
            LINE_MOVED.notify_one();
        }
        drop(submitted);
        crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::Idle);
        // Published or relayed: `victory-late-wait` (`late_helper`) is already
        // poked by every landing (`relay_land` sets `poke = true` and notifies
        // `LINE_MOVED`) to reset and recycle landed lists off the `victory-submit`
        // critical path (`VICTORY_SUBMIT_LAND_ASYNC=0` restores synchronous `land()`).
        let async_land = relay() && crate::toggled!("VICTORY_SUBMIT_LAND_ASYNC");
        if !apart && !async_land {
            let _landing = crate::timeline::span("landed lists reset and given back");
            land();
        }
        AFTER_SEND.fetch_add(after.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Dual submission counters returned by present-copy execution (`P0-A8`):
    /// - `flight_number` tracks logical landing order (`FINISHED` / `p.ahead` reuse);
    /// - `direct_fence` tracks the actual `host.fence` value signalled on `self.queue`
    ///   (for GPU-fence consumers such as `GpuRecorder` and `sampled::sent`).
    ///
    /// Returns `None` if an async-published present copy had to be cancelled
    /// (e.g. command list interface cast failure; its reserved monotonic fence
    /// is still signalled so `line()`/`relay` never stall, `P1-9 (A1)`).
    fn execute_own_direct(&self, list: &HostList, async_ticket: bool) -> Option<PresentSubmission> {
        late_threads();
        if async_ticket {
            // Fast path on `victory-send` (`P0-A1`): MUST consume the pre-reserved
            // `(number, fence)` ticket and NEVER fall back to `execute_own()`,
            // `execute()`, or `self.submitted.lock()`.
            let Some((number, fence)) = SENDER_PRESENT_TICKET.take() else {
                fail(format_args!("async present executed without a pre-reserved ticket"));
            };
            let cl = match list.list.cast::<ID3D12CommandList>() {
                Ok(cl) => cl,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        number,
                        fence,
                        "async present cancelled: command list cast to ID3D12CommandList failed"
                    );
                    // Always signal the reserved monotonic fence or abort fatally so
                    // `line()` / `relay` never stall behind an unsignalled fence.
                    // SAFETY: live queue and fence on `victory-send`.
                    if let Err(se) = unsafe { self.queue.Signal(&self.fence, fence) } {
                        fail(format_args!("async present cast ({e}) and fallback signal ({se}) failed"));
                    }
                    note_sent_fence(fence);
                    self.card_sent();
                    LINE_MOVED.notify_one();
                    RELAY_MOVED.notify_one();
                    return None;
                }
            };
            let lists = [Some(cl)];
            self.wait_compute_on_direct_for_present();
            let cm_batch = crate::cardmeter::prepare_submit(crate::cardmeter::QueueKind::Direct, &lists);
            // SAFETY: `list` is closed and owned by the presenter's `ahead` ring;
            // `victory-send` executes all `SENDS` items in strict monotonic fence order.
            let signalled = unsafe {
                crate::residency::execute_command_lists(&self.queue, &lists);
                self.queue.Signal(&self.fence, fence)
            };
            if let Err(e) = signalled {
                cm_batch.abandon_after_exec();
                fail(format_args!("a present copy sent ahead could not be followed by a signal ({e})"));
            }
            note_sent_fence(fence);
            self.card_sent();
            cm_batch.commit(fence);
            LINE_MOVED.notify_one();
            RELAY_MOVED.notify_one();
            return Some(PresentSubmission { flight_number: number, direct_fence: fence });
        }
        let Ok(cl) = list.list.cast::<ID3D12CommandList>() else {
            tracing::warn!("present copy cancelled: command list cast to ID3D12CommandList failed");
            return None;
        };
        let lists = [Some(cl)];
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        wait_sent();
        *submitted += 1;
        let fence = *submitted;
        let number = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        self.wait_compute_on_direct_for_present();
        let cm_batch = crate::cardmeter::prepare_submit(crate::cardmeter::QueueKind::Direct, &lists);
        // SAFETY: `list` is a closed command list owned by the presenter's
        // `ahead` ring; `self.fence` is serialized under `self.submitted`.
        let signalled = unsafe {
            crate::residency::execute_command_lists(&self.queue, &lists);
            self.queue.Signal(&self.fence, fence)
        };
        if let Err(e) = signalled {
            cm_batch.abandon_after_exec();
            fail(format_args!("a present copy sent ahead could not be followed by a signal ({e})"));
        }
        note_sent_fence(fence);
        self.card_sent();
        cm_batch.commit(fence);
        {
            let mut line = line();
            let Line { line: items, lists: flying, target, .. } = &mut *line;
            *flying += 1;
            crate::hang_watch::set_flights_in_air(*flying);
            *target = fence;
            crate::hang_watch::note_direct_fence_sent(fence);
            items.push(Late::Run(Flight {
                number,
                fence,
                compute_fence: 0,
                lists: Vec::new(),
                order: Vec::new(),
                card: None,
                back: Vec::new(),
                own: None,
                cross: None,
                mid_cross: Vec::new(),
                preludes: None,
                noncarded_reads: cross::empty_noncarded_reads(),
                back_copy_ranges: Vec::new(),
                texture_back_ranges: Vec::new(),
            }));
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        Some(PresentSubmission { flight_number: number, direct_fence: fence })
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a
    /// flight ([`late_free_present`]): not waited for, settled with the
    /// others. The caller keeps the list and does not reset it before the
    /// submission whose number comes back has finished ([`FINISHED`]); 0 if
    /// it ran and was waited for after all.
    #[allow(dead_code)]
    fn execute_own(&self, list: &HostList) -> PresentSubmission {
        late_threads();
        let Some((submitted, sent)) = self.submit(&[list], &[], true, false) else {
            return PresentSubmission::default();
        };
        let number = sent.number;
        let fence = *submitted;
        {
            let mut line = line();
            line.joined(&sent.back, &sent.texture_back_ranges, &sent.back_copy_ranges);
            let Line { line: items, lists: flying, target, .. } = &mut *line;
            *flying += 1;
            crate::hang_watch::set_flights_in_air(*flying);
            *target = fence;
            crate::hang_watch::note_direct_fence_sent(*target);
            items.push(Late::Run(Flight {
                number,
                fence: *target,
                compute_fence: sent.compute_fence,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                own: sent.own,
                cross: sent.cross,
                mid_cross: sent.mid_cross,
                preludes: sent.preludes,
                noncarded_reads: sent.noncarded_reads,
                back_copy_ranges: sent.back_copy_ranges,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        PresentSubmission { flight_number: number, direct_fence: fence }
    }

    /// Pure-CPU command-list recording half of [`Host::send_published`]
    /// (`VICTORY_SEND_PRESENT_PACE` pre-recording): records preludes, `own`,
    /// `cross_copy`, `card_sync`, and `card_check` without touching
    /// `self.queue` or `HostHeap` slots, so `victory-send` can overlap
    /// Frame N+1 Wave 1 recording with Frame N's `Present` pacing window.
    fn prepare_published(&self, mut h: Handoff, allow_wait: bool) -> Result<PreparedHandoff, Box<Handoff>> {
        // Pre-recording while pacing a preceding `SendItem::Present` must NEVER
        // enter `sender_wait`: `victory-send` is the sole thread that signals the
        // preceding present fence and executes `prepared_q`, so blocking here
        // would self-deadlock. Return `Err(Box::new(h))` so the caller puts `h`
        // back at the front of `SENDS` and executes it after `Present`.
        if !allow_wait && h.flown && self.card_results_low() {
            return Err(Box::new(h));
        }
        crate::hang_watch::set_send(crate::hang_watch::SendStage::RecordUploads);
        let began = std::time::Instant::now();
        let split = Split::begin_sending();
        let _stage = crate::timeline::span("sending: copies in the card's memory");
        // Kick off parallel recording of `own_record`, `cross_copy`, and
        // `prelude_jobs` on `victory-prelude-0..3` BEFORE `send::take` and
        // `card_record` so independent D3D12 command lists record concurrently
        // with the BAR upload copy and `card_sync`.
        let prelude_jobs = std::mem::take(&mut h.prelude_jobs);
        let prelude_slot = h.prelude_slot.take();
        let own_record = h.own_record.take();
        let mut cross_job = h.cross_slot.take().map(|slot| PooledCrossJob {
            ops: std::mem::take(&mut h.cross_ops),
            uploads: std::mem::take(&mut h.cross_uploads),
            slot,
        });
        // W3-C1: When `card_sync` will be deferred into `h.lists[0]` (Enhanced
        // Barriers + narrow access + non-empty `dirty`), fuse `cross_copy` onto
        // the tail of `card_sync`'s open command list instead of resetting,
        // closing, and submitting a separate `CROSS_WORK` command list.
        let fused_cross = if cross_job.is_some()
            && h.take.as_ref().is_some_and(|t| !t.dirty.is_empty())
            && self.can_defer_card_sync()
        {
            cross_job.take()
        } else {
            None
        };
        let mut inline_preludes: Vec<(usize, u32, PreludePlan)> = Vec::new();
        let mut inline_own: Option<card_steps::OwnRecord> = None;
        let mut inline_cross: Option<PooledCrossJob> = None;
        let prelude_flight = if !prelude_jobs.is_empty() || own_record.is_some() || cross_job.is_some() {
            match PooledPreludeFlight::start(prelude_jobs, own_record, cross_job) {
                Ok(flight) => Some(flight),
                Err((jobs, own, cross)) => {
                    inline_preludes = jobs;
                    inline_own = own;
                    inline_cross = cross;
                    None
                }
            }
        } else {
            None
        };
        // The compare's results start from the beginning only when no plan
        // is out: until every flight ahead of this one has landed (those
        // published behind it have no plan yet, and only this thread sends
        // them). Ahead of it is every flight with a lower fence value, and
        // each has been sent by now, so the wait ends: the values are given
        // under the submission lock in the order of publishing, this thread
        // sends the published ones in that order, and one sent under the
        // lock (the present's copy, a submission from before the split was
        // switched on) was on the queue before the lock was let go, which is
        // before this one was published. Those hold plans too: left out,
        // their plans stayed out and the results never started again.
        if allow_wait && h.flown && self.card_results_low() {
            let waiting = std::time::Instant::now();
            sender_wait(|line| !line.settling && !line.line.iter().any(|l| matches!(l, Late::Run(f) if f.fence < h.fence)));
            SEND_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        // Start post-submission `card_check` recording on `victory-check`
        // BEFORE awaiting `victory-take` (`send::take`) so check command-list
        // recording overlaps the BAR upload copy as well as `card_sync`.
        // Always record `card_check` as a `DIRECT` list (executed after
        // `self.queue.Wait(cf, h.compute_fence)` on compute submissions) so
        // `shared.differs_vram` and `shadow.before` never race across queues.
        if let Some(take) = h.take.as_mut() {
            if take.prepared_check.is_none() {
                take.prepared_check =
                    self.prepare_card_check(&take.declared, &take.looked, &take.dirty, h.flown, false);
            }
            if let Some(pending) = take.pending_send_take.take() {
                take.own = pending.wait();
            }
        }
        let mut card =
            h.take.take().and_then(|take| self.card_record(take, None, h.flown, false, fused_cross));
        let mut cross_cl: Option<ID3D12CommandList> = None;
        if let Some(flight) = prelude_flight {
            cross_cl = flight.finish(
                &mut h.lists,
                #[cfg(feature = "diagnostics")]
                &mut h.list_seqs,
                prelude_slot,
            );
        } else {
            if let Some(own_rec) = inline_own {
                own_rec.record();
            }
            if !inline_preludes.is_empty() {
                let mut owned = Vec::with_capacity(inline_preludes.len());
                for (slot, wl, plan) in inline_preludes {
                    if let Some((prelude, alloc, prelude_wbi)) = record_prelude_pooled(&plan, wl) {
                        h.lists[slot] = Some(prelude);
                        owned.push(alloc);
                        #[cfg(feature = "diagnostics")]
                        if wbi_trace_on() {
                            h.list_seqs[slot] = prelude_wbi;
                        }
                        #[cfg(not(feature = "diagnostics"))]
                        let _ = prelude_wbi;
                    }
                }
                if let Some(slot) = prelude_slot {
                    *slot.0.lock().unwrap_or_else(|e| e.into_inner()) = owned;
                }
            }
            if let Some(job) = inline_cross {
                cross_cl = cross::record_into(self, &job.ops, job.uploads, job.slot);
            }
        }
        // Under Pure Enhanced Barriers, `card_check` emits explicit buffer barriers
        // (`ALL_SHADING | COPY -> COMPUTE_SHADING`), so splitting `ExecuteCommandLists`
        // at `check_cut` is redundant and only adds kernel/scheduler gaps.
        let coalesce_exec = coalesce_card_exec() && self.enhanced_barriers() && place::narrow_access();
        let mut check_cut: Option<usize> = None;
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            if h.is_compute || (!h.lists.is_empty() && !coalesce_exec) {
                check_cut = Some(h.lists.len());
            }
            h.lists.push(Some(check));
            #[cfg(feature = "diagnostics")]
            if wbi_trace_on() {
                h.list_tags.push("card_check".to_owned());
                h.list_seqs.push(card.as_ref().map_or(0, |c| c.check_wbi));
                h.list_ops.push(None);
            }
        }
        // Splice mid-submission cross-shadow GPU copy lists in descending
        // `before_run_idx` order so earlier `h.firsts` indices stay valid,
        // BEFORE index-0 `cross_cl` and `card_sync` shift all indices by +1.
        for (before_run_idx, ops, slot) in h.mid_cross.drain(..).rev() {
            if let Some(cl) = cross::record_into(self, &ops, Vec::new(), slot) {
                let pos = h.firsts[before_run_idx];
                h.lists.insert(pos, Some(cl));
                #[cfg(feature = "diagnostics")]
                if wbi_trace_on() {
                    h.list_tags.insert(pos, "mid_cross".to_owned());
                    h.list_seqs.insert(pos, 0);
                    h.list_ops.insert(pos, None);
                }
                for first in &mut h.firsts[before_run_idx..] {
                    *first += 1;
                }
                if let Some(c) = &mut check_cut
                    && *c >= pos
                {
                    *c += 1;
                }
            }
        }
        if let Some(cl) = cross_cl {
            h.lists.insert(0, Some(cl));
            #[cfg(feature = "diagnostics")]
            if wbi_trace_on() {
                h.list_tags.insert(0, "cross_copy".to_owned());
                h.list_seqs.insert(0, 0);
                h.list_ops.insert(0, None);
            }
            h.firsts.iter_mut().for_each(|first| *first += 1);
            if let Some(c) = &mut check_cut {
                *c += 1;
            }
        }
        if let Some(sync_cl) = card.as_mut().and_then(|c| c.sync.take()) {
            h.lists.insert(0, Some(sync_cl));
            #[cfg(feature = "diagnostics")]
            if wbi_trace_on() {
                h.list_tags.insert(0, "card_sync".to_owned());
                h.list_seqs.insert(0, card.as_ref().map_or(0, |c| c.sync_wbi));
                h.list_ops.insert(0, None);
            }
            h.firsts.iter_mut().for_each(|first| *first += 1);
            if let Some(c) = &mut check_cut {
                *c += 1;
            }
        }
        // Carry any non-deferred `card_sync` spans prepared right before its
        // `ExecuteCommandLists` into `execute_prepared` so they commit strictly
        // after `self.queue.Signal(&self.fence, h.fence)` succeeds (`P1-01b`).
        let sync_meter = card.as_mut().and_then(|c| c.sync_meter.take());
        // The plan goes with its flight before the card can reach it.
        if let Some(card) = card {
            let mut line = line();
            match line.line.iter_mut().find_map(|l| match l {
                Late::Run(f) if f.number == h.number => Some(f),
                _ => None,
            }) {
                Some(flight) => flight.card = Some(card),
                None => fail(format_args!("a published submission is not in the line (VICTORY_SUBMIT_SPLIT)")),
            }
        }
        split.part(4);
        Ok(PreparedHandoff { h, check_cut, began, split, sync_meter })
    }

    /// GPU submission half of [`Host::send_published`]: waits on `HostHeap`
    /// records, writes `card_steps` slots, executes the pre-recorded command
    /// lists on `self.queue`, and signals `h.fence` in strict monotonic order.
    fn execute_prepared(&self, prepared: PreparedHandoff) {
        #[cfg_attr(not(feature = "diagnostics"), allow(unused_mut))]
        let PreparedHandoff { mut h, mut check_cut, began, split, sync_meter } = prepared;
        crate::hang_watch::set_send(crate::hang_watch::SendStage::WaitHeapRecords);
        let mut stage = crate::timeline::span("sending: waiting for the heaps' records");
        let heaps_began = std::time::Instant::now();
        drop(h.heaps);
        if crate::heap_marks::on() {
            crate::heap_marks::heaps_waited(heaps_began.elapsed().as_nanos() as u64);
        }
        // The slots that waited for a texture's host copy, before the
        // lists that may read them run.
        crate::descriptor::make_waiting();
        // The slots its steps on the card fill, after the records.
        if let Some(slots) = h.slots.take() {
            stage.next("sending: the slots steps on the card fill");
            slots.write();
        }
        split.part(15);
        crate::hang_watch::set_send(crate::hang_watch::SendStage::ExecuteLists);
        stage.next("sending: the lists");
        // When it runs on the card, for the timeline.
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            h.lists.insert(0, Some(ahead));
            h.lists.push(Some(behind));
            if wbi_trace_on() {
                h.list_tags.insert(0, "stamp_ahead".to_owned());
                h.list_tags.push("stamp_behind".to_owned());
                h.list_seqs.insert(0, 0);
                h.list_seqs.push(0);
                h.list_ops.insert(0, None);
                h.list_ops.push(None);
            }
            h.firsts.iter_mut().for_each(|first| *first += 1);
            if let Some(c) = &mut check_cut {
                *c += 1;
            }
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        let mut cuts: Vec<usize> = h.parts.iter().filter_map(|&n| h.firsts.get(n).copied()).collect();
        if let Some(c) = check_cut
            && c > 0
            && c < h.lists.len()
        {
            cuts.push(c);
        }
        cuts.sort_unstable();
        cuts.dedup();
        let mut cm_direct = crate::cardmeter::prepare_submit(crate::cardmeter::QueueKind::Direct, &h.lists);
        if let Some(sm) = sync_meter {
            cm_direct.extend(sm);
        }
        let cm_compute = if h.is_compute && !h.compute_lists.is_empty() {
            Some(crate::cardmeter::prepare_submit(
                crate::cardmeter::QueueKind::Compute,
                &h.compute_lists,
            ))
        } else {
            None
        };
        let mut compute_failed: Option<windows::core::Error> = None;
        // SAFETY: closed lists; the fence is ours, and its value was given
        // under the submission lock, in the order of this thread's sends.
        let signalled = unsafe {
            if h.is_compute
                && let (Some(cq), Some(cf), Some(d2c_fence)) = (
                    self.compute_queue.as_ref(),
                    self.compute_fence.as_ref(),
                    self.d2c_fence.as_ref(),
                )
            {
                let pre_end = check_cut.unwrap_or(h.lists.len()).min(h.lists.len());
                if pre_end > 0 {
                    crate::residency::execute_command_lists(&self.queue, &h.lists[..pre_end]);
                }
                let d2c = self.d2c_val.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = self.queue.Signal(d2c_fence, d2c);
                let _ = cq.Wait(d2c_fence, d2c);
                if !h.compute_lists.is_empty() {
                    crate::residency::execute_command_lists(cq, &h.compute_lists);
                }
                // Check Compute `Signal` immediately before advancing `compute_sent`
                // or queuing a Direct `Wait` on an unsignalled fence (`P1-01a`).
                if let Err(e) = cq.Signal(cf, h.compute_fence) {
                    compute_failed = Some(e);
                    Ok(())
                } else {
                    self.compute_sent.fetch_max(h.compute_fence, Ordering::Release);
                    if pre_end < h.lists.len() {
                        let _ = self.queue.Wait(cf, h.compute_fence);
                        crate::residency::execute_command_lists(&self.queue, &h.lists[pre_end..]);
                    }
                    self.queue.Signal(&self.fence, h.fence)
                }
            } else {
                let wait_c = h.direct_wait_compute.min(self.compute_sent.load(Ordering::Acquire));
                if wait_c > 0
                    && let Some(cf) = self.compute_fence.as_ref()
                {
                    let _ = self.queue.Wait(cf, wait_c);
                }
                #[cfg(feature = "diagnostics")]
                let batch_exec = if wbi_trace_on() && !wbi_sync_list() {
                    wbi::before_submit(&self.device, "send_published", h.number, &h.list_tags);
                    wbi::note_exec_batch(h.number, &h.list_seqs, &h.list_tags)
                } else {
                    0
                };
                let mut from = 0;
                for to in cuts.into_iter().chain([h.lists.len()]) {
                    if from >= to {
                        continue;
                    }
                    #[cfg(feature = "diagnostics")]
                    if wbi_sync_list() {
                        let total = h.lists.len();
                        for i in from..to {
                            let tag = h.list_tags.get(i).map_or("?", String::as_str);
                            let lseq = h.list_seqs.get(i).copied().unwrap_or(0);
                            let ops = h.list_ops.get(i).and_then(|o| o.as_deref());
                            wbi::before_list(&self.device, "send_published", i, total, tag, &h.list_tags);
                            let exec_seq = wbi::note_exec(h.number, lseq, tag.to_owned());
                            crate::residency::execute_command_lists(&self.queue, &h.lists[i..i + 1]);
                            wbi::after_list(
                                &self.device,
                                &self.queue,
                                exec_seq,
                                "send_published",
                                i,
                                total,
                                tag,
                                &h.list_tags,
                                ops,
                            );
                        }
                    } else {
                        crate::residency::execute_command_lists(&self.queue, &h.lists[from..to]);
                    }
                    #[cfg(not(feature = "diagnostics"))]
                    crate::residency::execute_command_lists(&self.queue, &h.lists[from..to]);
                    from = to;
                }
                #[cfg(feature = "diagnostics")]
                if wbi_trace_on() && !wbi_sync_list() {
                    wbi::after_submit(
                        &self.device,
                        &self.queue,
                        batch_exec,
                        "send_published",
                        h.number,
                        &h.list_tags,
                        &h.list_seqs,
                        &h.list_ops,
                    );
                }
                self.queue.Signal(&self.fence, h.fence)
            }
        };
        #[cfg(feature = "diagnostics")]
        crate::timeline::sent(sending, h.fence, stamp, false);
        if let Some(e) = compute_failed {
            cm_direct.abandon_after_exec();
            if let Some(cm_c) = cm_compute {
                cm_c.abandon_after_exec();
            }
            fail(format_args!("async compute submission could not be followed by a signal ({e})"));
        }
        if let Err(e) = signalled {
            cm_direct.abandon_after_exec();
            if let Some(cm_c) = cm_compute {
                cm_c.abandon_after_exec();
            }
            fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
        }
        note_sent_fence(h.fence);
        self.card_sent();
        cm_direct.commit(h.fence);
        for &id in &h.hudless_ids {
            crate::streamline::hudless_set_submit_fence(id, h.fence);
        }
        if let Some(cm_c) = cm_compute {
            cm_c.commit(h.compute_fence);
        }
        split.part(5);
        SEND_STATS[0].fetch_add(1, Ordering::Relaxed);
        SEND_STATS[1].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    /// [`sender`]: the rest of [`Host::submit`] for a published submission
    /// ([`split_send`]), without the submission lock.
    fn send_published(&self, h: Handoff) {
        if let Ok(prepared) = self.prepare_published(h, true) {
            self.execute_prepared(prepared);
        }
    }

    /// Waits for the card to run every flight in the air ([`late`]) and
    /// does what they left to do, as [`Host::execute`] does for one
    /// submission after its wait: the pieces their shaders wrote in copies
    /// in the card's memory are fetched and merged (each once), the ranges
    /// they declared in the other copies are compared and copied back
    /// (each byte once, whichever flights declared it), and then, in the
    /// order they were given: their bottom-of-pipe writes and the fence
    /// signals behind them. `submitted` is the submission lock's value;
    /// `why` one of the `WHY_` places. Nothing happens if nothing flies.
    ///
    /// Everything in the air is settled, never the first flights alone:
    /// the merge writes the copies' CPU side, which a flight still on the
    /// card may be writing too.
    fn settle(&self, submitted: &mut u64, why: usize) {
        if !late() {
            return;
        }
        if relay() {
            // Nothing is settled here: the thread that lands flights does
            // it, in order, and this waits until nothing is in the air and
            // nothing is being landed. Every point that settled before
            // comes here, so each still sees title memory, fences and
            // bottom-of-pipe values as after a settle.
            relay_wait(why, |line| line.line.is_empty() && !line.settling);
            return;
        }
        let was_working = working(true);
        let _settling = crate::timeline::span("settling flights");
        let mut counted = false;
        loop {
            let items = {
                let mut line = line();
                if line.line.is_empty() {
                    line.settling = false;
                    break;
                }
                line.settling = true;
                line.written.clear();
                flight::sync_written_hull(&line.written);
                line.lists = 0;
                crate::hang_watch::set_flights_in_air(0);
                std::mem::take(&mut line.line)
            };
            let flights = items.iter().filter(|i| matches!(i, Late::Run(_))).count();
            if !counted {
                counted = true;
                LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
                LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
            }
            LATE_STATS[11].fetch_add(flights as u64, Ordering::Relaxed);
            if flights > 0 {
                submitting(2, flights);
                let waiting = std::time::Instant::now();
                // SAFETY: the fence and event are ours, under the
                // submission lock; `submitted` is the last value signalled.
                unsafe {
                    working(false);
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(Some(*submitted));
                    let waited = wait_fence_checked(Some(&self.device), &self.fence, *submitted, self.event, "settle_late");
                    stood(waiting);
                    working(true);
                    if let Err(err) = waited {
                        tracing::warn!(?err, target = *submitted, "submissions sent ahead wait failed");
                    }
                }
                self.wait_compute_idle();
                let gpu = waiting.elapsed();
                LATE_STATS[12].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                LATE_WAITED[why.min(10)].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::copystat::card_waited(gpu.as_micros() as u64, || {
                    format!("{flights} submissions sent ahead, settled together")
                });
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = items
                        .iter()
                        .filter_map(|i| match i {
                            Late::Run(f) => Some(f),
                            _ => None,
                        })
                        .flat_map(|f| f.order.iter().map(|&i| f.lists[i].host()))
                        .collect();
                    #[cfg(feature = "diagnostics")]
                    wbi::log_failed_runs(&runs);
                    fail(format_args!(
                        "host GPU device removed after {flights} submissions sent ahead (VICTORY_LATE_WAIT=1) of {} lists{}{}",
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                submitting(3, flights);
                let copying = std::time::Instant::now();
                let mut seen = std::collections::HashSet::new();
                let mut back: Vec<Declared> = Vec::new();
                for item in &items {
                    let Late::Run(flight) = item else {
                        continue;
                    };
                    if let Some(card) = &flight.card {
                        self.card_back(card, submitted, &mut seen);
                    }
                    for (shadow, ranges) in &flight.back {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => {
                                for range in ranges {
                                    if !all.contains(range) {
                                        all.push(*range);
                                    }
                                }
                            }
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                hand_back(&back);
                let back_us = copying.elapsed().as_micros() as u64;
                COPY_BACK[0].fetch_add(back_us, Ordering::Relaxed);
                HUD_XFER_BACK_US.fetch_add(back_us, Ordering::Relaxed);
            }
            // In the order given: what tells the title the card is done.
            let mut last = 0;
            let mut landed = Vec::new();
            for item in items {
                match item {
                    Late::Run(mut flight) => {
                        last = flight.number;
                        for &i in &flight.order {
                            read_backs(flight.lists[i].host());
                        }
                        if let Some(card) = flight.card {
                            self.card_done(card);
                        }
                        if let Some(cross) = flight.cross {
                            cross::give_back(cross);
                        }
                        for cross in flight.mid_cross {
                            cross::give_back(cross);
                        }
                        if let Some(preludes) = flight.preludes {
                            give_back_preludes(preludes);
                        }
                        for detached in &mut flight.lists {
                            detached.release_tables();
                            detached.release_scratch();
                        }
                        landed.push((flight.lists, flight.order));
                    }
                    Late::Write(at, what, bytes) => {
                        what.write(at as *mut u8, bytes);
                    }
                    Late::Signal(fence, value) => crate::fence::set(fence.as_this(), value),
                }
            }
            if last > 0 {
                FINISHED.store(last, Ordering::Release);
                bury(last);
            }
            line().landed.extend(landed);
        }
        if counted {
            self.log_messages();
            submitting(0, 0);
            // What was settled may be what a queue stands at, and the
            // caller may not be one that looks (a read-back, a present).
            if why != WHY_CARD_DONE {
                line().poke = true;
                LINE_MOVED.notify_one();
            }
        }
        working(was_working);
    }

    /// For a submission of `runs` that refreshes the ranges `stale` of host
    /// copies, which flights may be writing and the title wrote too
    /// ([`stale_under_flights`]): the flights land first. `ranges` are
    /// those of the submission's one asking, which is made again.
    ///
    /// With [`card_steps`] only the flights that declared them: a range of
    /// a copy nobody declared any more is refreshed like any other. What
    /// they landed is title memory written, so everything is asked and
    /// looked at again; what is left after three times waits as before.
    fn settle_stale(
        &self,
        submitted: &mut u64,
        runs: &[&HostList],
        mut stale: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
        ranges: &[(usize, usize)],
    ) {
        if relay_exact() && card_steps::stage() > 0 {
            for _ in 0..3 {
                #[cfg(feature = "diagnostics")]
                blame_stale(&stale);
                relay_wait(WHY_STALE, |_| stale.iter().all(|(shadow, from, to)| !shadow.writes_pending_in(*from, *to)));
                crate::watch::ask_once(ranges);
                stale = stale_under_flights(runs);
                if stale.is_empty() {
                    return;
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        blame_stale(&stale);
        self.settle(submitted, WHY_STALE);
        crate::watch::ask_once(ranges);
    }

    /// [`Host::execute`], or with `late` the first half of
    /// [`Host::execute_late`]: the lists are prepared and sent, and what is
    /// to be done once they have run comes back with the submission lock
    /// still held.
    ///
    /// `parts`: the lists of `runs` at which another part begins
    /// ([`joins`]): those go to the queue in calls of their own, one after the
    /// other, as they would have.
    ///
    /// `publish` ([`split_send`], with `late`): the submission is prepared and
    /// published, and the thread that sends submissions sends it
    /// (`Sent::handoff`); else it is sent here, after every one published.
    fn submit<'a>(
        &'a self,
        runs: &[&HostList],
        parts: &[usize],
        late: bool,
        publish: bool,
    ) -> Option<(std::sync::MutexGuard<'a, u64>, Sent)> {
        let called = std::time::Instant::now();
        for &list in runs {
            if list.has_coming.load(Ordering::Acquire) {
                list.take_coming();
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_begins();
        // One submission at a time from preparation to copy-back: snapshots
        // and the ranges shaders write are per host copy, not per submission.
        let mut stage = crate::timeline::span("submit: the submission lock");
        let mut timing = (late && submission_timing()).then(|| SubmissionTiming::new(called, runs.len(), parts.len() + 1));
        let mut next = |name| {
            stage.next(name);
            if let Some(timing) = &mut timing {
                timing.next(name);
            }
        };
        crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::WaitSubmissionLock);
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        // What goes to the queue from here goes behind what was published
        // (with `VICTORY_SUBMIT_SPLIT` unset nothing ever is, and this
        // returns at once).
        if !publish {
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::SendSplit);
            wait_sent();
        }
        next("submit: upscaling bookkeeping");
        // Upscalings these lists recorded, in submission order: the next
        // present tags the latest (frame generation).
        let mut hudless_ids: Vec<u64> = Vec::new();
        for run in runs {
            let id = run.take_upscale();
            if crate::streamline::fsr::ml_active() {
                let camera = std::mem::take(&mut run.deferred().framegen_camera);
                crate::streamline::submitted(id, Some(camera));
            } else if id != 0 {
                crate::streamline::submitted(id, None);
            }
            let id = run.take_hudless();
            if id != 0 {
                // `P0-1 (A7)`: hold with un-retirable `u64::MAX` until
                // `ExecuteCommandLists` + `Signal` succeeds and binds the
                // actual signalled direct fence (avoiding `*submitted + 1`
                // prediction skew from intervening non-relay `card_back`).
                crate::streamline::hudless_submitted(id, u64::MAX);
                hudless_ids.push(id);
            }
        }
        let was_working = working(true);
        submitting(1, runs.len());
        #[cfg(feature = "diagnostics")]
        wbi::probe_detail(&self.device, "submit_enter", || format!("runs={} late={late}", runs.len()));
        // The round of the heaps' records asked for when the title submitted
        // these lists, if that is known (`crate::heap_marks`, 0: not).
        let heaps_mark = if late { crate::heap_marks::needed() } else { 0 };
        // Else with [`heap_sync_first`]: the heaps' records begun now, beside
        // the planning of steps done on the card and the look at flights.
        let first_heaps = (late && heaps_mark == 0 && heap_sync_first()).then(crate::descriptor::begin_sync_heaps);
        let ahead = Split::begin();
        SPLIT[11].fetch_add(called.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let mut batch = Batch::reused();
        // Wave 15 Rank #3 (`VICTORY_CARD_STEPS_BEFORE_ASK`, default ON): run
        // `self.card_steps` (~0.5ms, independent of `asked_first`) BEFORE
        // `watch::ask_first` so `own.list()` joins the single async `ask_first`
        // call instead of forcing ~5.8/f synchronous `watch::ask_more` syscalls.
        let card_steps_before_ask = crate::toggled!("VICTORY_CARD_STEPS_BEFORE_ASK");
        let (mut own, card_steps_clear) = if late && card_steps_before_ask {
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::CardSteps);
            next("submit: steps given to the card");
            let res = match self.card_steps(runs, publish && off_line()) {
                card_steps::CardSteps::Clear => (None, true),
                card_steps::CardSteps::Taken(taken) => (Some(taken), false),
                card_steps::CardSteps::Fallback => (None, false),
            };
            #[cfg(feature = "diagnostics")]
            wbi::probe(&self.device, "submit_after_card_steps");
            ahead.part(12);
            res
        } else {
            (None, false)
        };
        // `VICTORY_ASK_FIRST`: kick off the submission's write-watch asking
        // immediately from pre-built `DeferredSummary::ask_ranges` (~0.02 ms),
        // scanning any unsummarized list (such as `own.list()` from card_steps)
        // inline so `victory-ask` always overlaps with `Batch::copy_spans` and
        // `cross::plan`.
        let asked_first = (late && crate::watch::first() && !upcheck::on()).then(|| {
            let t_sp = crate::watch::prof_refresh().then(std::time::Instant::now);
            batch.ranges.clear();
            // 256-entry stack direct-mapped `(first_page, last_page)` tag cache
            // drops ~70–80% of duplicate cross-list global-CBV `ask_ranges` in ~1ns.
            let mut dedup_tags = [(usize::MAX, 0usize); 256];
            let mut last_cb = 0usize;
            for list in own
                .as_ref()
                .filter(|_| card_steps_before_ask)
                .map(|o| o.list())
                .into_iter()
                .chain(runs.iter().copied())
            {
                let def = list.deferred();
                collect_deferred_ask_ranges(&def, &mut last_cb, &mut batch.ranges, &mut dedup_tags);
            }
            if let Some(t) = t_sp {
                SUBMIT_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            SPLIT[8].fetch_add(ahead.so_far(), Ordering::Relaxed);
            let first = crate::watch::ask_first(&batch.ranges);
            ahead.part(0);
            first
        });
        // Whether flights were settled for the sweep meanwhile.
        let mut settled_for_sweep = false;
        let card_steps_clear = if late && !card_steps_before_ask {
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::CardSteps);
            next("submit: steps given to the card");
            let (o, clear) = match self.card_steps(runs, publish && off_line()) {
                card_steps::CardSteps::Clear => (None, true),
                card_steps::CardSteps::Taken(taken) => (Some(taken), false),
                card_steps::CardSteps::Fallback => (None, false),
            };
            own = o;
            #[cfg(feature = "diagnostics")]
            wbi::probe(&self.device, "submit_after_card_steps");
            ahead.part(12);
            clear
        } else {
            card_steps_clear
        };
        crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::WaitFlights);
        next("submit: waiting for flights it reads from");
        let mut waited_for_flights = false;
        if !late {
            self.settle(&mut submitted, WHY_SYNC);
        } else if own.is_none()
            && !card_steps_clear
            && let Some(why) = late_blocked(runs)
        {
            waited_for_flights = true;
            if relay_exact() && why == WHY_READ {
                // Only until the flights that may write what is read have
                // landed: their copy-back's end, not the card's other work.
                relay_wait(why, |line| {
                    blocked_by(line.blocking(), runs, false).is_none() && !card_steps::copied_read(&card_steps::copies(line), runs)
                });
            } else {
                self.settle(&mut submitted, why);
            }
        }
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_settle");
        ahead.part(13);
        // Descriptors the title copied into placed heaps directly, before
        // command lists that index those slots are submitted. (Begun first:
        // again after a wait for flights, whose landings wrote title memory,
        // as the round began here saw them; the first is not waited for.)
        // With a mark (`crate::heap_marks`): that round, unless the
        // submission waited for flights, whose landings came after it.
        let heaps_synced = match first_heaps {
            Some(first) if !waited_for_flights => {
                HEAP_SYNC_FIRST[0].fetch_add(1, Ordering::Relaxed);
                first
            }
            first => {
                crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::HeapSync);
                if let Some(first) = first {
                    HEAP_SYNC_FIRST[1].fetch_add(1, Ordering::Relaxed);
                    std::mem::forget(first);
                }
                if heaps_mark != 0 && !waited_for_flights {
                    crate::descriptor::begin_sync_heaps_after(heaps_mark)
                } else {
                    crate::descriptor::begin_sync_heaps()
                }
            }
        };
        // That list runs first, and is one of the submission's from here on.
        let with: Vec<&HostList>;
        let runs = match &own {
            Some(own) => {
                with = std::iter::once(own.list()).chain(runs.iter().copied()).collect();
                &with[..]
            }
            None => runs,
        };
        let parts: Vec<usize> = parts.iter().map(|&n| n + usize::from(own.is_some())).collect();
        next("submit: the sweep");
        let behind = late && flying();
        // Before this submission counts as started: what the sweep lets go
        // of is named by no list, and nothing runs now (behind flights the
        // sweep waits for a submission that finds none in the air: there is
        // one at every present).
        static SWEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if !behind {
            if upcheck::on() {
                upcheck::at_rest(self);
                sweep();
            } else {
                trigger_sweep();
            }
            SWEPT.store(now_ms(), Ordering::Relaxed);
        } else if late_free_present()
            && now_ms() > SWEPT.load(Ordering::Relaxed) + self.sweep_every_ms()
            && sweep_ahead()
            && !upcheck::on()
        {
            trigger_sweep();
            SWEPT.store(now_ms(), Ordering::Relaxed);
        } else if late_free_present() && now_ms() > SWEPT.load(Ordering::Relaxed) + self.sweep_every_ms() {
            // With the present sent ahead nothing else brings a moment
            // with nothing in the air: one is made for the sweep.
            self.settle(&mut submitted, WHY_SYNC);
            settled_for_sweep = true;
            if upcheck::on() {
                upcheck::at_rest(self);
            }
            sweep();
            SWEPT.store(now_ms(), Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_sweep");
        let mut behind = late && flying();
        next("submit: gathering what to ask about");
        // Kept alive until submission end, activated right after `find + askK`
        // so `victory-wide` helpers stay awake across `stage_noncarded_conflicts`
        // -> `refresh_front` -> `flush_all` without waking prematurely.
        let mut _hot = None;
        let this_submission = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        // The ranges shaders write are counted for it (with the relay).
        crate::shadow::preparing(this_submission);
        let started = std::time::Instant::now();
        ahead.part(14);
        #[cfg(feature = "diagnostics")]
        let lock = (started - called).as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::Submissions, 1);
        let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
        #[cfg(feature = "diagnostics")]
        let mut list_tags: Vec<String> = if wbi_trace_on() { Vec::with_capacity(2 * runs.len()) } else { Vec::new() };
        #[cfg(feature = "diagnostics")]
        let mut list_seqs: Vec<u32> = if wbi_trace_on() { Vec::with_capacity(2 * runs.len()) } else { Vec::new() };
        #[cfg(feature = "diagnostics")]
        let mut list_ops: Vec<Option<Vec<String>>> =
            if wbi_trace_on() { Vec::with_capacity(2 * runs.len()) } else { Vec::new() };
        // Where each run's lists start in `lists`.
        let mut firsts = Vec::with_capacity(runs.len());
        let split = Split::begin();
        // The time a settle of flights takes inside this preparing: the
        // wait for the card and the copy-back have their own places on the
        // frame line (run 92 showed them twice, "preparing" 250 ms for 135).
        let mut settled = std::time::Duration::ZERO;
        // One write-watch asking for everything the submission refreshes:
        // per copy, the span of its refreshed ranges.
        let mut cross_plan = cross::Plan::default();
        let mut mid_cross_plan = Vec::new();
        let prof_sub = crate::watch::prof_refresh();
        let mut send_waited = false;
        {
            let t_spans = prof_sub.then(std::time::Instant::now);
            let mut extra_ranges: Vec<(usize, usize)> = Vec::new();
            if asked_first.is_some() {
                // `ask_first` was launched early from `summary.ask_ranges` (and
                // inline-scanned `own.list()` when `card_steps_before_ask` is
                // on); build `batch.spans` now while `victory-ask` runs
                // concurrently, and collect any newly-watched (or post-ask
                // `own.list()`) ranges into `extra_ranges` for `ask_more`.
                if !card_steps_before_ask
                    && let Some(own) = &own
                {
                    let def = own.list().deferred();
                    let mut last_cb = 0usize;
                    let mut tags = [(usize::MAX, 0usize); 256];
                    collect_deferred_ask_ranges(&def, &mut last_cb, &mut extra_ranges, &mut tags);
                }
                batch.copy_spans(runs, &parts);
                extra_ranges.extend_from_slice(&batch.extra_ask_ranges);
                batch.ranges.extend_from_slice(&extra_ranges);
            } else {
                batch.copy_spans(runs, &parts);
                let Batch { spans, ranges, pre_front_due, .. } = &mut batch;
                ranges.clear();
                ranges.extend(spans.iter().filter(|s| s.shadow().asked_ahead()).map(|s| (s.from, s.to)));
                ranges.extend(pre_front_due.iter().filter(|t| t.asks_watch()).filter_map(|t| {
                    let (at, len) = t.memory();
                    (len > 0).then(|| (at, at.saturating_add(len)))
                }));
            }
            if let Some(t) = t_spans {
                SUBMIT_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let t_xplan = prof_sub.then(std::time::Instant::now);
            cross::check_intra_raw(runs);
            if (behind || crate::shadow::has_gpu_resident()) && cross::on() {
                cross_plan = cross::plan(&batch, runs);
                if cross_plan.has_waits() {
                    cross::note_fallback_wait();
                    if !cross_plan.other_waits.is_empty() {
                        cross::note_other_wait();
                    }
                    let settling = std::time::Instant::now();
                    if relay_exact() {
                        let waits = std::mem::take(&mut cross_plan.waits);
                        let other_waits = std::mem::take(&mut cross_plan.other_waits);
                        relay_wait(WHY_STALE, |line| cross::waits_cleared(line, &waits, &other_waits));
                    } else {
                        self.settle(&mut submitted, WHY_STALE);
                    }
                    settled += settling.elapsed();
                    waited_for_flights = true;
                    behind = late && flying();
                    if behind || crate::shadow::has_gpu_resident() {
                        cross_plan = cross::plan(&batch, runs);
                        if cross_plan.has_waits() {
                            let settling = std::time::Instant::now();
                            self.settle(&mut submitted, WHY_STALE);
                            settled += settling.elapsed();
                            behind = false;
                            if crate::shadow::has_gpu_resident() {
                                cross_plan = cross::plan(&batch, runs);
                                cross_plan.waits.clear();
                                cross_plan.other_waits.clear();
                            } else {
                                cross_plan.clear();
                            }
                        }
                    } else {
                        cross_plan.clear();
                    }
                }
                for &(lo, hi) in &cross_plan.extra_ask {
                    if !batch.ranges.iter().any(|&(a, b)| a <= lo && hi <= b) {
                        if asked_first.is_some() {
                            extra_ranges.push((lo, hi));
                        }
                        batch.ranges.push((lo, hi));
                    }
                }
            }
            // W10-1: Plan mid-submission cross-shadow copies BEFORE `first.wait()`
            // so it overlaps with `victory-ask` (`askK` wait window, ~0.00ms
            // critical-path cost), gated on `!batch.gpu_write_ranges.is_empty()`.
            if cross::on() && cross::splice_on() && !batch.gpu_write_ranges.is_empty() {
                mid_cross_plan = cross::plan_mid_cross(runs);
            }
            if let Some(t) = t_xplan {
                SUBMIT_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            SPLIT[8].fetch_add(split.so_far(), Ordering::Relaxed);
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::WriteWatch);
            next("submit: asking the write watch");
            match asked_first {
                // Begun beside the first steps: waited for here. Made again,
                // whole, if flights were waited for or settled since (what
                // they landed is title memory written); else only what `own`
                // and cross-shadow writers added (if any) is checked via `ask_more`.
                Some(first) => {
                    let t_aw = prof_sub.then(std::time::Instant::now);
                    first.wait();
                    if let Some(t) = t_aw {
                        ASK_WAIT_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    ASKED_FIRST[0].fetch_add(1, Ordering::Relaxed);
                    if waited_for_flights || settled_for_sweep {
                        ASKED_FIRST[1].fetch_add(1, Ordering::Relaxed);
                        crate::watch::ask_once(&batch.ranges);
                    } else if !extra_ranges.is_empty() {
                        let t_am = prof_sub.then(std::time::Instant::now);
                        if crate::watch::ask_more(&extra_ranges) {
                            ASKED_FIRST[2].fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(t) = t_am {
                            ASK_WAIT_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                    }
                }
                None => crate::watch::ask_once(&batch.ranges),
            }
            split.part(0);
            next("submit: title bytes under flights' writes");
            // Behind flights: the title wrote memory that a flight's shaders
            // may write too, and this submission refreshes it. The flights
            // are settled, and the asking made again: the copy-back wrote
            // title memory, which other copies of it must see.
            if upcheck::on() {
                upcheck::order(runs);
                if behind {
                    upcheck::reads(runs);
                }
            }
            let t_s1_0 = prof_sub.then(std::time::Instant::now);
            if crate::watch::is_kept() {
                batch.refresh_ahead_snap_if_stale();
            } else {
                batch.ahead_snap.clear();
                batch.ahead_snap_epoch = 0;
            }
            if let Some(t) = t_s1_0 {
                SPLIT1_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            // Keep `victory-wide` helpers awake across this submission's passes
            // (`stage_noncarded_conflicts` -> `refresh_front` -> `flush_all`)
            // starting right here, AFTER `find + askK` so workers don't wake
            // prematurely and fall back asleep before the first pass.
            _hot = Some(crate::shadow::hot());
            let t_s1_1 = prof_sub.then(std::time::Instant::now);
            // Wave 15 Rank #3: run `stage_noncarded_conflicts` (which touches ONLY
            // non-carded shadows) BEFORE `wait_send_taken()` (which drains carded
            // `Card::staging`), overlapping `1.35ms` `wait_send_taken()` even on
            // submissions that also have `stale_cands`.
            let stale_cands = if behind {
                batch.stale_candidates_with(&cross_plan.writers)
            } else {
                Vec::new()
            };
            let mut noncarded_staged = false;
            if behind && cross::on() {
                noncarded_staged = true;
                if let Some(wait_val) = cross::stage_noncarded_conflicts(
                    self,
                    &mut batch,
                    &cross_plan.writers,
                    &mut cross_plan.uploads,
                ) {
                    cross::note_noncarded_wait();
                    let waiting = std::time::Instant::now();
                    if publish {
                        wait_sent_fence(wait_val);
                    }
                    // SAFETY: `self.fence` and `self.event` are serialised under `submitted`.
                    unsafe { wait_host_fence(&self.fence, wait_val, self.event, "cross_noncarded") };
                    let waited = waiting.elapsed();
                    if prof_sub {
                        SPLIT1_PROF[6].fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
                    }
                    SUBMISSION_US[1].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
                    settled += waited;
                }
            }
            let stale = if !stale_cands.is_empty() {
                // Ensure any prior published submission's async `send::take` has
                // finished reading `Card::staging` before `stale_under_flights`
                // mutates CPU mirrors.
                wait_send_taken();
                send_waited = true;
                batch.finish_stale_under_flights(stale_cands)
            } else {
                Vec::new()
            };
            if let Some(t) = t_s1_1 {
                SPLIT1_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            if !stale.is_empty() {
                let t_s1_2 = prof_sub.then(std::time::Instant::now);
                let settling = std::time::Instant::now();
                self.settle_stale(&mut submitted, runs, stale, &batch.ranges);
                settled += settling.elapsed();
                behind = late && flying();
                if (behind || crate::shadow::has_gpu_resident()) && cross::on() {
                    cross_plan = cross::plan(&batch, runs);
                    noncarded_staged = false;
                    if cross_plan.has_waits() {
                        let settling = std::time::Instant::now();
                        self.settle(&mut submitted, WHY_STALE);
                        crate::watch::ask_once(&batch.ranges);
                        settled += settling.elapsed();
                        behind = false;
                        if crate::shadow::has_gpu_resident() {
                            cross_plan = cross::plan(&batch, runs);
                            cross_plan.waits.clear();
                            cross_plan.other_waits.clear();
                        } else {
                            cross_plan.clear();
                        }
                    }
                } else {
                    cross_plan.clear();
                }
                if crate::watch::is_kept() {
                    crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
                } else {
                    batch.ahead_snap.clear();
                }
                if let Some(t) = t_s1_2 {
                    SPLIT1_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
            }
            if !noncarded_staged
                && behind
                && cross::on()
                && let Some(wait_val) = cross::stage_noncarded_conflicts(
                    self,
                    &mut batch,
                    &cross_plan.writers,
                    &mut cross_plan.uploads,
                )
            {
                cross::note_noncarded_wait();
                let waiting = std::time::Instant::now();
                if publish {
                    wait_sent();
                }
                // Fallback wait only if a non-carded conflict could not be staged
                // as a GPU-ordered transient upload copy.
                // SAFETY: `self.fence` and `self.event` are serialised under `submitted`.
                unsafe { wait_host_fence(&self.fence, wait_val, self.event, "cross_noncarded") };
                let waited = waiting.elapsed();
                if prof_sub {
                    SPLIT1_PROF[6].fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
                }
                SUBMISSION_US[1].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
                settled += waited;
            }
        }
        split.part(1);
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_watch");
        // What flights in the air may write.
        let air = line().written.clone();
        if !send_waited {
            // Ensure any prior published submission's async `send::take` has
            // finished reading `Card::staging` before `refresh_front` /
            // `run_deferred` mutates CPU mirrors or uses `victory-wide`.
            wait_send_taken();
        }
        next("submit: refreshes ahead of writes");
        if refresh_front() {
            batch.refresh_front(runs, &parts);
        } else if ahead_of_writes() {
            batch.refresh_ahead(runs, |list, i| own.as_ref().is_some_and(|own| own.takes(list, i)));
        }
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_refresh_front");
        next("submit: the lists' steps");
        let guest_start = usize::from(own.is_some());
        let guest_runs = &runs[guest_start..];
        let is_compute_sub = async_compute_enabled()
            && !guest_runs.is_empty()
            && guest_runs.iter().all(|r| r.is_compute);
        let mut compute_lists: Vec<Option<ID3D12CommandList>> = Vec::new();
        let mut compute_pre_keep: Vec<Prelude> = Vec::new();
        let mut compute_bridge_prelude: Option<Prelude> = None;
        let mut compute_written_tex: Vec<usize> = Vec::new();
        let mut compute_read_tex: Vec<usize> = Vec::new();
        let mut prelude_jobs: Vec<(usize, usize, PreludePlan)> = Vec::new();
        if is_compute_sub {
            self.reclaim_async_compute_preludes();
            // If `own` (`card_steps`) is attached, run it on `DIRECT` before `d2c_fence`.
            if let Some(own_list) = own.as_ref().map(|o| o.list()) {
                own_list.run_deferred(&mut batch, &air, |_| false);
                firsts.push(lists.len());
                let uploads = own_list.prelude_uploads(&mut batch);
                if let Some(plan) = own_list.plan_prelude(uploads) {
                    let slot = lists.len();
                    lists.push(None);
                    #[cfg(feature = "diagnostics")]
                    if wbi_trace_on() {
                        let wl = own_list.wbi_list.load(Ordering::Acquire);
                        list_tags.push(format!("prelude(L{wl},own=true)"));
                        list_seqs.push(0);
                        list_ops.push(None);
                    }
                    prelude_jobs.push((slot, 0, plan));
                }
                own_list.apply_enhanced_layouts();
                lists.push(own_list.list.cast().ok());
                #[cfg(feature = "diagnostics")]
                if wbi_trace_on() {
                    let wl = own_list.wbi_list.load(Ordering::Acquire);
                    let np = own_list.pipelines.lock().unwrap_or_else(|e| e.into_inner()).len();
                    list_tags.push(format!("title(L{wl},own=true,pipes={np})"));
                    list_seqs.push(wl);
                    let ops = wbi_sync_on().then(|| own_list.wbi_ops.lock().unwrap_or_else(|e| e.into_inner()).clone());
                    list_ops.push(ops);
                }
            }
            let mut bridge_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();
            let mut bridge_enhanced: Vec<crate::barriers::Texture> = Vec::new();
            let mut bridge_seen: Vec<usize> = Vec::new();
            let mut compute_tex_state: std::collections::HashMap<
                usize,
                (u32, std::sync::Arc<crate::resource::HostTexture>),
            > = std::collections::HashMap::new();
            let mut compute_enhanced_tex: std::collections::HashMap<
                usize,
                std::sync::Arc<crate::resource::HostTexture>,
            > = std::collections::HashMap::new();
            for (rel_idx, list) in guest_runs.iter().enumerate() {
                let n = guest_start + rel_idx;
                let own_bits = own.as_ref().and_then(|own| own.bits_for(list));
                list.run_deferred(&mut batch, &air, |i| {
                    own_bits
                        .and_then(|bits| bits.get(i / 64))
                        .is_some_and(|&w| (w >> (i % 64)) & 1 != 0)
                });
                firsts.push(lists.len());
                // Record any texture prelude uploads or depth-twin syncs on `DIRECT`
                // before `d2c_fence` so compute never reads un-uploaded textures or
                // stale depth twins (and `u.twin.behind` propagates cleanly).
                let uploads = list.prelude_uploads(&mut batch);
                if (!uploads.is_empty()
                    || list.has_twins.load(Ordering::Relaxed)
                    || list.has_card_scatter.load(Ordering::Acquire))
                    && let Some(plan) = list.plan_prelude(uploads)
                {
                    // `plan_prelude` transitions textures to `first` and pre-stores
                    // `last` assuming `list` runs directly on `DIRECT`; restore
                    // `first` so `bridge_barriers` transitions the exact post-prelude
                    // GPU state (`first -> COMMON`) before `d2c_fence`.
                    let states = list.states.lock().unwrap_or_else(|e| e.into_inner());
                    for (&ptr, &(raw_first, _, ref copy)) in states.iter() {
                        copy.state.store(raw_first, Ordering::Relaxed);
                        bridge_seen.retain(|&p| p != ptr);
                    }
                    drop(states);
                    let slot = lists.len();
                    lists.push(None);
                    #[cfg(feature = "diagnostics")]
                    if wbi_trace_on() {
                        let wl = list.wbi_list.load(Ordering::Acquire);
                        list_tags.push(format!("compute_pre_direct(L{wl})"));
                        list_seqs.push(0);
                        list_ops.push(None);
                    }
                    prelude_jobs.push((slot, n, plan));
                }
                let mut pre_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();
                {
                    let states = list.states.lock().unwrap_or_else(|e| e.into_inner());
                    for (&ptr, &(raw_first, raw_last, ref copy)) in states.iter() {
                        let first = compute_legal_state(raw_first);
                        let last = compute_legal_state(raw_last);
                        if !compute_read_tex.contains(&ptr) {
                            compute_read_tex.push(ptr);
                        }
                        if ((first | last) & (0x8 | 0x400)) != 0 && !compute_written_tex.contains(&ptr) {
                            compute_written_tex.push(ptr);
                        }
                        if !bridge_seen.contains(&ptr) {
                            bridge_seen.push(ptr);
                            let real = copy.state.swap(0, Ordering::AcqRel);
                            if real != 0 {
                                bridge_barriers.push(transition(
                                    &copy.texture,
                                    D3D12_RESOURCE_STATES(real as i32),
                                    D3D12_RESOURCE_STATE_COMMON,
                                ));
                            }
                        }
                        let cur = compute_tex_state.get(&ptr).map_or(0u32, |&(s, _)| s);
                        if cur != first {
                            pre_barriers.push(transition(
                                &copy.texture,
                                D3D12_RESOURCE_STATES(cur as i32),
                                D3D12_RESOURCE_STATES(first as i32),
                            ));
                        }
                        compute_tex_state.insert(ptr, (last, copy.clone()));
                    }
                }
                if list.has_enhanced.load(Ordering::Relaxed) {
                    let enh = list.enhanced_stated.lock().unwrap_or_else(|e| e.into_inner());
                    for (copy, _, _, written) in enh.iter() {
                        let ptr = std::sync::Arc::as_ptr(copy) as usize;
                        if !compute_read_tex.contains(&ptr) {
                            compute_read_tex.push(ptr);
                        }
                        if *written && !compute_written_tex.contains(&ptr) {
                            compute_written_tex.push(ptr);
                        }
                        if !bridge_seen.contains(&ptr) {
                            bridge_seen.push(ptr);
                            // Queue-common Enhanced layouts (`0/1/3/6/7/8`) are
                            // natively shareable between DIRECT and COMPUTE; only
                            // Direct-only layouts (`2/4/5/9/10/11/18..=23`) need
                            // bridging on Direct before `d2c_fence`.
                            bridge_enhanced.extend(crate::barriers::bridge_direct_only_to_common(copy));
                        }
                        compute_enhanced_tex.entry(ptr).or_insert_with(|| copy.clone());
                    }
                    drop(enh);
                    let kept = list.enhanced_keep.lock().unwrap_or_else(|e| e.into_inner());
                    for copy in kept.iter() {
                        let ptr = std::sync::Arc::as_ptr(copy) as usize;
                        if !compute_read_tex.contains(&ptr) {
                            compute_read_tex.push(ptr);
                        }
                        if !bridge_seen.contains(&ptr) {
                            bridge_seen.push(ptr);
                            bridge_enhanced.extend(crate::barriers::bridge_direct_only_to_common(copy));
                        }
                    }
                    drop(kept);
                    list.apply_enhanced_layouts();
                }
                if let Some(cl) = self.record_compute_barriers(&pre_barriers, &[], &mut compute_pre_keep) {
                    compute_lists.push(Some(cl));
                }
                compute_lists.push(list.list.cast().ok());
            }
            if let Some((cl, prel)) = self.record_direct_bridge_barriers(&bridge_barriers, &bridge_enhanced) {
                lists.push(Some(cl));
                #[cfg(feature = "diagnostics")]
                if wbi_trace_on() {
                    list_tags.push("compute_bridge_direct".to_owned());
                    list_seqs.push(0);
                    list_ops.push(None);
                }
                compute_bridge_prelude = Some(prel);
            }
            let mut epi_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();
            let mut epi_enhanced: Vec<crate::barriers::Texture> = Vec::new();
            for (_, (end_state, copy)) in compute_tex_state {
                if end_state != 0 {
                    epi_barriers.push(transition(
                        &copy.texture,
                        D3D12_RESOURCE_STATES(end_state as i32),
                        D3D12_RESOURCE_STATE_COMMON,
                    ));
                }
            }
            for copy in compute_enhanced_tex.values() {
                // Only bridge Compute-only layouts (`24..=29`); never clobber
                // title-specified queue-common layouts (`0/1/3/6/7/8`).
                epi_enhanced.extend(crate::barriers::bridge_compute_only_to_common(copy));
            }
            if let Some(cl) = self.record_compute_barriers(&epi_barriers, &epi_enhanced, &mut compute_pre_keep) {
                compute_lists.push(Some(cl));
            }
        } else {
            for (n, list) in runs.iter().enumerate() {
                let own_bits = own.as_ref().and_then(|own| own.bits_for(list));
                list.run_deferred(&mut batch, &air, |i| {
                    own_bits
                        .and_then(|bits| bits.get(i / 64))
                        .is_some_and(|&w| (w >> (i % 64)) & 1 != 0)
                });
                firsts.push(lists.len());
                // (None unless `VICTORY_PRELUDE_UPLOADS=1`.)
                let uploads = list.prelude_uploads(&mut batch);
                if let Some(plan) = list.plan_prelude(uploads) {
                    let slot = lists.len();
                    lists.push(None);
                    #[cfg(feature = "diagnostics")]
                    if wbi_trace_on() {
                        let wl = list.wbi_list.load(Ordering::Acquire);
                        let is_own = own.is_some() && n == 0;
                        list_tags.push(format!("prelude(L{wl},own={is_own})"));
                        list_seqs.push(0);
                        list_ops.push(None);
                    }
                    prelude_jobs.push((slot, n, plan));
                }
                list.apply_enhanced_layouts();
                lists.push(list.list.cast().ok());
                #[cfg(feature = "diagnostics")]
                if wbi_trace_on() {
                    let wl = list.wbi_list.load(Ordering::Acquire);
                    let is_own = own.is_some() && n == 0;
                    let np = list.pipelines.lock().unwrap_or_else(|e| e.into_inner()).len();
                    list_tags.push(format!("title(L{wl},own={is_own},pipes={np})"));
                    list_seqs.push(wl);
                    let ops = wbi_sync_on().then(|| list.wbi_ops.lock().unwrap_or_else(|e| e.into_inner()).clone());
                    list_ops.push(ops);
                }
            }
        }
        // When `publish` is true (`VICTORY_SUBMIT_SPLIT=1`), hand planned
        // preludes directly to `victory-send` so `victory-prelude-0..3` record
        // them in parallel with `card_record` off `victory-submit`'s critical
        // path. On synchronous/non-published paths, record them right here.
        let mut handoff_preludes: Vec<(usize, u32, PreludePlan)> = Vec::new();
        let mut prelude_work: Option<PreludeWork> = None;
        let mut prelude_slot: Option<PreludeSlot> = None;
        crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::ListSteps);
        if !prelude_jobs.is_empty() {
            if publish {
                let mut pooled_jobs = Vec::with_capacity(prelude_jobs.len());
                for (slot, n, plan) in prelude_jobs {
                    if !plan.scatter.is_empty() {
                        if let Some((prelude, prelude_wbi)) = runs[n].record_prelude(&plan) {
                            lists[slot] = Some(prelude);
                            #[cfg(feature = "diagnostics")]
                            if wbi_trace_on() {
                                list_seqs[slot] = prelude_wbi;
                            }
                            #[cfg(not(feature = "diagnostics"))]
                            let _ = prelude_wbi;
                        }
                    } else {
                        #[cfg(feature = "diagnostics")]
                        let wl = runs[n].wbi_list.load(Ordering::Acquire);
                        #[cfg(not(feature = "diagnostics"))]
                        let wl = {
                            let _ = n;
                            0u32
                        };
                        pooled_jobs.push((slot, wl, plan));
                    }
                }
                if !pooled_jobs.is_empty() {
                    let (work, slot) = prepare_preludes();
                    prelude_work = Some(work);
                    prelude_slot = Some(slot);
                    handoff_preludes = pooled_jobs;
                }
            } else {
                for (slot, n, plan) in prelude_jobs {
                    if let Some((prelude, prelude_wbi)) = runs[n].record_prelude(&plan) {
                        lists[slot] = Some(prelude);
                        #[cfg(feature = "diagnostics")]
                        if wbi_trace_on() {
                            list_seqs[slot] = prelude_wbi;
                        }
                        #[cfg(not(feature = "diagnostics"))]
                        let _ = prelude_wbi;
                    }
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_run_deferred");
        batch.fill();
        if !batch.deferred_preupload.is_empty()
            && let Some((wait_val, fallback)) = cross::stage_deferred_preuploads(self, &mut batch, &mut cross_plan.uploads)
        {
            cross::note_noncarded_wait();
            let waiting = std::time::Instant::now();
            if publish {
                wait_sent_fence(wait_val);
            }
            // SAFETY: `self.fence` and `self.event` are serialised under `submitted`.
            unsafe { wait_host_fence(&self.fence, wait_val, self.event, "cross_noncarded_deferred") };
            let waited = waiting.elapsed();
            SUBMISSION_US[1].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
            settled += waited;
            if batch.ahead_snap.is_empty() && crate::watch::is_kept() {
                crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
            }
            for (dst, from, to) in fallback {
                Batch::update_with(&batch.ahead_snap, &dst, from, to);
            }
        }
        next("submit: the last refreshes");
        // If a cross-shadow writer finished `copy_back_done` on the relay thread
        // after our `cross::plan` snapshot, update only the exact disjoint dirty
        // source slices (never via `batch.add`, which collapses disjoint slices
        // of a 174 MiB heap into a single full-heap bounding box).
        if !cross_plan.writers.is_empty() {
            if batch.ahead_snap.is_empty() && crate::watch::is_kept() {
                crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
            }
            for &(ref writer, lo, hi) in &cross_plan.writers {
                if !writer.writes_pending_in(lo, hi)
                    && !writer.nothing_new_raw(&batch.ahead_snap, lo, hi - lo)
                {
                    Batch::update_with(&batch.ahead_snap, writer, lo, hi);
                }
            }
        }
        batch.flush();
        drop(_hot.take());
        crate::watch::ask_once_end();
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_flush");
        split.part(2);
        next("submit: snapshots");
        // The snapshots of the ranges shaders may write, if they were left
        // for now (`crate::shadow::wide_back`): the refreshes are done, the
        // lists have not gone to the card.
        // (With `VICTORY_SNAP_BESIDE=1` on the kept threads, while this one
        // goes on to the copies in the card's memory.)
        #[cfg(feature = "diagnostics")]
        let snapshots = std::time::Instant::now();
        let mut snapping = None;
        if snap_beside() {
            snapping = Some(crate::shadow::snapshots_beside());
        } else {
            crate::shadow::take_snapshots();
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::SnapshotUs, snapshots.elapsed().as_micros() as u64);
        // Waits for the snapshots; its time is counted with theirs.
        let snapped = |snapping: &mut Option<crate::shadow::Beside>| {
            if let Some(snapping) = snapping.take() {
                #[cfg(feature = "diagnostics")]
                let waiting = std::time::Instant::now();
                snapping.join();
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::SnapshotUs, waiting.elapsed().as_micros() as u64);
            }
        };
        split.part(3);
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_snapshots");
        next("submit: copies in the card's memory");
        // Copies in the card's memory: what changed on their CPU side goes
        // up ahead of the lists, and a compare of what the shaders may
        // write follows them in the same submission.
        let flown = late && relay();
        // (Published: the thread that sends it waits, for the flights it sent.)
        if flown && !publish && self.card_results_low() {
            snapped(&mut snapping);
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_MOST);
            settled += settling.elapsed();
        }
        let t_ctake = prof_sub.then(std::time::Instant::now);
        // What shaders may write through views they pick: last, so that no
        // refresh of this submission leaves it alone.
        let picked = crate::picked::declare(runs);
        for (shadow, at, len) in &picked.written {
            shadow.writing(*at, *len);
        }
        let declared = batch.take_declared();
        // Commit write-combined GPU-resident writes strictly in `Host::submit`
        // order (after `cross::plan` resolved prior writers for this submission)
        // so parallel `victory-list-*` translation cannot race `GPU_RESIDENT_MAP`.
        for (writer, lo, hi) in batch.take_resident_writes() {
            crate::shadow::gpu_resident_record(&writer, lo, hi);
        }
        // Published: what goes up is taken here, before the next
        // submission's steps and refreshes write the CPU sides ([`send`]);
        // the list that sends it is recorded by the thread that sends.
        // Ensure any async `CROSS_RING` BAR WC copies queued on `victory-take`
        // during `stage_noncarded_conflicts` have completed + `_mm_sfence()`d
        // before `card_take` queues the next `TakeJob` or `publish` submits to GPU.
        self.wait_cross_copied();
        let (mut card, take) = if publish {
            (
                None,
                self.card_take(
                    &declared,
                    &picked,
                    Some(&mut *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner())),
                    None,
                    true,
                    Some(&mut batch.placed),
                    false,
                ),
            )
        } else {
            (self.card_before(&declared, &picked, flown, false), None)
        };
        if let Some(t) = t_ctake {
            SUBMIT_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        let t_snap = prof_sub.then(std::time::Instant::now);
        // (Before anything writes the copies again.)
        snapped(&mut snapping);
        if let Some(t) = t_snap {
            SUBMIT_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_card_before");
        let t_placed = prof_sub.then(std::time::Instant::now);
        // The sends are taken: from here on the references hold what the
        // copies in the lists put.
        for (shadow, at, bytes) in batch.placed.drain(..) {
            shadow.placed_copy(at, &bytes);
        }
        if let Some(t) = t_placed {
            SUBMIT_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        let coalesce_exec = coalesce_card_exec() && self.enhanced_barriers() && place::narrow_access();
        let mut check_cut: Option<usize> = None;
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            if is_compute_sub || (!lists.is_empty() && !coalesce_exec) {
                check_cut = Some(lists.len());
            }
            lists.push(Some(check));
            #[cfg(feature = "diagnostics")]
            if wbi_trace_on() {
                list_tags.push("card_check".to_owned());
                list_seqs.push(card.as_ref().map_or(0, |c| c.check_wbi));
                list_ops.push(None);
            }
        }
        let t_xprep = prof_sub.then(std::time::Instant::now);
        let noncarded_reads = if late {
            cross::collect_noncarded_reads(
                &batch,
                runs,
                &declared,
                &picked.written,
                &cross_plan.ops,
                &mid_cross_plan,
                &cross_plan.uploads,
            )
        } else {
            cross::empty_noncarded_reads()
        };
        // Capture cross-shadow alias copy footprints (`mid_cross_plan` + `cross_plan`)
        // before `mid_cross_plan` / `cross_plan.uploads` are consumed so Direct
        // `CopyBufferRegion(reader, writer)` waits on any in-flight Compute write to
        // `writer` (`P1-2`, e.g. `VICTORY_WC_NO_BACK` GPU-resident aliases).
        let mut cross_read_shadows: Vec<usize> = Vec::new();
        let mut cross_written_shadows: Vec<usize> = Vec::new();
        if is_compute_sub || async_compute_enabled() {
            for (writer, _, _) in &cross_plan.writers {
                cross_read_shadows.push(std::sync::Arc::as_ptr(writer) as usize);
            }
            for op in &cross_plan.ops {
                cross_read_shadows.push(std::sync::Arc::as_ptr(&op.writer) as usize);
                cross_written_shadows.push(std::sync::Arc::as_ptr(&op.reader) as usize);
            }
            for pre in &cross_plan.uploads {
                for (shadow, _) in &pre.items {
                    cross_written_shadows.push(std::sync::Arc::as_ptr(shadow) as usize);
                }
            }
            for (_, ops) in &mid_cross_plan {
                for op in ops {
                    cross_read_shadows.push(std::sync::Arc::as_ptr(&op.writer) as usize);
                    cross_written_shadows.push(std::sync::Arc::as_ptr(&op.reader) as usize);
                }
            }
        }
        let mut mid_cross_works: Vec<cross::CrossWork> = Vec::new();
        let mut mid_cross_handoff: Vec<(usize, Vec<cross::CrossOp>, cross::CrossSlot)> = Vec::new();
        if !mid_cross_plan.is_empty() {
            if publish {
                mid_cross_works.reserve(mid_cross_plan.len());
                mid_cross_handoff.reserve(mid_cross_plan.len());
                for (before_run_idx, ops) in mid_cross_plan {
                    if let Some((work, slot)) = cross::prepare(&ops, &[]) {
                        mid_cross_works.push(work);
                        mid_cross_handoff.push((before_run_idx, ops, slot));
                    }
                }
            } else {
                mid_cross_works.reserve(mid_cross_plan.len());
                for (before_run_idx, ops) in mid_cross_plan.into_iter().rev() {
                    if let Some((cl, work)) = cross::record(self, &ops, Vec::new()) {
                        let pos = firsts[before_run_idx];
                        lists.insert(pos, Some(cl));
                        #[cfg(feature = "diagnostics")]
                        if wbi_trace_on() {
                            list_tags.insert(pos, "mid_cross".to_owned());
                            list_seqs.insert(pos, 0);
                            list_ops.insert(pos, None);
                        }
                        for first in &mut firsts[before_run_idx..] {
                            *first += 1;
                        }
                        if let Some(c) = &mut check_cut
                            && *c >= pos
                        {
                            *c += 1;
                        }
                        mid_cross_works.push(work);
                    }
                }
            }
        }
        let mut cross_work: Option<cross::CrossWork> = None;
        let mut cross_slot: Option<cross::CrossSlot> = None;
        if cross_plan.has_gpu_work() {
            if publish {
                if let Some((work, slot)) = cross::prepare(&cross_plan.ops, &cross_plan.uploads) {
                    cross_work = Some(work);
                    cross_slot = Some(slot);
                }
            } else if let Some((cl, work)) =
                cross::record(self, &cross_plan.ops, std::mem::take(&mut cross_plan.uploads))
            {
                lists.insert(0, Some(cl));
                #[cfg(feature = "diagnostics")]
                if wbi_trace_on() {
                    list_tags.insert(0, "cross_copy".to_owned());
                    list_seqs.insert(0, 0);
                    list_ops.insert(0, None);
                }
                firsts.iter_mut().for_each(|first| *first += 1);
                if let Some(c) = &mut check_cut {
                    *c += 1;
                }
                cross_work = Some(work);
            }
        }
        if let Some(sync_cl) = card.as_mut().and_then(|c| c.sync.take()) {
            lists.insert(0, Some(sync_cl));
            #[cfg(feature = "diagnostics")]
            if wbi_trace_on() {
                list_tags.insert(0, "card_sync".to_owned());
                list_seqs.insert(0, card.as_ref().map_or(0, |c| c.sync_wbi));
                list_ops.insert(0, None);
            }
            firsts.iter_mut().for_each(|first| *first += 1);
            if let Some(c) = &mut check_cut {
                *c += 1;
            }
        }
        if let Some(t) = t_xprep {
            SUBMIT_PROF[7].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        split.part(4);
        let (compute_fence_val, direct_wait_compute) = if is_compute_sub {
            let (written_shadows, read_shadows) = collect_list_shadows(
                runs,
                &declared,
                &picked.written,
                &cross_written_shadows,
                &cross_read_shadows,
            );
            let mut cs = self.compute_submitted.lock().unwrap_or_else(|e| e.into_inner());
            *cs += 1;
            let cf_val = *cs;
            drop(cs);
            self.active_compute.lock().unwrap_or_else(|e| e.into_inner()).push(ActiveComputeFlight {
                fence: cf_val,
                written_textures: compute_written_tex,
                read_textures: compute_read_tex,
                written_shadows,
                read_shadows,
            });
            if !compute_pre_keep.is_empty() {
                COMPUTE_PRELUDE_RETIRE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((cf_val, compute_pre_keep));
            }
            (cf_val, 0u64)
        } else if async_compute_enabled() {
            (
                0u64,
                self.compute_wait_needed(
                    runs,
                    &declared,
                    &picked.written,
                    &cross_written_shadows,
                    &cross_read_shadows,
                ),
            )
        } else {
            (0u64, 0u64)
        };
        if publish {
            let t_pub = prof_sub.then(std::time::Instant::now);
            // Its fence value now, under the lock: what is sent later, by
            // any thread, signals a higher one.
            *submitted += 1;
            if let Some(prel) = compute_bridge_prelude.take() {
                DIRECT_BRIDGE_RETIRE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((*submitted, prel));
            }
            let back = crate::picked::with(declared, &picked.written);
            let mut back_copy_ranges = Vec::new();
            let mut texture_back_ranges = Vec::new();
            let mut writes = Vec::new();
            for list in runs {
                let def = list.deferred();
                for &(_, at, [row, rows, pitch]) in &def.backs {
                    let end = at.saturating_add(rows.saturating_sub(1).saturating_mul(pitch).saturating_add(row));
                    if at < end {
                        back_copy_ranges.push((at, end));
                    }
                }
                texture_back_ranges.extend(def.texture_backs.iter().map(crate::texback::Back::range));
                writes.extend(def.writes.iter().cloned());
            }
            let cpu_us = started.elapsed().saturating_sub(settled).as_micros() as u64;
            SUBMISSION_US[0].fetch_add(cpu_us, Ordering::Relaxed);
            HUD_CPU_SUBMIT_US.fetch_add(cpu_us, Ordering::Relaxed);
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let handoff = Handoff {
                number: this_submission,
                fence: *submitted,
                is_compute: is_compute_sub,
                compute_fence: compute_fence_val,
                direct_wait_compute,
                compute_lists,
                lists,
                firsts,
                parts,
                prelude_jobs: handoff_preludes,
                prelude_slot,
                cross_ops: cross_plan.ops,
                cross_uploads: cross_plan.uploads,
                cross_slot,
                mid_cross: mid_cross_handoff,
                take,
                flown,
                heaps: heaps_synced,
                slots: own.as_mut().and_then(card_steps::Taken::slots),
                own_record: own.as_mut().and_then(card_steps::Taken::take_pending_record),
                hudless_ids,
                #[cfg(feature = "diagnostics")]
                list_tags,
                #[cfg(feature = "diagnostics")]
                list_seqs,
                #[cfg(feature = "diagnostics")]
                list_ops,
            };
            let sent = Sent {
                number: this_submission,
                compute_fence: compute_fence_val,
                card: None,
                back,
                own,
                cross: cross_work,
                mid_cross: mid_cross_works,
                preludes: prelude_work,
                noncarded_reads,
                back_copy_ranges,
                texture_back_ranges,
                writes,
                handoff: Some(Box::new(handoff)),
            };
            batch.give_back();
            working(was_working);
            if let Some(t) = t_pub {
                JOB_GAP_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            return Some((submitted, sent));
        }
        next("submit: waiting for the heaps' records");
        let heaps_began = std::time::Instant::now();
        drop(heaps_synced);
        if crate::heap_marks::on() {
            crate::heap_marks::heaps_waited(heaps_began.elapsed().as_nanos() as u64);
        }
        // The slots that waited for a texture's host copy, before the
        // lists that may read them run.
        crate::descriptor::make_waiting();
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_heaps");
        split.part(15);
        let prepared = std::time::Instant::now();
        next("submit: sending");
        // When it runs on the card, for the timeline.
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            lists.insert(0, Some(ahead));
            lists.push(Some(behind));
            if wbi_trace_on() {
                list_tags.insert(0, "stamp_ahead".to_owned());
                list_tags.push("stamp_behind".to_owned());
                list_seqs.insert(0, 0);
                list_seqs.push(0);
                list_ops.insert(0, None);
                list_ops.push(None);
            }
            firsts.iter_mut().for_each(|first| *first += 1);
            if let Some(c) = &mut check_cut {
                *c += 1;
            }
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        if late {
            *submitted += 1;
            if let Some(prel) = compute_bridge_prelude.take() {
                DIRECT_BRIDGE_RETIRE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((*submitted, prel));
            }
            let mut cuts: Vec<usize> = parts.iter().filter_map(|&n| firsts.get(n).copied()).collect();
            if let Some(c) = check_cut
                && c > 0
                && c < lists.len()
            {
                cuts.push(c);
            }
            cuts.sort_unstable();
            cuts.dedup();
            let mut cm_direct = crate::cardmeter::prepare_submit(crate::cardmeter::QueueKind::Direct, &lists);
            if let Some(sm) = card.as_mut().and_then(|c| c.sync_meter.take()) {
                cm_direct.extend(sm);
            }
            let cm_compute = if is_compute_sub && !compute_lists.is_empty() {
                Some(crate::cardmeter::prepare_submit(
                    crate::cardmeter::QueueKind::Compute,
                    &compute_lists,
                ))
            } else {
                None
            };
            let mut compute_failed: Option<windows::core::Error> = None;
            // SAFETY: closed lists; the fence is ours.
            let signalled = unsafe {
                if is_compute_sub
                    && let (Some(cq), Some(cf), Some(d2c_fence)) = (
                        self.compute_queue.as_ref(),
                        self.compute_fence.as_ref(),
                        self.d2c_fence.as_ref(),
                    )
                {
                    let pre_end = check_cut.unwrap_or(lists.len()).min(lists.len());
                    if pre_end > 0 {
                        crate::residency::execute_command_lists(&self.queue, &lists[..pre_end]);
                    }
                    let d2c = self.d2c_val.fetch_add(1, Ordering::AcqRel) + 1;
                    let _ = self.queue.Signal(d2c_fence, d2c);
                    let _ = cq.Wait(d2c_fence, d2c);
                    if !compute_lists.is_empty() {
                        crate::residency::execute_command_lists(cq, &compute_lists);
                    }
                    // Check Compute `Signal` immediately before advancing `compute_sent`
                    // or queuing a Direct `Wait` on an unsignalled fence (`P1-01a`).
                    if let Err(e) = cq.Signal(cf, compute_fence_val) {
                        compute_failed = Some(e);
                        Ok(())
                    } else {
                        self.compute_sent.fetch_max(compute_fence_val, Ordering::Release);
                        if pre_end < lists.len() {
                            let _ = self.queue.Wait(cf, compute_fence_val);
                            crate::residency::execute_command_lists(&self.queue, &lists[pre_end..]);
                        }
                        self.queue.Signal(&self.fence, *submitted)
                    }
                } else {
                    let wait_c = direct_wait_compute.min(self.compute_sent.load(Ordering::Acquire));
                    if wait_c > 0
                        && let Some(cf) = self.compute_fence.as_ref()
                    {
                        let _ = self.queue.Wait(cf, wait_c);
                    }
                    #[cfg(feature = "diagnostics")]
                    let batch_exec = if wbi_trace_on() && !wbi_sync_list() {
                        wbi::before_submit(&self.device, "submit", this_submission, &list_tags);
                        wbi::note_exec_batch(this_submission, &list_seqs, &list_tags)
                    } else {
                        0
                    };
                    let mut from = 0;
                    for to in cuts.into_iter().chain([lists.len()]) {
                        if from >= to {
                            continue;
                        }
                        #[cfg(feature = "diagnostics")]
                        if wbi_sync_list() {
                            let total = lists.len();
                            for i in from..to {
                                let tag = list_tags.get(i).map_or("?", String::as_str);
                                let lseq = list_seqs.get(i).copied().unwrap_or(0);
                                let ops = list_ops.get(i).and_then(|o| o.as_deref());
                                wbi::before_list(&self.device, "submit", i, total, tag, &list_tags);
                                let exec_seq = wbi::note_exec(this_submission, lseq, tag.to_owned());
                                crate::residency::execute_command_lists(&self.queue, &lists[i..i + 1]);
                                wbi::after_list(
                                    &self.device,
                                    &self.queue,
                                    exec_seq,
                                    "submit",
                                    i,
                                    total,
                                    tag,
                                    &list_tags,
                                    ops,
                                );
                            }
                        } else {
                            crate::residency::execute_command_lists(&self.queue, &lists[from..to]);
                        }
                        #[cfg(not(feature = "diagnostics"))]
                        crate::residency::execute_command_lists(&self.queue, &lists[from..to]);
                        from = to;
                    }
                    #[cfg(feature = "diagnostics")]
                    if wbi_trace_on() && !wbi_sync_list() {
                        wbi::after_submit(
                            &self.device,
                            &self.queue,
                            batch_exec,
                            "submit",
                            this_submission,
                            &list_tags,
                            &list_seqs,
                            &list_ops,
                        );
                    }
                    self.queue.Signal(&self.fence, *submitted)
                }
            };
            #[cfg(feature = "diagnostics")]
            wbi::probe_detail(&self.device, "submit_after_signal", || format!("S{this_submission}"));
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp, false);
            if let Some(e) = compute_failed {
                cm_direct.abandon_after_exec();
                if let Some(cm_c) = cm_compute {
                    cm_c.abandon_after_exec();
                }
                fail(format_args!("async compute submission could not be followed by a signal ({e})"));
            }
            if let Err(e) = signalled {
                cm_direct.abandon_after_exec();
                if let Some(cm_c) = cm_compute {
                    cm_c.abandon_after_exec();
                }
                fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
            }
            note_sent_fence(*submitted);
            self.card_sent();
            cm_direct.commit(*submitted);
            for &id in &hudless_ids {
                crate::streamline::hudless_set_submit_fence(id, *submitted);
            }
            if let Some(cm_c) = cm_compute {
                cm_c.commit(compute_fence_val);
            }
            next("submit: noting what is in the air");
            split.part(5);
            let back = crate::picked::with(declared, &picked.written);
            let mut back_copy_ranges = Vec::new();
            let mut texture_back_ranges = Vec::new();
            let mut writes = Vec::new();
            for list in runs {
                let def = list.deferred();
                for &(_, at, [row, rows, pitch]) in &def.backs {
                    let end = at.saturating_add(rows.saturating_sub(1).saturating_mul(pitch).saturating_add(row));
                    if at < end {
                        back_copy_ranges.push((at, end));
                    }
                }
                texture_back_ranges.extend(def.texture_backs.iter().map(crate::texback::Back::range));
                writes.extend(def.writes.iter().cloned());
            }
            let cpu_us = (prepared - started).saturating_sub(settled).as_micros() as u64;
            SUBMISSION_US[0].fetch_add(cpu_us, Ordering::Relaxed);
            HUD_CPU_SUBMIT_US.fetch_add(cpu_us, Ordering::Relaxed);
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let sent = Sent {
                number: this_submission,
                compute_fence: compute_fence_val,
                card,
                back,
                own,
                cross: cross_work,
                mid_cross: mid_cross_works,
                preludes: prelude_work,
                noncarded_reads,
                back_copy_ranges,
                texture_back_ranges,
                writes,
                handoff: None,
            };
            batch.give_back();
            working(was_working);
            return Some((submitted, sent));
        }
        // Synchronous (`!late`) async-compute submission path.
        if is_compute_sub
            && let (Some(cq), Some(cf), Some(d2c_fence)) = (
                self.compute_queue.as_ref(),
                self.compute_fence.as_ref(),
                self.d2c_fence.as_ref(),
            )
        {
            *submitted += 1;
            if let Some(prel) = compute_bridge_prelude.take() {
                DIRECT_BRIDGE_RETIRE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((*submitted, prel));
            }
            let pre_end = check_cut.unwrap_or(lists.len()).min(lists.len());
            let mut cm_direct = crate::cardmeter::prepare_submit(crate::cardmeter::QueueKind::Direct, &lists);
            if let Some(sm) = card.as_mut().and_then(|c| c.sync_meter.take()) {
                cm_direct.extend(sm);
            }
            let cm_compute = if !compute_lists.is_empty() {
                Some(crate::cardmeter::prepare_submit(
                    crate::cardmeter::QueueKind::Compute,
                    &compute_lists,
                ))
            } else {
                None
            };
            let mut compute_failed: Option<windows::core::Error> = None;
            // SAFETY: closed lists; fences and event are serialized under `submitted`.
            let direct_signalled = unsafe {
                if pre_end > 0 {
                    crate::residency::execute_command_lists(&self.queue, &lists[..pre_end]);
                }
                let d2c = self.d2c_val.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = self.queue.Signal(d2c_fence, d2c);
                let _ = cq.Wait(d2c_fence, d2c);
                if !compute_lists.is_empty() {
                    crate::residency::execute_command_lists(cq, &compute_lists);
                }
                // Check Compute `Signal` immediately before advancing `compute_sent`
                // or waiting on an unsignalled fence (`P1-01a`).
                if let Err(e) = cq.Signal(cf, compute_fence_val) {
                    compute_failed = Some(e);
                    Ok(())
                } else {
                    self.compute_sent.fetch_max(compute_fence_val, Ordering::Release);
                    if pre_end < lists.len() {
                        let _ = self.queue.Wait(cf, compute_fence_val);
                        crate::residency::execute_command_lists(&self.queue, &lists[pre_end..]);
                    }
                    let direct_sig = self.queue.Signal(&self.fence, *submitted);
                    if direct_sig.is_ok() {
                        wait_host_fence(cf, compute_fence_val, self.event, "sync_compute");
                        wait_host_fence(&self.fence, *submitted, self.event, "sync_compute_direct");
                    }
                    direct_sig
                }
            };
            if let Some(e) = compute_failed {
                cm_direct.abandon_after_exec();
                if let Some(cm_c) = cm_compute {
                    cm_c.abandon_after_exec();
                }
                fail(format_args!("async compute submission could not be followed by a signal ({e})"));
            }
            if let Err(e) = direct_signalled {
                cm_direct.abandon_after_exec();
                if let Some(cm_c) = cm_compute {
                    cm_c.abandon_after_exec();
                }
                fail(format_args!("sync compute direct submission could not be followed by a signal ({e})"));
            }
            self.card_sent();
            cm_direct.commit(*submitted);
            for &id in &hudless_ids {
                crate::streamline::hudless_set_submit_fence(id, *submitted);
            }
            if let Some(cm_c) = cm_compute {
                cm_c.commit(compute_fence_val);
            }
            if let Some(card) = card {
                self.card_done(card);
            }
            if let Some(work) = cross_work {
                cross::give_back(work);
            }
            for work in mid_cross_works {
                cross::give_back(work);
            }
            batch.give_back();
            working(was_working);
            submitting(0, 0);
            return None;
        }
        if direct_wait_compute > 0
            && let Some(cf) = self.compute_fence.as_ref()
        {
            // SAFETY: GPU-side queue wait before synchronous direct execution.
            let _ = unsafe { self.queue.Wait(cf, direct_wait_compute) };
        }
        // Diagnostics: each list on its own, timed (`VICTORY_GPU_TIMING`).
        // Include any prefixed deferred `card_sync` / `cross_copy` lists
        // (`0..firsts[0]`) in the first execution group so they execute and
        // receive cardmeter fence binding strictly with what actually runs (`P1-02`).
        #[cfg(feature = "diagnostics")]
        let groups: Vec<&[Option<ID3D12CommandList>]> = if self::timing() && !firsts.is_empty() {
            firsts
                .iter()
                .enumerate()
                .zip(firsts.iter().skip(1).chain([&lists.len()]))
                .map(|((idx, &a), &b)| {
                    let start = if idx == 0 { 0 } else { a };
                    &lists[start..b]
                })
                .collect()
        } else {
            vec![&lists[..]]
        };
        #[cfg(not(feature = "diagnostics"))]
        let groups = [&lists[..]];
        submitting(2, runs.len());
        #[cfg(feature = "diagnostics")]
        let mut group_base = 0usize;
        let mut all_groups_signaled = true;
        let mut last_sync_fence: Option<u64> = None;
        for (i, group) in groups.iter().enumerate() {
            *submitted += 1;
            let mut cm_direct = crate::cardmeter::prepare_submit(crate::cardmeter::QueueKind::Direct, group);
            if i == 0
                && let Some(sm) = card.as_mut().and_then(|c| c.sync_meter.take())
            {
                cm_direct.extend(sm);
            }
            let started = std::time::Instant::now();
            // SAFETY: closed lists; the fence and event are ours.
            unsafe {
                #[cfg(feature = "diagnostics")]
                if wbi_sync_list() {
                    let total = lists.len();
                    for j in 0..group.len() {
                        let gi = group_base + j;
                        let tag = list_tags.get(gi).map_or("?", String::as_str);
                        let lseq = list_seqs.get(gi).copied().unwrap_or(0);
                        let ops = list_ops.get(gi).and_then(|o| o.as_deref());
                        wbi::before_list(&self.device, "sync_submit", gi, total, tag, &list_tags);
                        let exec_seq = wbi::note_exec(this_submission, lseq, tag.to_owned());
                        crate::residency::execute_command_lists(&self.queue, &group[j..j + 1]);
                        wbi::after_list(
                            &self.device,
                            &self.queue,
                            exec_seq,
                            "sync_submit",
                            gi,
                            total,
                            tag,
                            &list_tags,
                            ops,
                        );
                    }
                } else {
                    let slice_end = (group_base + group.len()).min(list_tags.len());
                    let slice_start = group_base.min(slice_end);
                    let batch_exec = if wbi_trace_on() {
                        wbi::before_submit(&self.device, "sync_submit", this_submission, &list_tags[slice_start..slice_end]);
                        wbi::note_exec_batch(
                            this_submission,
                            &list_seqs[slice_start..slice_end],
                            &list_tags[slice_start..slice_end],
                        )
                    } else {
                        0
                    };
                    crate::residency::execute_command_lists(&self.queue, group);
                    if wbi_trace_on() {
                        wbi::after_submit(
                            &self.device,
                            &self.queue,
                            batch_exec,
                            "sync_submit",
                            this_submission,
                            &list_tags[slice_start..slice_end],
                            &list_seqs[slice_start..slice_end],
                            &list_ops[slice_start..slice_end],
                        );
                    }
                }
                #[cfg(not(feature = "diagnostics"))]
                crate::residency::execute_command_lists(&self.queue, group);
                #[cfg(feature = "diagnostics")]
                {
                    group_base += group.len();
                }
                self.card_sent();
                let signaled = self.queue.Signal(&self.fence, *submitted);
                if signaled.is_ok() {
                    cm_direct.commit(*submitted);
                    if all_groups_signaled {
                        last_sync_fence = Some(*submitted);
                    }
                } else {
                    cm_direct.abandon_after_exec();
                    all_groups_signaled = false;
                    last_sync_fence = None;
                }
                #[cfg(feature = "diagnostics")]
                crate::timeline::sent(sending, *submitted, stamp, false);
                match signaled {
                    Ok(()) => {
                        working(false);
                        #[cfg(feature = "diagnostics")]
                        let _card = crate::timeline::card_wait(Some(*submitted));
                        let waited =
                            wait_fence_checked(Some(&self.device), &self.fence, *submitted, self.event, "host_execute_sync");
                        stood(started);
                        working(true);
                        if let Err(err) = waited {
                            tracing::warn!(?err, target = *submitted, "host submission wait failed");
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "host submission not signalled"),
                }
            }
            // With timing on each group is one of `runs` (and the compare
            // of copies in the card's memory, with the last): every
            // command's time on the card goes to the sums by pipeline.
            #[cfg(feature = "diagnostics")]
            if self::timing() {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                for (ms, op) in runs[i].slowest(frequency, usize::MAX) {
                    crate::copystat::command_took(&op, ms);
                }
            }
            // A submission of one list was never named here (`groups.len()
            // > 1` was the test): the two 50 ms lists of the gameplay
            // frame, each a submission of its own, printed nothing.
            #[cfg(feature = "diagnostics")]
            if self::timing() && started.elapsed() > std::time::Duration::from_millis(50) {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                let commands = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner()).len();
                tracing::warn!(ms = started.elapsed().as_millis(), commands, "slow host list");
                for (ms, op) in runs[i].slowest(frequency, 6) {
                    tracing::warn!("slow list command, {ms:.1} ms: {op}");
                }
            }
            let _ = (i, started);
        }
        if let Some(fence) = last_sync_fence {
            for &id in &hudless_ids {
                crate::streamline::hudless_set_submit_fence(id, fence);
            }
        }
        let _ = &firsts;
        FINISHED.store(this_submission, Ordering::Release);
        bury(this_submission);
        let gpu = prepared.elapsed();
        let cpu_us = (prepared - started).as_micros() as u64;
        SUBMISSION_US[0].fetch_add(cpu_us, Ordering::Relaxed);
        HUD_CPU_SUBMIT_US.fetch_add(cpu_us, Ordering::Relaxed);
        SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::card_waited(gpu.as_micros() as u64, || {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            let text = format!("{} lists, pipelines {pipelines:?}", runs.len());
            text.chars().take(1200).collect()
        });
        // The host resets a device whose submission runs for about 2 s.
        if gpu > std::time::Duration::from_millis(250) {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            tracing::warn!(ms = gpu.as_millis(), lists = runs.len(), ?pipelines, "slow host submission");
        }
        // SAFETY: a plain query.
        if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
            #[cfg(feature = "diagnostics")]
            wbi::log_failed_runs(runs);
            fail(format_args!(
                "host GPU device removed after a submission of {} lists{}{}",
                runs.len(),
                self.removal_data(runs),
                last_notes(runs)
            ));
        }
        submitting(3, runs.len());
        next("submit: copying back");
        // What shaders wrote goes back before the bottom-of-pipe writes,
        // which tell the title the GPU is done; each range once per
        // submission, however many dispatches declared it (the world's
        // passes declare the same big ranges dozens of times).
        let copying = std::time::Instant::now();
        // For copies in the card's memory the compare has run there: the
        // pieces that differ are fetched and merged.
        if let Some(card) = &card {
            self.card_back(card, &mut submitted, &mut std::collections::HashSet::new());
        }
        let back = crate::picked::with(declared, &picked.written);
        hand_back(&back);
        if let Some(card) = card {
            self.card_done(card);
        }
        #[cfg(feature = "diagnostics")]
        if !back.is_empty() {
            crate::copystat::add(crate::copystat::C::BackSubmissions, 1);
        }
        // Nothing of this submission goes back to the title: no range of
        // shader writes, no value written when it is done. The wait for
        // such a one is only for order and for what the card still holds.
        #[cfg(feature = "diagnostics")]
        if back.is_empty() && runs.iter().all(|l| l.deferred().writes.is_empty()) {
            use crate::copystat::{C, add};
            add(C::NothingBack, 1);
            add(C::NothingBackUs, gpu.as_micros() as u64);
        }
        let back_us = copying.elapsed().as_micros() as u64;
        COPY_BACK[0].fetch_add(back_us, Ordering::Relaxed);
        HUD_XFER_BACK_US.fetch_add(back_us, Ordering::Relaxed);
        for list in runs {
            // Read backs first: a value written at the bottom of the pipe
            // may be what tells the title that they are there.
            read_backs(list);
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        self.log_messages();
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock);
        // With the relay: nothing is in the air now, so no fetch still to
        // be merged is older than the sends to card copies so far, and
        // their notes can go.
        if relay() {
            crate::shadow::relay_fetched(*QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        }
        if let Some(work) = cross_work {
            cross::give_back(work);
        }
        for work in mid_cross_works {
            cross::give_back(work);
        }
        batch.give_back();
        working(was_working);
        None
    }

    /// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
    /// it lies in (by the names we give them) or the title memory copy just
    /// below it; for each list that did not finish, the command it stopped
    /// at and what the draws and dispatches in flight there run (or, in
    /// lists that never started, the pipelines they bind).
    fn removal_data(&self, runs: &[&HostList]) -> String {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return String::new();
        };
        let mut text = String::new();
        let mut fault_va = None;
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            match dred.GetPageFaultAllocationOutput1() {
                Ok(fault) if fault.PageFaultVA != 0 => {
                    let va = fault.PageFaultVA;
                    fault_va = Some(va);
                    text.push_str(&format!("; page fault at {va:#x}"));
                    for (what, head) in [
                        ("inside", fault.pHeadExistingAllocationNode),
                        ("inside freed", fault.pHeadRecentFreedAllocationNode),
                    ] {
                        let mut names = Vec::new();
                        let mut node = head;
                        while let Some(n) = node.as_ref()
                            && names.len() < 8
                        {
                            let name = if n.ObjectNameW.is_null() {
                                "unnamed".to_owned()
                            } else {
                                n.ObjectNameW.to_string().unwrap_or_default()
                            };
                            names.push(format!("{name} (type {})", n.AllocationType.0));
                            node = n.pNext;
                        }
                        if !names.is_empty() {
                            text.push_str(&format!("; {what} {names:?}"));
                        }
                    }
                    text.push_str(&crate::shadow::near(va));
                    text.push_str(&crate::descriptor::host::near_heaps(va));
                    #[cfg(feature = "diagnostics")]
                    text.push_str(&crate::book::at_loss(va));
                }
                Ok(_) => {
                    text.push_str("; page fault VA=0");
                }
                Err(e) => {
                    text.push_str(&format!("; no page fault ({e})"));
                }
            }
            // The plain output: the extended one (with marker texts) came
            // back without stopped lists on this host.
            if dred_faults() {
                return text;
            }
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("; no breadcrumbs ({e})"));
                    return text;
                }
            };
            // Every list's progress (done/count), in the runtime's order.
            let mut progress = Vec::new();
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                let ours = p.pCommandList.as_ref().map(|l| l.as_raw());
                let index = runs.iter().position(|r| Some(r.list.as_raw()) == ours);
                let named = if !p.pCommandListDebugNameW.is_null() {
                    p.pCommandListDebugNameW.to_string().unwrap_or_default()
                } else if !p.pCommandListDebugNameA.is_null() {
                    std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast())
                        .to_string_lossy()
                        .into_owned()
                } else {
                    String::new()
                };
                if named.is_empty() {
                    progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
                } else {
                    progress.push(format!("{done}/{} {index:?} \"{named}\"", p.BreadcrumbCount));
                }
                node = p.pNext;
            }
            text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
            let mut plain = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = plain.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                    let history =
                        std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                    text.push_str(&format!(
                        "; a list stopped at command {done} of {} (op {})",
                        p.BreadcrumbCount, history[done as usize].0
                    ));
                    let list = p.pCommandList.as_ref().map(|l| l.as_raw());
                    let run = runs.iter().find(|r| Some(r.list.as_raw()) == list);
                    let named = [
                        (!p.pCommandListDebugNameW.is_null()).then(|| p.pCommandListDebugNameW.to_string().unwrap_or_default()),
                        (!p.pCommandListDebugNameA.is_null()).then(|| {
                            std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast()).to_string_lossy().into_owned()
                        }),
                    ]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or_default();
                    text.push_str(&format!(" of \"{named}\""));
                    // Not one of the caller's: by the name.
                    #[cfg(feature = "diagnostics")]
                    let by_name = list_number(&named).and_then(|n| {
                        let all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                        all.get(&n).map(|(notes, pipelines, _)| (notes.upgrade(), pipelines.upgrade()))
                    });
                    #[cfg(feature = "diagnostics")]
                    let indirects = run.map(|r| r.indirects.clone()).or_else(|| {
                        let n = list_number(&named)?;
                        LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&n)?.2.upgrade()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    #[allow(clippy::type_complexity)]
                    let by_name: Option<(Option<()>, Option<std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>>)> = None;
                    #[cfg(feature = "diagnostics")]
                    let noted = run.map(|r| r.notes.clone()).or_else(|| by_name.as_ref().and_then(|b| b.0.clone()));
                    let bound = run.map(|r| r.pipelines.clone()).or_else(|| by_name.as_ref().and_then(|b| b.1.clone()));
                    // The k-th marker command is the k-th note.
                    #[cfg(feature = "diagnostics")]
                    let markers: Vec<(u32, String)> = noted.map_or_else(Vec::new, |notes| {
                        let notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                        history
                            .iter()
                            .enumerate()
                            .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                            .zip(notes.iter())
                            .map(|((at, _), (note, range))| {
                                let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                                (at as u32, format!("{note}{}", place.unwrap_or_default()))
                            })
                            .collect()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    let markers: Vec<(u32, String)> = Vec::new();
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = fault_va;
                    if done > 0 {
                        text.push_str(&in_flight(history, &markers, done as usize));
                    }
                    #[cfg(feature = "diagnostics")]
                    if let Some(indirects) = indirects {
                        text.push_str(&indirects_around(history, done as usize, &indirects));
                    }
                    // (Without markers a list that stopped midway says what
                    // it may have been at only by what it binds.)
                    if (done == 0 || markers.is_empty())
                        && let Some(bound) = bound
                    {
                        let pipelines = bound.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&format!(", its pipelines {pipelines:?}"));
                    }
                }
                plain = p.pNext;
            }
        }
        text
    }

    /// Ticks a second of the queue's timestamps; 0 if it has none
    /// (`crate::cardmeter`).
    pub(crate) fn timestamp_frequency(&self) -> u64 {
        // SAFETY: a plain query.
        unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(0)
    }

    /// Ticks a second of the host `COMPUTE` queue's timestamps; 0 if unavailable
    /// (`crate::cardmeter`).
    pub(crate) fn compute_timestamp_frequency(&self) -> u64 {
        let Some(cq) = self.compute_queue.as_ref() else {
            return 0;
        };
        // SAFETY: a plain query.
        unsafe { cq.GetTimestampFrequency() }.unwrap_or(0)
    }

    /// Last completed value of the host `DIRECT` submission fence (`u64::MAX` on device removed).
    pub(crate) fn direct_fence_completed(&self) -> u64 {
        // SAFETY: plain fence query on our live direct fence.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Last completed value of the host `COMPUTE` fence (`0` if unavailable; `u64::MAX` on device removed).
    pub(crate) fn compute_fence_completed(&self) -> u64 {
        let Some(cf) = self.compute_fence.as_ref() else {
            return 0;
        };
        // SAFETY: plain fence query on our live compute fence.
        unsafe { cf.GetCompletedValue() }
    }

    /// Reads `(gpu_ticks, qpc_ticks)` via `GetClockCalibration` on the host
    /// `DIRECT` (`compute == false`) or `COMPUTE` (`compute == true`) queue.
    pub(crate) fn clock_calibration(&self, compute: bool) -> Option<(u64, u64)> {
        let queue = if compute {
            self.compute_queue.as_ref()?
        } else {
            &self.queue
        };
        let (mut gpu, mut pc) = (0u64, 0u64);
        // SAFETY: plain clock calibration query on our live queue.
        unsafe { queue.GetClockCalibration(&mut gpu, &mut pc).ok()? };
        Some((gpu, pc))
    }

    /// Moves the debug layer's messages into our log; returns the first
    /// error among them.
    pub(crate) fn log_messages(&self) -> Option<String> {
        let Some(queue) = &self.messages else {
            return None;
        };
        fn message_signature(text: &str) -> u64 {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let bytes = text.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'0'
                    && i + 2 < bytes.len()
                    && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
                    && bytes[i + 2].is_ascii_hexdigit()
                {
                    b"0x".hash(&mut h);
                    i += 2;
                    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                } else {
                    bytes[i].hash(&mut h);
                    i += 1;
                }
            }
            h.finish()
        }
        static SEEN: OnceLock<Mutex<std::collections::HashMap<(i32, i32, u64), u64>>> = OnceLock::new();
        let is_power_of_ten = |mut n: u64| -> bool {
            if n < 10 {
                return false;
            }
            while n.is_multiple_of(10) {
                n /= 10;
            }
            n == 1
        };
        let mut first_error = None;
        let mut buffer: Vec<u64> = Vec::new();
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let words = size.div_ceil(8);
                if buffer.len() < words {
                    buffer.resize(words, 0);
                }
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    if m.Severity.0 > D3D12_MESSAGE_SEVERITY_WARNING.0 {
                        continue;
                    }
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    let sig = message_signature(text);
                    let count = {
                        let seen = SEEN.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
                        let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
                        let entry = guard.entry((m.ID.0, m.Severity.0, sig)).or_insert(0);
                        *entry += 1;
                        *entry
                    };
                    let need_error =
                        m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none();
                    let should_log = count <= 16 || is_power_of_ten(count);
                    if !need_error && !should_log {
                        continue;
                    }
                    if should_log {
                        tracing::warn!(id = m.ID.0, severity = m.Severity.0, count, "D3D12: {text}");
                    }
                    if need_error {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// A host render target view of `resource`, valid until it is recorded.
    pub(crate) fn rtv(
        &self,
        resource: Option<&ID3D12Resource>,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        if let (Some(r), Some(d)) = (resource, desc) {
            // SAFETY: a live resource.
            let own = unsafe { r.GetDesc() }.Format.0 as u32;
            crate::resource::note_cast("render target", own, d.Format.0 as u32);
        }
        // SAFETY: a slot of our heap and a live resource, or none with a
        // description (a typed null view).
        unsafe {
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.rtv_start + (slot * self.rtv_size) as usize,
            };
            self.device
                .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }

    /// A host depth view of `resource`, valid until it is recorded.
    pub(crate) fn dsv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        // SAFETY: a slot of our heap and a live resource.
        unsafe {
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.dsv_start + (slot * self.dsv_size) as usize,
            };
            self.device
                .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }

    /// 1-descriptor shader-visible CBV/SRV/UAV fallback heap for directly-indexed root signatures.
    pub(crate) fn fallback_view_heap(&self) -> Option<&ID3D12DescriptorHeap> {
        self.fallback_view
            .get_or_init(|| {
                // SAFETY: plain 1-descriptor shader-visible heap + null SRV initialization.
                unsafe {
                    let heap: ID3D12DescriptorHeap = self
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            NumDescriptors: 1,
                            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                            NodeMask: 0,
                        })
                        .ok()?;
                    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV::default(),
                        },
                    };
                    self.device.CreateShaderResourceView(
                        None,
                        Some(&desc),
                        heap.GetCPUDescriptorHandleForHeapStart(),
                    );
                    Some(heap)
                }
            })
            .as_ref()
    }

    /// 1-descriptor shader-visible Sampler fallback heap for directly-indexed root signatures.
    pub(crate) fn fallback_sampler_heap(&self) -> Option<&ID3D12DescriptorHeap> {
        self.fallback_sampler
            .get_or_init(|| {
                // SAFETY: plain 1-descriptor shader-visible sampler heap initialization.
                unsafe {
                    let heap: ID3D12DescriptorHeap = self
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                            NumDescriptors: 1,
                            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                            NodeMask: 0,
                        })
                        .ok()?;
                    let desc = D3D12_SAMPLER_DESC {
                        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    };
                    self.device
                        .CreateSampler(&desc, heap.GetCPUDescriptorHandleForHeapStart());
                    Some(heap)
                }
            })
            .as_ref()
    }
}

pub(crate) mod list_ops;
use list_ops::{PreludePlan, RELAY_PROF, SUBMIT_PROF};

/// The numbers of [`HostList::epoch`].
fn next_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A table by a copy's address.
pub(crate) type ByCopy<T> = std::collections::HashMap<usize, T, std::hash::BuildHasherDefault<AddressHash>>;

/// A hash for addresses of ours: the bits that tell them apart, spread. The
/// tables it serves are asked 40,000 times a frame, and hold no one's keys
/// but our own.
#[derive(Default)]
pub(crate) struct AddressHash(u64);

impl std::hash::Hasher for AddressHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_usize(usize::from(b));
        }
    }
    fn write_usize(&mut self, n: usize) {
        let h = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 32);
    }
    fn write_u64(&mut self, n: u64) {
        self.write_usize(n as usize);
    }
    fn write_u32(&mut self, n: u32) {
        self.write_usize(n as usize);
    }
}

/// Since the last frame-rate line, of the flushes among the steps with more
/// than a few refreshes ([`flush_sift`]): nanoseconds sifting out those
/// known to copy nothing, asking the write watch ahead, and the threads'
/// copies; and the ranges asked ahead.
static AMONG: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, nanoseconds of the submitting thread's
/// preparing: the write-watch asking for a submission; the title's bytes put
/// in under flights' writes; the lists' steps, the refreshes among them; the
/// snapshots; what goes to copies in the card's memory; the lists sent; and
/// of the steps: the refreshes, and the copies and fills (those with the
/// refreshes a copy of title memory flushes). Of the asking, which ranges it
/// is of. Of the refreshes, those before ranges are given to shaders, one
/// copy at a time: nanoseconds, and how many. Ahead of all that: the wait for
/// the submission lock, the steps done on the card planned ([`card_steps`]),
/// the flights waited for, the heaps' records and what is swept; and, at the
/// end, the wait for the heaps' records. In every build: some forty clock
/// reads a submission, for the frame line's split of the submitting thread
/// ([`submit_split_line`]).
static SPLIT: [std::sync::atomic::AtomicU64; 16] = [const { std::sync::atomic::AtomicU64::new(0) }; 16];

/// [`SPLIT`]'s parts of a published submission done by the thread that sends
/// it ([`Host::send_published`]), apart from the submitting thread's: what
/// goes up to copies in the card's memory recorded (4), the wait for the
/// heaps' records with the slots after it (15), the lists sent (5).
static SEND_SPLIT: [std::sync::atomic::AtomicU64; 16] = [const { std::sync::atomic::AtomicU64::new(0) }; 16];

/// Since the last frame-rate line: flushes of refreshes, their refreshes,
/// those known to copy nothing, and those done on several threads.
static FLUSHES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, of the refreshes in front of submissions
/// ([`refresh_front`]): nanoseconds sifting out those known to copy nothing
/// (with few, or [`front_sift`]), asking the write watch ahead, and the
/// threads' copies; and the ranges asked ahead.
static FRONT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
/// Extra `VICTORY_PROF_REFRESH=1` breakdown of `FRONT wide` and `stale_of_with`:
/// 0: sort/partition ns, 1: tex sum ns, 2: large sum ns, 3: small sum ns,
/// 4: sum of max-single-item ns per flush (tail straggler lower bound),
/// 5: max-single-item was tex ns, 6: max-single-item was large ns,
/// 7: `stale_of_with` span count, 8: `stale_of_with` calls.
/// Fine-grained breakdown of `SPLIT[1]` (`putting the title's bytes under
/// flights' writes`) when `VICTORY_PROF_REFRESH=1`:
/// `[0]` `ahead_snapshot_into`, `[1]` `stale_under_flights_with`,
/// `[2]` `settle_stale`, `[3]` `noncarded` scan+classify,
/// `[4]` `noncarded` `dirty_free_runs`, `[5]` `noncarded` stage+copy+commit,
/// `[6]` `noncarded` fallback fence wait, `[7]` `dirty_jobs` count,
/// `[8]` `noncarded` uploaded bytes.
pub(super) static SPLIT1_PROF: [std::sync::atomic::AtomicU64; 9] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Slowest single `large` span seen in `refresh_front` during the last second
/// when `VICTORY_PROF_REFRESH=1`: `[ns, len_bytes, flags]` (bit0=asked_ahead, bit1=carded).
static FRONT_LARGE_MAX: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
static FRONT_DETAIL: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Since the last frame-rate line, nanoseconds of the submitting thread
/// around its submissions ([`Host::send_late`]): after one is sent, its
/// flight noted in the line, what settled meanwhile and the landed lists
/// reset and given back.
static AFTER_SEND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a submission sent ahead begins the round of the heaps' records
/// (`crate::descriptor::begin_sync_heaps`) as soon as it holds the
/// submission lock, before the steps done on the card are planned and
/// flights are looked at (`VICTORY_HEAP_SYNC_FIRST=1`; off by default: after
/// them, as before).
///
/// The submitting thread waited for those rounds at the end of its
/// preparing, 2.7-5.8 ms a frame in the release run 233354 ("ms waited for"
/// on the heaps' records line, 5% of its samples in profile-y-prof60), while
/// the planning ahead of the round's start took 2-4 ms a frame. What
/// changes: the round reads the heaps' pages earlier, by that planning's
/// time. A record the title writes for this submission after submitting it
/// (which the console's card could miss as well) is left to the next round;
/// a submission that waited for flights to land begins another round after
/// the wait, as the round began there saw what they landed.
fn heap_sync_first() -> bool {
    crate::prod_default!("VICTORY_HEAP_SYNC_FIRST")
}

/// Since the last frame line, with [`heap_sync_first`]: submissions whose
/// round of the heaps' records was begun first, and those that began
/// another after a wait for flights.
static HEAP_SYNC_FIRST: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame line, with `VICTORY_ASK_FIRST` (`crate::watch::first`):
/// submissions whose asking was begun beside their first steps; those that
/// made it again after flights were waited for or settled; and those that
/// asked for more where it was made before.
static ASKED_FIRST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
/// `VICTORY_PROF_REFRESH=1` breakdown of `SPLIT[0]` tail: `[0]` = `first.wait()` ns, `[1]` = `ask_more` ns.
static ASK_WAIT_PROF: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];
/// `VICTORY_PROF_REFRESH=1` breakdown of `Job::go` overhead outside `SPLIT`:
/// `[0]` = `take_coming` total, `[1]` = `cut_for+intra`, `[2]` = `publish_tail`,
/// `[3]` = `Job::Present`, `[4]` = `Job::Signal`, `[5]` = `coming.wait()`, `[6]` = `coming_merge`.
pub(crate) static JOB_GAP_PROF: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];

pub(crate) fn submission_timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SUBMISSION_TIMING").is_some_and(|v| v == "1"))
}

/// Wall times in microseconds for the existing submission phases. Keep
/// only phases of at least 1 ms and report submissions of at least 10 ms.
struct SubmissionTiming {
    start: Instant,
    phase_start: Instant,
    phase: &'static str,
    lists: usize,
    parts: usize,
    phases: Vec<(&'static str, u64)>,
}

impl SubmissionTiming {
    fn new(start: Instant, lists: usize, parts: usize) -> Self {
        Self { start, phase_start: start, phase: "submit: the submission lock", lists, parts, phases: Vec::new() }
    }

    fn next(&mut self, phase: &'static str) {
        let now = Instant::now();
        let us = now.duration_since(self.phase_start).as_micros() as u64;
        if us >= 1_000 {
            self.phases.push((self.phase, us));
        }
        self.phase = phase;
        self.phase_start = now;
    }
}

impl Drop for SubmissionTiming {
    fn drop(&mut self) {
        let total_us = self.start.elapsed().as_micros() as u64;
        if total_us >= 10_000 {
            self.next("");
            tracing::info!(lists = self.lists, parts = self.parts, total_us, phases_us = ?self.phases, "slow host submission");
        }
    }
}

/// Counts into [`SPLIT`], or [`SEND_SPLIT`].
struct Split(std::cell::Cell<std::time::Instant>, &'static [std::sync::atomic::AtomicU64; 16]);

impl Split {
    fn begin() -> Split {
        Split(std::cell::Cell::new(std::time::Instant::now()), &SPLIT)
    }

    /// On the thread that sends published submissions.
    fn begin_sending() -> Split {
        Split(std::cell::Cell::new(std::time::Instant::now()), &SEND_SPLIT)
    }

    /// Nanoseconds since the last part.
    fn so_far(&self) -> u64 {
        self.0.get().elapsed().as_nanos() as u64
    }

    /// What came since the last part was part `i`.
    fn part(&self, i: usize) {
        let now = std::time::Instant::now();
        let ns = (now - self.0.replace(now)).as_nanos() as u64;
        self.1[i].fetch_add(ns, Ordering::Relaxed);
        if i == 1 || i == 4 {
            HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
        }
    }
}

/// The split of the submitting thread's work, per frame, for the frame-rate
/// line, in every build: what its submissions spent where (the parts add up
/// to the first number; refreshes and copies are inside the lists' steps),
/// and its time after each sending.
fn submit_split_line(frames: f64) -> (f64, f64, f64) {
    let ms: [f64; 16] = std::array::from_fn(|i| SPLIT[i].swap(0, Ordering::Relaxed) as f64 / 1e6 / frames);
    let f: [f64; 4] = std::array::from_fn(|i| FLUSHES[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let after = AFTER_SEND.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
    let all: f64 = [0, 1, 2, 3, 4, 5, 11, 12, 13, 14, 15].iter().map(|&i| ms[i]).sum();
    if all + after <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    tracing::info!(
        "preparing per frame, the submitting thread: {all:.1} ms in its submissions: {:.1} asking the write watch ({:.1} of them \
         finding what to ask), {:.1} putting the title's bytes under flights' writes, {:.1} in the lists' steps (refreshes {:.1} \
         in {:.0} flushes of {:.0}, {:.0} of them known to copy nothing, {:.0} on several threads, {:.1} one at a time in {:.0} \
         before shader writes; copies and fills {:.1}, the refreshes before copies among them), {:.1} snapshots, {:.1} for copies \
         in the card's memory, {:.1} sending the lists; ahead of these {:.1} waiting for the \
         submission lock, {:.1} planning steps done on the card, {:.1} waiting for flights, {:.1} the heaps' records and what is \
         swept; at the end {:.1} waiting for the heaps' records; after the sending {after:.1} (the flight noted, landed lists \
         reset and given back)",
        ms[0],
        ms[8],
        ms[1],
        ms[2],
        ms[6],
        f[0],
        f[1],
        f[2],
        f[3],
        ms[9],
        ms[10] * 1e6,
        ms[7],
        ms[3],
        ms[4],
        ms[5],
        ms[11],
        ms[12],
        ms[13],
        ms[14],
        ms[15],
    );
    let [begun, made_again, more] = [0, 1, 2].map(|i| ASKED_FIRST[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if begun > 0.0 {
        tracing::info!(
            "the submissions' asking begun beside their first steps, per frame (VICTORY_ASK_FIRST=1): {begun:.1}, {made_again:.1} \
             made again after flights were waited for, {more:.1} asked for more where it was made before"
        );
    }
    let sent: Vec<f64> = SEND_SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    if sent.iter().any(|&ms| ms > 0.0) {
        tracing::info!(
            "the sending thread's part of the preparing per frame (VICTORY_SUBMIT_SPLIT): {:.1} ms recording what goes up to copies in \
             the card's memory, {:.1} ms until the heaps' records were made (and the slots after them), {:.1} ms putting the lists on \
             the queue",
            sent[4],
            sent[15],
            sent[5],
        );
    }
    let [first, again] = [0, 1].map(|i| HEAP_SYNC_FIRST[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if first + again > 0.0 {
        tracing::info!(
            "the heaps' records begun as a submission took the lock, per frame (VICTORY_HEAP_SYNC_FIRST=1): {first:.1}, and \
             {again:.1} begun again after a wait for flights"
        );
    }
    let (ad, cold_live_blocks) = crate::watch::ask_diag_take();
    if ad[0] > 0 {
        let ask_f = ad[0] as f64 / frames;
        let kok_f = ad[1] as f64 / frames;
        let zero_pct = if ad[1] > 0 { (ad[2] as f64 / ad[1] as f64) * 100.0 } else { 0.0 };
        let walk_mb_per_ask = (ad[3] as f64 * 4096.0) / (1048576.0 * ad[0] as f64);
        let dirty_f = ad[4] as f64 / frames;
        let run_ms_f = (ad[5] as f64 / 1e6) / frames;
        let us_per_call = if ad[1] > 0 { (ad[5] as f64 / 1e3) / ad[1] as f64 } else { 0.0 };
        let cold_live_mb = (cold_live_blocks as f64 * 65536.0) / 1048576.0;
        tracing::info!(
            "ask_diag: ask={ask_f:.1}/f kok={kok_f:.0}/f (zero={zero_pct:.0}%) walk={walk_mb_per_ask:.2}MB/ask dirty={dirty_f:.0}/f run={run_ms_f:.2}ms/f ({us_per_call:.2}us/c) cold_live={cold_live_mb:.1}MB cpu={:#x}",
            ad[6],
        );
    }
    if crate::watch::prof_refresh() {
        let fr: [f64; 4] = std::array::from_fn(|i| FRONT[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let am: [f64; 4] = std::array::from_fn(|i| AMONG[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let rp: [f64; 12] = crate::shadow::ref_prof_take().map(|n| n as f64 / frames);
        let wp: [f64; 14] = crate::watch::wprof_take().map(|n| n as f64 / frames);
        let rl: [f64; 5] = std::array::from_fn(|i| RELAY_PROF[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let sp: [f64; 8] = std::array::from_fn(|i| SUBMIT_PROF[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let aw: [f64; 2] = std::array::from_fn(|i| ASK_WAIT_PROF[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let ap: [f64; 3] = crate::watch::ask_prof_take().map(|n| n as f64 / frames);
        let jg: [f64; 7] = std::array::from_fn(|i| JOB_GAP_PROF[i].swap(0, Ordering::Relaxed) as f64 / frames);
        tracing::info!(
            "refresh_prof/f: FRONT(sift={:.2} ask={:.2} wide={:.2} ms) AMONG(sift={:.2} ask={:.2} wide={:.2} ms) | \
             SHADOW_SUM(calls={:.0} writes={:.2} stale={:.2} [parts={:.2} copymap={:.2} wordruns={:.2} landed={:.2} plain={:.2}] \
             takeMB={:.1} notwatch={:.2}ms/{:.0}/{:.1}MB) | \
             WATCH_SUM(guard={:.0} glock={:.2} prot={:.2} kref={:.0} kok={:.0}/{:.2}ms hold={:.2}ms jrd={:.2} jwr={:.2} uvq={:.2}/{:.0} pcov={:.2} pubk={:.2} phit={:.0}) | \
             RELAY_RB(tex={:.2} buf={:.2} card={:.2} own={:.2} rel={:.2} ms) | \
             SUB_PROF(spans={:.2} xplan={:.2} askw={:.2}(q={:.2}+b={:.2}/n={:.0}) askm={:.2} ctake={:.2} stake={:.2} snap={:.2} placed={:.2} prel={:.2} xprep={:.2} | gap[com={:.2}(w={:.2}+m={:.2}) cut={:.2} pub={:.2} pres={:.2} sig={:.2}] ms)",
            fr[0] / 1e6, fr[1] / 1e6, fr[2] / 1e6,
            am[0] / 1e6, am[1] / 1e6, am[2] / 1e6,
            rp[0], rp[1] / 1e6, rp[2] / 1e6,
            rp[10] / 1e6, rp[6] / 1e6, rp[7] / 1e6, rp[8] / 1e6, rp[9] / 1e6,
            rp[11] / 1048576.0, rp[3] / 1e6, rp[4], rp[5] / 1048576.0,
            wp[0], wp[1] / 1e6, wp[2] / 1e6, wp[3], wp[4], wp[5] / 1e6, wp[6] / 1e6,
            wp[7] / 1e6, wp[8] / 1e6, wp[9] / 1e6, wp[12], wp[10] / 1e6, wp[11] / 1e6, wp[13],
            rl[0] / 1e6, rl[1] / 1e6, rl[2] / 1e6, rl[3] / 1e6, rl[4] / 1e6,
            sp[0] / 1e6, sp[1] / 1e6, aw[0] / 1e6, ap[0] / 1e6, ap[1] / 1e6, ap[2], aw[1] / 1e6, sp[2] / 1e6, sp[3] / 1e6, sp[4] / 1e6, sp[5] / 1e6, sp[6] / 1e6, sp[7] / 1e6,
            jg[0] / 1e6, jg[5] / 1e6, jg[6] / 1e6, jg[1] / 1e6, jg[2] / 1e6, jg[3] / 1e6, jg[4] / 1e6,
        );
        let fd: [f64; 9] = std::array::from_fn(|i| FRONT_DETAIL[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let rx: [f64; 2] = crate::shadow::ref_extra_take().map(|n| n as f64 / frames);
        let up: [f64; 5] = crate::shadow::under_prof_take().map(|n| n as f64 / 1e6 / frames);
        let s1: [f64; 9] = std::array::from_fn(|i| SPLIT1_PROF[i].swap(0, Ordering::Relaxed) as f64 / frames);
        let pc: [f64; 6] = crate::watch::pcov_prof_take().map(|n| n as f64 / frames);
        let afb = crate::inplace::alias_fb_take() as f64 / frames;
        let nc_raw = cross::nc_copy_prof_take();
        let nc: [f64; 4] = [0, 1, 2, 3].map(|i| nc_raw[i] as f64 / frames);
        let nc_wb = nc_raw[4];
        let lmax_ns = FRONT_LARGE_MAX[0].swap(0, Ordering::Relaxed);
        let lmax_len = FRONT_LARGE_MAX[1].swap(0, Ordering::Relaxed);
        let lmax_fl = FRONT_LARGE_MAX[2].swap(0, Ordering::Relaxed);
        let tb = crate::texback::prof_take().map(|n| n as f64 / frames);
        tracing::info!(
            "front_detail/f: sort={:.2} tex_sum={:.2} large_sum={:.2} small_sum={:.2} tail_sum={:.2} (tex={:.2} large={:.2} peak={:.2}ms/{}KB/ww={}/card={}) copylock={:.2} ms | sub_fallback={:.1} under={:.0}/{:.0} [ask={:.2} scan={:.2} mlock={:.2} merge={:.2} fin={:.2}] | s1[snap={:.2} stale={:.2} settle={:.2} nc_scan={:.2} nc_dirty={:.2} nc_copy={:.2} (alloc={:.2} cp={:.2} cmt={:.2} miss={:.1} wb={}) nc_wait={:.2} jobs={:.0} nc_mb={:.1}] | pcov_d(blk={:.0} vp={:.0}/{:.2}ms def={:.0} fail={:.0} hot={:.0} fb={:.0}) | TEXBACK(n={:.1} full={:.1} wb={:.1} cb={:.1} dc={:.1} free={:.1} | p1={:.2} tile={:.2} lock={:.2} wr={:.2} not={:.2} rec={:.2} ms)",
            fd[0] / 1e6, fd[1] / 1e6, fd[2] / 1e6, fd[3] / 1e6,
            fd[4] / 1e6, fd[5] / 1e6, fd[6] / 1e6,
            lmax_ns as f64 / 1e6, lmax_len >> 10, lmax_fl & 1, (lmax_fl >> 1) & 1,
            rx[0] / 1e6, rx[1], fd[7], fd[8],
            up[0], up[1], up[2], up[3], up[4],
            s1[0] / 1e6, s1[1] / 1e6, s1[2] / 1e6, s1[3] / 1e6,
            s1[4] / 1e6, s1[5] / 1e6,
            nc[0] / 1e6, nc[1] / 1e6, nc[2] / 1e6, nc[3], nc_wb,
            s1[6] / 1e6, s1[7], s1[8] / 1048576.0,
            pc[0], pc[1], pc[2] / 1e6, pc[3], pc[4], pc[5], afb,
            tb[6], tb[7], tb[8], tb[9], tb[10], tb[11],
            tb[0] / 1e6, tb[1] / 1e6, tb[2] / 1e6, tb[3] / 1e6, tb[4] / 1e6, tb[5] / 1e6,
        );
    }
    (all + after, ms[6], ms[4])
}

/// More of the preparing, per frame, for the frame-rate line (diagnostics).
#[cfg(feature = "diagnostics")]
fn split_line(frames: f64) {
    let e: Vec<f64> = crate::watch::early_asks().iter().map(|&n| n as f64 / frames).collect();
    let a: Vec<f64> = crate::watch::asks().iter().map(|&n| n as f64 / frames).collect();
    let h: Vec<f64> = crate::draw::HEAP_SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    let s: Vec<f64> = crate::shadow::send_stats().iter().map(|&n| n as f64 / frames).collect();
    if e[0] > 0.0 {
        tracing::info!(
            "asked early by a thread of its own per frame: {:.0} pieces of 2 MiB, {:.1} ms (VICTORY_ASK_EARLY)",
            e[0],
            e[1] / 1e3
        );
    }
    let r: Vec<f64> = FRONT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "refreshes in front of submissions per frame: {:.2} ms sifting, {:.2} asking the write watch ahead over {:.0} ranges, {:.2}          copying on the threads",
        r[0] / 1e6,
        r[1] / 1e6,
        r[3],
        r[2] / 1e6,
    );
    tracing::info!(
        "asking about title memory per frame, all threads: {:.0} kernel askings over {:.0} MB ({:.1} ms, {:.0} pages of 4 KiB found \
         written, {:.0} askings refused); {:.0} questions about holes; view ranges: {:.0} answered by their \
         bits, {:.0} by the guards whole, {:.0} block by block; {:.0} blocks made read-only, {:.0} opened by ourselves; {:.1} ms \
         waiting for the guards, {:.1} ms changing protections; pages taken for the card: {:.1} MB compared, {:.1} MB of them \
         as they were, {:.1} MB to go up in {:.0} runs",
        a[0],
        a[1] / 1024.0,
        a[11] / 1e6,
        a[12],
        a[10],
        a[9],
        a[2],
        a[3],
        a[4],
        a[5],
        a[6],
        a[7] / 1e6,
        a[8] / 1e6,
        s[0] / 1048576.0,
        s[1] / 1048576.0,
        s[2] / 1048576.0,
        s[3],
    );
    tracing::info!(
        "the pass over the heap's views per frame: {:.1} ms looking at slots, {:.1} their copies' spans and refreshes, {:.1} textures; the \
         first two beside the recording, {:.1} ms waited for at the lists' close (or submission)",
        h[0],
        h[1],
        h[2],
        aside::WAITED.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames,
    );
    let r: Vec<f64> = AMONG.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "refreshes among the steps per frame, flushes of many: {:.2} ms sifting, {:.2} asking the write watch ahead over {:.0}          ranges, {:.2} copying on the threads",
        r[0] / 1e6,
        r[1] / 1e6,
        r[3],
        r[2] / 1e6,
    );
}

/// Whether a submission's refreshes of host copies run on several threads,
/// a copy to a thread (`VICTORY_WIDE_REFRESH=0` disables it; `=1` forces it).
///
/// A submission brings some sixty copies up to date, one after the other
/// on the submitting thread: for each, the pages the title wrote are asked
/// for and read through the kernel into the copy. That is the frame line's
/// "copies", 45-50 ms a frame, and the copies have nothing to do with one
/// another: each refresh writes its own copy and its own notes, and reads
/// title memory. With the switch the copies of a flush (four or more) are
/// spread over the threads kept for the snapshots (`crate::shadow::wide`).
/// The write-watch journal and the guards are behind their own locks, as
/// they are for the title's threads.
fn wide_refresh() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wide_refresh_enabled(
            std::env::var("VICTORY_WIDE_REFRESH").ok().as_deref(),
            std::thread::available_parallelism().ok().map(|n| n.get()),
        )
    })
}

fn wide_refresh_enabled(setting: Option<&str>, logical_cpus: Option<usize>) -> bool {
    match setting {
        Some("1") => true,
        Some("0") => false,
        _ => logical_cpus.is_some_and(|n| n >= 4),
    }
}

#[cfg(test)]
#[path = "../tests/unit/host/wide_refresh_tests.rs"]
mod wide_refresh_tests;

mod refresh;
#[cfg(test)]
#[allow(unused_imports)]
use refresh::front_spans;
#[allow(unused_imports)]
use refresh::{
    Batch, NoncardedBloom, Touch, ahead_of_writes, front_spans_into, giant_stripe, largest_first,
    refresh_front, split_giant_spans, split_giant_spans_enabled, written_spans,
};

mod mapped_io;
pub(crate) use mapped_io::{
    copy_mapped, copy_mapped_wc, copy_mapped_wc_nofence, read, read_into, read_plain, read_there, write_mapped,
};
#[allow(unused_imports)]
use mapped_io::{for_pieces, zero};

impl Host {
    /// The queue everything of ours runs on, for a call that must go to it
    /// in order with the lists (`crate::tiles`: a texture's levels are
    /// given memory ahead of the list that uploads them).
    pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
        &self.queue
    }

    /// A pooled, persistently mapped read-back buffer of at least `size`
    /// bytes (`crate::texback::ReadBack`).
    pub(crate) fn read_back(&self, size: u64) -> Option<crate::texback::ReadBack> {
        crate::texback::take_read_back(self, size)
    }

    /// A buffer of `size` bytes the card writes and we read (a read back),
    /// in the state copies into it need.
    pub(crate) fn read_back_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        #[cfg(feature = "diagnostics")]
        {
            crate::copystat::add(crate::copystat::C::ReadBacksMade, 1);
            crate::copystat::add(crate::copystat::C::ReadBacksMadeBytes, size);
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let create = |buffer: &mut Option<ID3D12Resource>| {
            // SAFETY: plain creation of a read-back buffer.
            unsafe {
                self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    buffer,
                )
            }
        };
        let mut made = create(&mut buffer);
        if made.is_err() {
            // A small buffer must not cost the title its life: one more try after a moment, while the card
            // retires what it holds; the caller goes on without a read back.
            std::thread::sleep(std::time::Duration::from_millis(5));
            buffer = None;
            made = create(&mut buffer);
        }
        match made {
            Ok(()) => {
                if let Some(b) = &buffer {
                    crate::residency::set_resource(&self.device, b, crate::residency::Priority::Low);
                    crate::hostmem::committed(crate::hostmem::Pool::ReadBack, &heap, b);
                }
                buffer
            }
            Err(e) => {
                #[cfg(feature = "diagnostics")]
                wbi::probe_detail(&self.device, "create_readback_err", || format!("size={size} err={e}"));
                tracing::warn!(error = %e, size, "no read-back buffer");
                None
            }
        }
    }

    /// A committed upload buffer of `size` bytes, mapped.
    ///
    /// Refused for want of memory (`0x8007000E`), it is asked again once after every spare no
    /// list holds is freed ([`free_all_spares`]): the scratch chunks and the pooled copy
    /// sources are buffers in the same budget, and while a sweep frees them only once the
    /// PC's own memory is short, and keeps some when plenty of it is free, that budget can
    /// run out first. With 15.7 GB of RAM, 368 buffers of 256 KiB were refused in 4 s at
    /// world load and the run ended there (#944).
    pub(crate) fn upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // (cut from a block, if it is small enough: `crate::pool::cpu_buffer`)
        if let Some(cut) = crate::pool::cpu_buffer(&self.device, crate::pool::CpuBuffer::Upload, size) {
            return Some(cut);
        }
        self.upload_buffer_own(size)
    }

    /// [`Host::upload_buffer`] as an allocation of its own.
    pub(crate) fn upload_buffer_own(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[0].fetch_add(1, Ordering::Relaxed);
        MADE[1].fetch_add(size, Ordering::Relaxed);
        let (made, freed) = make_or_free_and_retry(|| self.make_upload_buffer(size), free_all_spares);
        if freed > 0 && made.is_ok() {
            let times = UPLOAD_RETRIED.fetch_add(1, Ordering::Relaxed) + 1;
            if times.is_power_of_two() {
                tracing::warn!(
                    size,
                    freed_mb = freed >> 20,
                    times,
                    "an upload buffer refused for want of memory (0x8007000E) was made once the spares were freed"
                );
            }
        }
        match made {
            Ok(made) => Some(made),
            Err(e) => {
                #[cfg(feature = "diagnostics")]
                wbi::probe_detail(&self.device, "create_upload_err", || format!("size={size} err={e}"));
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, size, "no upload buffer");
                None
            }
        }
    }

    /// [`Host::upload_buffer`]'s one try.
    fn make_upload_buffer(&self, size: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of an upload buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    buffer_not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    buffer_resident(&self.device, b)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "an upload buffer".into());
        }
        made?;
        let buffer = buffer.ok_or_else(windows::core::Error::empty)?;
        crate::residency::set_resource(&self.device, &buffer, crate::residency::Priority::Low);
        crate::hostmem::committed(crate::hostmem::Pool::Upload, &heap, &buffer);
        Ok((buffer, data.cast()))
    }

    /// Whether this device is a discrete NVIDIA adapter (`0x10DE`, non-UMA).
    fn discrete_nvidia(&self) -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            let Some(adapter) = self.adapter.as_ref() else {
                return false;
            };
            // SAFETY: plain DXGI adapter query.
            let nvidia = unsafe { adapter.GetDesc1() }.is_ok_and(|d| d.VendorId == 0x10DE);
            if !nvidia {
                return false;
            }
            let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE::default();
            // SAFETY: writes `arch` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_ARCHITECTURE,
                        (&raw mut arch).cast(),
                        size_of_val(&arch) as u32,
                    )
                    .is_ok()
            };
            let discrete = ok && !arch.UMA.as_bool();
            tracing::info!(discrete, "write-back scratch default");
            discrete
        })
    }

    /// CPU-cached (`WRITE_BACK`, `L0`) GPU buffer in `COMMON` state; returns
    /// the raw error so [`Host::upload_buffer_maybe_wb`] can fall back cleanly.
    pub(crate) fn writeback_upload_buffer(&self, size: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU write-back L0 buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    buffer_not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    buffer_resident(&self.device, b)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a write-back upload buffer".into());
        }
        match made {
            Ok(()) => {
                MADE[0].fetch_add(1, Ordering::Relaxed);
                MADE[1].fetch_add(size, Ordering::Relaxed);
                let buffer = buffer.ok_or_else(windows::core::Error::empty)?;
                crate::residency::set_resource(&self.device, &buffer, crate::residency::Priority::Low);
                crate::hostmem::committed(crate::hostmem::Pool::Upload, &heap, &buffer);
                Ok((buffer, data.cast()))
            }
            Err(e) => {
                tracing::debug!(error = %e, size, "write-back upload buffer failed; falling back to upload heap");
                Err(e)
            }
        }
    }

    /// Allocates a write-back `L0` buffer when `wb` is requested and supported,
    /// otherwise falls back to [`Host::upload_buffer`]. Returns `(buffer, ptr, is_wb)`.
    pub(crate) fn upload_buffer_maybe_wb(&self, size: u64, wb: bool) -> Option<(ID3D12Resource, *mut u8, bool)> {
        use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
        static WB_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
        if wb && WB_OK.load(Ordering::Relaxed) {
            match self.writeback_upload_buffer(size) {
                Ok((buffer, data)) => return Some((buffer, data, true)),
                Err(e) => {
                    tracing::warn!(error = %e, size, "write-back upload memory failed; falling back to upload heap");
                    if matches!(e.code(), E_INVALIDARG | E_NOTIMPL | DXGI_ERROR_UNSUPPORTED) {
                        WB_OK.store(false, Ordering::Relaxed);
                    }
                }
            }
        }
        let (buffer, data) = self.upload_buffer(size)?;
        Some((buffer, data, false))
    }
}

/// The swap chain formats a presented texture can be copied into: its own
/// family's.
pub(crate) fn swap_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format.0 {
        27..=32 => DXGI_FORMAT_R8G8B8A8_UNORM,
        87 | 90 | 91 => DXGI_FORMAT_B8G8R8A8_UNORM,
        23..=25 => DXGI_FORMAT_R10G10B10A2_UNORM,
        9..=14 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => return None,
    })
}

mod present;
pub use present::BUFFERS;
#[allow(unused_imports)]
pub(crate) use present::{LAST_DXGI_PRESENT_US, METER_FPS_TENTHS, PresentOptions};
#[cfg(feature = "diagnostics")]
#[allow(unused_imports)]
use present::FrameTimes;
#[allow(unused_imports)]
use present::{
    Candidate, Meter, Presentation, Presenter, SwapChainRetry, chain_flags, frame_times_line,
    no_alt_enter, pick_title_window, tearing, title_window,
};

/// Tests: what a present put into the back buffer, read back before the
/// panel, notice and menu are drawn over it.
#[cfg(test)]
#[path = "../tests/unit/host/present_seen.rs"]
mod present_seen;

#[cfg(test)]
#[path = "../tests/unit/host/packed_present_tests.rs"]
mod packed_present_tests;

#[cfg(test)]
#[path = "../tests/unit/host/title_window_tests.rs"]
mod title_window_tests;

/// `state` without the bits the host texture's flags forbid: the console
/// lets the title name states its own resources allow (unordered access on
/// a depth target, whose host copy cannot have both).
pub(crate) fn legal_state(texture: &ID3D12Resource, state: u32) -> u32 {
    // SAFETY: a plain query.
    legal_for(unsafe { texture.GetDesc() }.Flags.0 as u32, state)
}

/// [`legal_state`] for a texture with resource flags `flags`.
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits)
}

mod buffers;
pub use buffers::{log_defrag_counters, on_gfx_reload, trigger_gfx_reload};
pub(crate) use buffers::{bind_defrag_counter, transition, trim_spare_local_uavs_to};
#[cfg(feature = "diagnostics")]
use buffers::{fault_in, indirects_around};
#[allow(unused_imports)]
use buffers::{in_flight, last_notes, require_direct_heaps, window};
#[cfg(test)]
use buffers::{BUDGET_LOG_COOLDOWN_MS, BUDGET_LOG_NEVER, budget_change_should_log};

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(all(test, feature = "diagnostics"))]
#[path = "../tests/unit/host/frame_times.rs"]
mod frame_times;

#[cfg(test)]
#[path = "../tests/unit/host/trail.rs"]
mod trail;

#[cfg(test)]
#[path = "../tests/unit/host/spare.rs"]
mod spare;

#[cfg(test)]
#[path = "../tests/unit/host/refresh_tests.rs"]
mod refresh_tests;

#[cfg(test)]
#[path = "../tests/unit/host/batch.rs"]
mod batch;

