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
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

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
pub(crate) fn vram_keep_below(budget: u64, used: u64, line: u64) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    const IDLE_MS: u64 = 5_000;
    const SHORT_MS: u64 = 1_500;
    if budget == 0 {
        return (IDLE_MS, u64::MAX);
    }
    let step = budget / 100;
    let aim = line.saturating_sub(5 * step);
    if used < line.saturating_sub(2 * step) {
        (KEPT_MS, u64::MAX)
    } else if used < line + 5 * step {
        (IDLE_MS, used.saturating_sub(aim))
    } else {
        (SHORT_MS, used.saturating_sub(aim))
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

/// Runs one 16-byte fence-flushing copy on the `ASIDE` NORMAL-priority `COPY`
/// queue to ensure prior page-table updates are visible on the GPU.
fn flush_aside(device: &ID3D12Device, aside: &mut Option<Aside>) -> windows::core::Result<()> {
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    // SAFETY: caller holds `ASIDE` lock; objects live inside `Aside`.
    unsafe {
        let a = ensure_aside(device, aside)?;
        #[cfg(feature = "diagnostics")]
        wbi::check_removed_quiet(device, "mapped_before");
        a.queue.ExecuteCommandLists(&[Some(a.list.clone())]);
        a.value += 1;
        a.queue.Signal(&a.fence, a.value)?;
        if a.fence.GetCompletedValue() < a.value {
            a.fence.SetEventOnCompletion(a.value, a.event)?;
            WaitForSingleObject(a.event, INFINITE);
        }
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

/// Effective idle timeout (in milliseconds) for system-RAM caches (staging
/// buffers, loose shadows, and the mapped pipeline library), scaled down
/// when free physical RAM is low. Never returns less than 2,000 ms.
/// With plenty of it five minutes.
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    let effective = match (avail_phys, crate::residency::headroom()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    ram_idle_for(effective, !crate::residency::limited_host_ram())
}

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
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::residency::refresh();
    if crate::residency::pressured() {
        if idle_reclaim() {
            crate::list::trim_idle(now);
        }
        trim_spare_uploads();
        trim_spare_chunks();
        crate::texback::trim_read_backs();
        send::trim();
    }
    uav_pool::sweep_uav_spare();
    let video = host().and_then(|h| h.video_memory());
    crate::pool::room(video);
    memory_now(video);
    crate::pipeline::trim_library();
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

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued; how much of
/// that while the thread that holds the submission lock was working (the
/// card idle behind us: preparing and copying back are done with the card
/// standing); and how long that thread stood waiting for the card.
///
/// Every send of lists to the queue is followed by a signal on a fence of
/// the clock's own ([`Host::card_sent`]). A thread of the clock waits for
/// the newest signal and notes the moment the card reached it with nothing
/// newer sent; the next send ends that idle stretch.
static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
static WORKING: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 { (now_us() + 1).saturating_sub(since) } else { 0 };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
fn stood(since: std::time::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// What [`CARD_CLOCK_US`] is measured with.
struct CardClock {
    fence: ID3D12Fence,
    /// Signals sent so far; and, while the card has reached the last of
    /// them, since when and what [`worked`] said then.
    state: Mutex<(u64, Option<(std::time::Instant, u64)>)>,
    sent: std::sync::Condvar,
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
            while state.0 == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.0
        };
        // SAFETY: the clock's fence and this thread's event.
        seen = target;
        if unsafe {
            clock.fence.SetEventOnCompletion(target, event).is_err()
                || WaitForSingleObject(event, INFINITE) != WAIT_OBJECT_0
                || !(target..u64::MAX).contains(&clock.fence.GetCompletedValue())
        } {
            continue;
        }
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == target && state.1.is_none() {
            state.1 = Some((std::time::Instant::now(), worked()));
            crate::timeline::point("queue observed empty", target);
        }
    }
}

/// For the frame-rate line: [`CARD_CLOCK_US`] per frame, `ms` being the
/// frame's time.
fn card_clock_line(frames: f64, ms: f64) {
    let [idle, behind, stood] = [0, 1, 2].map(|i| CARD_CLOCK_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    tracing::info!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest outside marked submit work; the submitting thread stood waiting for the card {stood:.1} ms",
        if ms > 0.0 { (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0) } else { 0.0 }
    );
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

/// The host if it has been made (never makes it).
pub(crate) fn host_made() -> Option<&'static Host> {
    HOST.get().and_then(|h| h.as_ref())
}

pub(crate) fn host() -> Option<&'static Host> {
    HOST.get_or_init(|| match create() {
        Ok(host) => Some(host),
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
        let rtv_start = rtvs.GetCPUDescriptorHandleForHeapStart().ptr;
        let dsv_start = dsvs.GetCPUDescriptorHandleForHeapStart().ptr;
        tracing::info!("host D3D12 device ready");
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
        })
    }
}

impl Host {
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
    write_epoch: std::sync::atomic::AtomicU64,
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
    /// Fast atomic state mirroring `deferred.batch_writes`:
    /// `0` = `None`, `1` = `Some(empty)`, `2` = `Some(non_empty)`. Lets
    /// `batch_written` and `note_batch_write` skip locking `deferred`.
    batch_write_state: std::sync::atomic::AtomicU8,
    /// The title calls that may record into the list ([`HostList::title_call`]).
    title_calls: std::sync::atomic::AtomicU64,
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
    meter: AtomicU32,
    /// With `crate::cardmeter::pipelines`: the pair of the pipeline bound
    /// last, open until the next one is bound or the list closes.
    pipeline_meter: AtomicU32,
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

impl Drop for HostList {
    fn drop(&mut self) {
        if self.prelude.get_mut().unwrap_or_else(|e| e.into_inner()).is_some() {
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

/// Since the start: host list allocators and prelude allocators taken anew
/// ([`allocator_trim`]).
pub(crate) static ALLOCATOR_TRIMS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// With [`allocator_trim`]: `allocator`, made at `made`, is replaced by a
/// new one if it is old enough, and the old one is retired. Whether it was
/// (the new one needs no reset). To be called only where the allocator's
/// last commands have run. Without the switch: nothing, false.
fn allocator_refresh(allocator: &mut ID3D12CommandAllocator, made: &mut u64, count: &std::sync::atomic::AtomicU64) -> bool {
    let Some(secs) = allocator_trim() else {
        return false;
    };
    let now = now_ms();
    if now.saturating_sub(*made) < secs * 1000 {
        return false;
    }
    let Some(host) = host() else {
        return false;
    };
    // SAFETY: plain object creation.
    let fresh: windows::core::Result<ID3D12CommandAllocator> =
        unsafe { host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) };
    match fresh {
        Ok(fresh) => {
            retire(std::mem::replace(allocator, fresh));
            *made = now;
            count.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(_) => {
            // No new one now: the old one serves on, and is asked again later.
            *made = now;
            false
        }
    }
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
    // times. In the depth texture the stencil plane's subresources follow
    // the depth plane's; the twin has the one plane.
    let Some(host) = host() else { return };
    // SAFETY: a live texture.
    let of = unsafe { depth.GetDesc() };
    let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
    let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
    // SAFETY: a plain query writing `planes` footprints.
    unsafe {
        host.device.GetCopyableFootprints(
            &of,
            planes,
            planes,
            0,
            Some(rows.as_mut_ptr()),
            None,
            None,
            None,
        );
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

/// Whether lightweight GPU-side `WriteBufferImmediate` breadcrumb tracing is on
/// (`VICTORY_WBI_TRACE=1`, diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(crate) fn wbi_trace_on() -> bool {
    crate::asked_for!("VICTORY_WBI_TRACE")
}

#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WbiSync {
    Off,
    Submit,
    List,
}

#[cfg(feature = "diagnostics")]
fn wbi_sync_mode() -> WbiSync {
    static MODE: OnceLock<WbiSync> = OnceLock::new();
    *MODE.get_or_init(|| {
        if !wbi_trace_on() {
            return WbiSync::Off;
        }
        match std::env::var("VICTORY_WBI_SYNC").ok().as_deref().map(str::trim) {
            Some("1") | Some("list") => WbiSync::List,
            Some("submit") | Some("2") => WbiSync::Submit,
            _ => WbiSync::Off,
        }
    })
}

#[cfg(feature = "diagnostics")]
fn wbi_sync_on() -> bool {
    wbi_sync_mode() != WbiSync::Off
}

#[cfg(feature = "diagnostics")]
fn wbi_sync_list() -> bool {
    wbi_sync_mode() == WbiSync::List
}

/// GPU-side `WriteBufferImmediate` breadcrumb ring (`VICTORY_WBI_TRACE=1`,
/// diagnostics builds). Writes 32-bit sequence markers directly into a
/// persistently mapped readback buffer via `MARKER_IN`/`MARKER_OUT` so even when
/// DRED breadcrumbs come back empty on silent `0x887A0005` removals, we see the
/// exact active command list and operation that began without finishing.
#[cfg(feature = "diagnostics")]
mod wbi {
    use std::collections::{BTreeSet, HashSet};
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
    use windows::core::Interface;

    const OP_RING: usize = 262_144;
    const LIST_RING: usize = 16_384;
    const EXEC_RING: usize = 8_192;
    const STAGE_RING: usize = 128;
    const OP_MASK: usize = OP_RING - 1;
    const LIST_MASK: usize = LIST_RING - 1;
    const EXEC_MASK: usize = EXEC_RING - 1;
    const STAGE_MASK: usize = STAGE_RING - 1;
    pub(super) const COPY_CHANNELS: usize = 4;
    const COPY_RING: usize = 16;
    const COPY_CHANNEL_NAMES: [&str; COPY_CHANNELS] = [
        "relay_copy",
        "tex_ahead_0",
        "tex_ahead_1",
        "upq_copy",
    ];

    #[derive(Clone, Default)]
    pub(super) struct StageEntry {
        pub(super) seq: u64,
        pub(super) us: u64,
        pub(super) tid: u32,
        pub(super) stage: &'static str,
        pub(super) detail: String,
        pub(super) ok: bool,
    }

    struct SyncEvent(HANDLE);

    // SAFETY: Win32 event handle is only waited on while holding its `Mutex`.
    unsafe impl Send for SyncEvent {}

    struct WbiTracker {
        buffer: ID3D12Resource,
        gpu_va: u64,
        ptr: *const u32,
        copy_src: ID3D12Resource,
        copy_src_ptr: *mut u32,
        next_op: AtomicU32,
        next_list: AtomicU32,
        ops: Mutex<Vec<(u32, u32, String)>>,
        lists: Mutex<Vec<(u32, String)>>,
        next_exec: AtomicU64,
        last_completed_exec: AtomicU64,
        execs: Mutex<Vec<(u64, u64, u32, String)>>,
        next_stage: AtomicU64,
        stages: Mutex<Vec<StageEntry>>,
        copy_next: [AtomicU32; COPY_CHANNELS],
        copy_labels: [Mutex<(u32, String)>; COPY_CHANNELS],
        flush_fence: ID3D12Fence,
        flush_event: Mutex<SyncEvent>,
        fault_isolated: AtomicBool,
    }

    // SAFETY: `ID3D12Resource` is free-threaded, the readback and upload
    // buffers stay mapped in static storage for the process lifetime, and ring
    // vectors/labels are protected by `Mutex`.
    unsafe impl Send for WbiTracker {}
    // SAFETY: as above.
    unsafe impl Sync for WbiTracker {}

    impl WbiTracker {
        fn new(device: &ID3D12Device) -> Option<Self> {
            let mut opts3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
            // SAFETY: valid `CheckFeatureSupport` struct for `D3D12_FEATURE_D3D12_OPTIONS3`.
            let supported = unsafe {
                device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS3,
                    std::ptr::from_mut(&mut opts3).cast(),
                    std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
                )
            }
            .is_ok()
                && opts3
                    .WriteBufferImmediateSupportFlags
                    .contains(D3D12_COMMAND_LIST_SUPPORT_FLAG_DIRECT);
            if !supported {
                tracing::warn!("GPU WriteBufferImmediate not supported on DIRECT lists; VICTORY_WBI_TRACE disabled");
                return None;
            }
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 256,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: plain committed readback buffer creation in `COPY_DEST`.
            unsafe {
                device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut res,
                    )
                    .ok()?;
            }
            let buffer = res?;
            let mut raw_ptr = std::ptr::null_mut();
            // SAFETY: persistently maps the committed readback buffer for post-fault CPU reads.
            unsafe {
                buffer.Map(0, None, Some(&mut raw_ptr)).ok()?;
            }
            if raw_ptr.is_null() {
                return None;
            }
            let up_heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            };
            let mut up_res: Option<ID3D12Resource> = None;
            // SAFETY: plain committed 256-byte upload buffer for COPY-queue sequence markers.
            unsafe {
                device
                    .CreateCommittedResource(
                        &up_heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                        None,
                        &mut up_res,
                    )
                    .ok()?;
            }
            let copy_src = up_res?;
            let mut copy_raw = std::ptr::null_mut();
            // SAFETY: persistently maps the 256-byte upload ring buffer for COPY-queue markers.
            unsafe {
                copy_src.Map(0, None, Some(&mut copy_raw)).ok()?;
            }
            if copy_raw.is_null() {
                return None;
            }
            // SAFETY: live committed buffer resource.
            let gpu_va = unsafe { buffer.GetGPUVirtualAddress() };
            // SAFETY: plain fence + Win32 event creation for per-list WBI flushes/waits.
            let flush_fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()? };
            // SAFETY: plain auto-reset Win32 event owned for process lifetime.
            let flush_event = unsafe { CreateEventW(None, false, false, None).ok()? };
            tracing::info!(
                gpu_va = format_args!("{gpu_va:#x}"),
                sync = ?super::wbi_sync_mode(),
                op_ring = OP_RING,
                list_ring = LIST_RING,
                exec_ring = EXEC_RING,
                "GPU WriteBufferImmediate crash tracing enabled (VICTORY_WBI_TRACE=1)"
            );
            Some(Self {
                buffer,
                gpu_va,
                ptr: raw_ptr.cast::<u32>(),
                copy_src,
                copy_src_ptr: copy_raw.cast::<u32>(),
                next_op: AtomicU32::new(1),
                next_list: AtomicU32::new(1),
                ops: Mutex::new(vec![(0, 0, String::new()); OP_RING]),
                lists: Mutex::new(vec![(0, String::new()); LIST_RING]),
                next_exec: AtomicU64::new(1),
                last_completed_exec: AtomicU64::new(0),
                execs: Mutex::new(vec![(0, 0, 0, String::new()); EXEC_RING]),
                next_stage: AtomicU64::new(1),
                stages: Mutex::new(vec![StageEntry::default(); STAGE_RING]),
                copy_next: [const { AtomicU32::new(1) }; COPY_CHANNELS],
                copy_labels: std::array::from_fn(|_| Mutex::new((0, String::new()))),
                flush_fence,
                flush_event: Mutex::new(SyncEvent(flush_event)),
                fault_isolated: AtomicBool::new(false),
            })
        }
    }

    static TRACKER: OnceLock<Option<WbiTracker>> = OnceLock::new();

    fn tracker() -> Option<&'static WbiTracker> {
        if !super::wbi_trace_on() {
            return None;
        }
        TRACKER
            .get_or_init(|| super::host().and_then(|h| WbiTracker::new(&h.device)))
            .as_ref()
    }

    fn alloc_non_zero(counter: &AtomicU32) -> u32 {
        loop {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            if seq != 0 {
                return seq;
            }
        }
    }

    fn emit_wbi(
        list: &ID3D12GraphicsCommandList,
        dest: u64,
        value: u32,
        mode: D3D12_WRITEBUFFERIMMEDIATE_MODE,
    ) {
        let Ok(list2) = list.cast::<ID3D12GraphicsCommandList2>() else {
            return;
        };
        let param = D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
            Dest: dest,
            Value: value,
        };
        // SAFETY: `list2` is an open DIRECT command list and `dest` targets our
        // permanently live readback buffer in `D3D12_RESOURCE_STATE_COPY_DEST`.
        unsafe {
            list2.WriteBufferImmediate(1, &param, Some(&mode));
        }
    }

    pub(super) fn alloc_and_begin_list(list: &ID3D12GraphicsCommandList) -> u32 {
        let Some(t) = tracker() else {
            return 0;
        };
        let seq = alloc_non_zero(&t.next_list);
        emit_wbi(list, t.gpu_va + 8, seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_IN);
        seq
    }

    pub(super) fn record_list_end(
        list: &ID3D12GraphicsCommandList,
        list_seq: u32,
        pipelines: &BTreeSet<String>,
        fallback: impl FnOnce() -> String,
    ) {
        if list_seq == 0 {
            return;
        }
        let Some(t) = tracker() else {
            return;
        };
        let mut summary = String::new();
        for (i, name) in pipelines.iter().take(64).enumerate() {
            if i > 0 {
                summary.push_str(", ");
            }
            summary.push_str(name);
        }
        if pipelines.len() > 64 {
            let _ = write!(summary, " (+{} more)", pipelines.len() - 64);
        }
        if summary.is_empty() {
            summary = fallback();
        }
        {
            let mut ring = t.lists.lock().unwrap_or_else(|e| e.into_inner());
            ring[(list_seq as usize) & LIST_MASK] = (list_seq, summary);
        }
        emit_wbi(list, t.gpu_va + 12, list_seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
    }

    pub(super) fn begin_op(
        list: &ID3D12GraphicsCommandList,
        list_seq: u32,
        label: impl FnOnce() -> String,
    ) -> u32 {
        if list_seq == 0 {
            return 0;
        }
        let Some(t) = tracker() else {
            return 0;
        };
        let op_seq = alloc_non_zero(&t.next_op);
        let text = label();
        {
            let mut ring = t.ops.lock().unwrap_or_else(|e| e.into_inner());
            ring[(op_seq as usize) & OP_MASK] = (op_seq, list_seq, text);
        }
        emit_wbi(list, t.gpu_va, op_seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_IN);
        op_seq
    }

    pub(super) fn end_op(list: &ID3D12GraphicsCommandList, op_seq: u32) {
        if op_seq == 0 {
            return;
        }
        let Some(t) = tracker() else {
            return;
        };
        emit_wbi(list, t.gpu_va + 4, op_seq, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
    }

    pub(super) fn begin_standalone(
        list: &ID3D12GraphicsCommandList,
        label: impl FnOnce() -> String,
    ) -> (u32, u32) {
        if !super::wbi_trace_on() {
            return (0, 0);
        }
        let list_seq = alloc_and_begin_list(list);
        if list_seq == 0 {
            return (0, 0);
        }
        let op_seq = begin_op(list, list_seq, label);
        (list_seq, op_seq)
    }

    pub(super) fn end_standalone(
        list: &ID3D12GraphicsCommandList,
        tokens: (u32, u32),
        summary: &str,
    ) {
        if tokens.0 == 0 {
            return;
        }
        end_op(list, tokens.1);
        let Some(t) = tracker() else {
            return;
        };
        {
            let mut ring = t.lists.lock().unwrap_or_else(|e| e.into_inner());
            ring[(tokens.0 as usize) & LIST_MASK] = (tokens.0, summary.to_owned());
        }
        emit_wbi(list, t.gpu_va + 12, tokens.0, D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT);
    }

    pub(super) fn copy_begin(
        ch: usize,
        list: &ID3D12GraphicsCommandList,
        label: impl FnOnce() -> String,
    ) -> u32 {
        if ch >= COPY_CHANNELS || !super::wbi_trace_on() {
            return 0;
        }
        let Some(t) = tracker() else {
            return 0;
        };
        let seq = alloc_non_zero(&t.copy_next[ch]);
        let text = label();
        {
            let mut slot_label = t.copy_labels[ch].lock().unwrap_or_else(|e| e.into_inner());
            *slot_label = (seq, text);
        }
        let ring_idx = (seq as usize) & (COPY_RING - 1);
        let word_off = ch * COPY_RING + ring_idx;
        let src_off = (word_off * 4) as u64;
        let dst_off = 16 + (ch as u64) * 8;
        // SAFETY: `copy_src_ptr` points to the 256-byte persistently mapped upload
        // buffer (`COPY_CHANNELS * COPY_RING * 4 == 256`); `list` is an open COPY
        // command list and `t.buffer` is permanently live in `COPY_DEST`.
        unsafe {
            t.copy_src_ptr.add(word_off).write_volatile(seq);
            list.CopyBufferRegion(&t.buffer, dst_off, &t.copy_src, src_off, 4);
        }
        seq
    }

    pub(super) fn copy_end(ch: usize, list: &ID3D12GraphicsCommandList, seq: u32) {
        if seq == 0 || ch >= COPY_CHANNELS {
            return;
        }
        let Some(t) = tracker() else {
            return;
        };
        let ring_idx = (seq as usize) & (COPY_RING - 1);
        let src_off = ((ch * COPY_RING + ring_idx) * 4) as u64;
        let dst_off = 20 + (ch as u64) * 8;
        // SAFETY: `list` is an open COPY command list and both buffers are
        // permanently live (`t.buffer` in `COPY_DEST`, `t.copy_src` in `GENERIC_READ`).
        unsafe {
            list.CopyBufferRegion(&t.buffer, dst_off, &t.copy_src, src_off, 4);
        }
    }

    fn sample_completed_exec(t: &WbiTracker) {
        // SAFETY: permanently live fence.
        let done = unsafe { t.flush_fence.GetCompletedValue() };
        if done != u64::MAX {
            t.last_completed_exec.fetch_max(done, Ordering::Relaxed);
        }
    }

    pub(super) fn note_exec(sub_num: u64, list_seq: u32, tag: String) -> u64 {
        let Some(t) = tracker() else {
            return 0;
        };
        sample_completed_exec(t);
        let seq = t.next_exec.fetch_add(1, Ordering::Relaxed);
        let mut ring = t.execs.lock().unwrap_or_else(|e| e.into_inner());
        ring[(seq as usize) & EXEC_MASK] = (seq, sub_num, list_seq, tag);
        seq
    }

    pub(super) fn note_exec_batch(sub_num: u64, list_seqs: &[u32], list_tags: &[String]) -> u64 {
        let Some(t) = tracker() else {
            return 0;
        };
        sample_completed_exec(t);
        if list_tags.is_empty() {
            return t.next_exec.fetch_add(1, Ordering::Relaxed);
        }
        let first = t.next_exec.fetch_add(list_tags.len() as u64, Ordering::Relaxed);
        let mut ring = t.execs.lock().unwrap_or_else(|e| e.into_inner());
        for (i, tag) in list_tags.iter().enumerate() {
            let seq = first + i as u64;
            let list_seq = list_seqs.get(i).copied().unwrap_or(0);
            ring[(seq as usize) & EXEC_MASK] = (seq, sub_num, list_seq, tag.clone());
        }
        first + list_tags.len() as u64 - 1
    }

    pub(super) fn note_event(stage: &str) -> u64 {
        note_exec(0, 0, format!("[{stage}]"))
    }

    fn wait_flush_fence(t: &WbiTracker, seq: u64) {
        let ev = t.flush_event.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: permanently live fence and mutex-guarded event handle.
        unsafe {
            if t.flush_fence.GetCompletedValue() < seq
                && t.flush_fence.SetEventOnCompletion(seq, ev.0).is_ok()
            {
                WaitForSingleObject(ev.0, INFINITE);
            }
        }
        drop(ev);
        sample_completed_exec(t);
    }

    fn record_stage(t: &WbiTracker, stage: &'static str, detail: String, ok: bool) {
        let seq = t.next_stage.fetch_add(1, Ordering::Relaxed);
        let entry = StageEntry {
            seq,
            us: super::now_us(),
            tid: super::thread_id(),
            stage,
            detail,
            ok,
        };
        let mut ring = t.stages.lock().unwrap_or_else(|e| e.into_inner());
        ring[(seq as usize) & STAGE_MASK] = entry;
    }

    /// Zero-GPU-sync `GetDeviceRemovedReason()` probe recorded into `STAGE_RING`.
    /// When the device transitions from `S_OK` to removed on any thread, the first
    /// thread to observe it logs the chronological cross-thread `stage_trace`
    /// plus the full WBI report so inter-submission and async-queue removals
    /// pinpoint the exact preceding operation.
    pub(super) fn probe(device: &ID3D12Device, stage: &'static str) {
        probe_detail(device, stage, String::new);
    }

    /// [`probe`] with a lazily formatted detail string (only evaluated when
    /// `VICTORY_WBI_TRACE=1`).
    pub(super) fn probe_detail(
        device: &ID3D12Device,
        stage: &'static str,
        detail: impl FnOnce() -> String,
    ) {
        let Some(t) = tracker() else {
            return;
        };
        // SAFETY: plain device removal query.
        let removed = unsafe { device.GetDeviceRemovedReason() };
        let detail = detail();
        record_stage(t, stage, detail.clone(), removed.is_ok());
        if let Err(e) = removed
            && !t.fault_isolated.swap(true, Ordering::AcqRel)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            let tid = super::thread_id();
            tracing::error!(
                stage,
                tid,
                detail = %detail,
                ?debug_layer,
                dred = %dred,
                error = %e,
                report = %report(),
                "wbi: GPU DEVICE REMOVED AT PROBE"
            );
        }
    }

    /// Checks `GetDeviceRemovedReason()` immediately before submitting a batch
    /// of command lists (`VICTORY_WBI_TRACE=1`) so a removal caused by another
    /// queue or thread between submissions is never misattributed to this batch.
    pub(super) fn before_submit(
        device: &ID3D12Device,
        where_tag: &'static str,
        sub_num: u64,
        all_tags: &[String],
    ) {
        let Some(t) = tracker() else {
            return;
        };
        sample_completed_exec(t);
        // SAFETY: plain device removal query.
        let removed = unsafe { device.GetDeviceRemovedReason() };
        record_stage(t, where_tag, format!("before S{sub_num} lists={}", all_tags.len()), removed.is_ok());
        if let Err(e) = removed
            && !t.fault_isolated.swap(true, Ordering::AcqRel)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            tracing::error!(
                where_tag,
                sub_num,
                ?all_tags,
                ?debug_layer,
                dred = %dred,
                error = %e,
                report = %report(),
                "wbi: GPU DEVICE ALREADY REMOVED BEFORE SUBMISSION"
            );
        }
    }

    /// Signals the WBI fence after a batched submission. Under
    /// `VICTORY_WBI_SYNC=submit`, waits once for the entire submission and
    /// immediately checks `GetDeviceRemovedReason()`. Under `WBI_SYNC=off`,
    /// checks `Signal` / `GetDeviceRemovedReason()` without blocking.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn after_submit(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        exec_seq: u64,
        where_tag: &'static str,
        sub_num: u64,
        list_tags: &[String],
        list_seqs: &[u32],
        list_ops: &[Option<Vec<String>>],
    ) {
        let Some(t) = tracker() else {
            return;
        };
        let sig_res = if exec_seq != 0 {
            // SAFETY: live queue and permanently live tracker fence.
            unsafe { queue.Signal(&t.flush_fence, exec_seq) }
        } else {
            Ok(())
        };
        let sync = super::wbi_sync_mode() == super::WbiSync::Submit;
        let wait_t0 = std::time::Instant::now();
        if sync && sig_res.is_ok() && exec_seq != 0 {
            wait_flush_fence(t, exec_seq);
        }
        let wait_us = wait_t0.elapsed().as_micros() as u64;
        // SAFETY: plain device removal & fence queries.
        let reason_res = unsafe { device.GetDeviceRemovedReason() };
        let fence_val = unsafe { t.flush_fence.GetCompletedValue() };
        let sig_ok = sig_res.is_ok();
        let removed = sig_res.and(reason_res.clone());
        record_stage(
            t,
            where_tag,
            format!("after S{sub_num} E{exec_seq} lists={} wait_us={wait_us}", list_tags.len()),
            removed.is_ok(),
        );
        if let Err(e) = removed
            && !t.fault_isolated.swap(true, Ordering::AcqRel)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            let mut ops_summary = String::new();
            let mut dumped = 0usize;
            for (i, ops_opt) in list_ops.iter().enumerate() {
                let Some(ops) = ops_opt.as_deref() else {
                    continue;
                };
                if ops.is_empty() || dumped >= 8 {
                    continue;
                }
                let tag = list_tags.get(i).map_or("?", String::as_str);
                let _ = write!(ops_summary, "\n  [{i}:{tag}] ");
                for (j, op) in ops.iter().take(64).enumerate() {
                    if j > 0 {
                        ops_summary.push_str(" | ");
                    }
                    let _ = write!(ops_summary, "#{j}:{op}");
                }
                if ops.len() > 64 {
                    let _ = write!(ops_summary, " ...(+{} ops)", ops.len() - 64);
                }
                dumped += 1;
            }
            let heading = if sync {
                "wbi sync: EXACT FAULTING SUBMISSION ISOLATED"
            } else {
                "wbi async: GPU DEVICE REMOVAL DETECTED AFTER SUBMISSION"
            };
            tracing::error!(
                where_tag,
                sub_num,
                exec_seq,
                sig_ok,
                wait_us,
                fence_val = format_args!("{fence_val:#x}"),
                reason = ?reason_res,
                ?list_tags,
                ?list_seqs,
                ?debug_layer,
                dred = %dred,
                ops = %ops_summary,
                error = %e,
                report = %report(),
                "{heading}"
            );
        }
    }

    /// Checks `GetDeviceRemovedReason()` immediately before submitting a single
    /// command list under `VICTORY_WBI_SYNC=1` so a removal caused by another
    /// queue or thread between submissions is never misattributed to `lists[idx]`.
    pub(super) fn before_list(
        device: &ID3D12Device,
        where_tag: &str,
        idx: usize,
        total: usize,
        list_tag: &str,
        all_tags: &[String],
    ) {
        let Some(t) = tracker() else {
            return;
        };
        sample_completed_exec(t);
        // SAFETY: plain device removal query.
        if let Err(e) = unsafe { device.GetDeviceRemovedReason() }
            && !t.fault_isolated.swap(true, Ordering::Relaxed)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            tracing::error!(
                where_tag,
                idx,
                total,
                list_tag,
                ?all_tags,
                ?debug_layer,
                dred = %dred,
                error = %e,
                report = %report(),
                "wbi sync: GPU DEVICE ALREADY REMOVED BEFORE COMMAND LIST"
            );
        }
    }

    /// Signals an internal fence on `queue` after a single command list. Under
    /// `VICTORY_WBI_SYNC=1` (`WbiSync::List`), waits on CPU for that single list
    /// and immediately checks `GetDeviceRemovedReason()` to isolate the exact
    /// faulting command list before the next one is even submitted.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn after_list(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        exec_seq: u64,
        where_tag: &str,
        idx: usize,
        total: usize,
        list_tag: &str,
        all_tags: &[String],
        list_ops: Option<&[String]>,
    ) {
        let Some(t) = tracker() else {
            return;
        };
        // SAFETY: live queue and permanently live tracker fence.
        let sig_res = unsafe { queue.Signal(&t.flush_fence, exec_seq) };
        if !super::wbi_sync_list() {
            return;
        }
        if sig_res.is_ok() {
            wait_flush_fence(t, exec_seq);
        }
        // SAFETY: plain device removal query.
        if let Err(e) = sig_res.and_then(|()| unsafe { device.GetDeviceRemovedReason() })
            && !t.fault_isolated.swap(true, Ordering::Relaxed)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            let ops_summary = list_ops.map(|ops| {
                let mut s = String::new();
                for (i, op) in ops.iter().enumerate() {
                    if i > 0 {
                        s.push_str(" | ");
                    }
                    let _ = write!(s, "#{i}:{op}");
                }
                s
            });
            tracing::error!(
                where_tag,
                idx,
                total,
                exec_seq,
                list_tag,
                ?all_tags,
                ?debug_layer,
                dred = %dred,
                ops = ops_summary.as_deref().unwrap_or(""),
                error = %e,
                report = %report(),
                "wbi sync: EXACT FAULTING COMMAND LIST ISOLATED"
            );
        }
    }

    /// Lightweight `GetDeviceRemovedReason()` probe (without draining `queue`
    /// or appending to `EXEC_RING`) for high-frequency calls like `host::mapped`.
    pub(super) fn check_removed_quiet(device: &ID3D12Device, stage: &'static str) {
        probe(device, stage);
    }

    /// Lightweight `GetDeviceRemovedReason()` probe (plus `EXEC_RING` marker)
    /// at asynchronous queue boundaries (such as `hwrt::InitQueue`,
    /// `before_card_sync`, `after_relay_copy`) whenever `VICTORY_WBI_TRACE=1`.
    pub(super) fn check_removed(device: &ID3D12Device, stage: &'static str) {
        let Some(t) = tracker() else {
            return;
        };
        let _ = note_event(stage);
        // SAFETY: plain device removal query.
        let removed = unsafe { device.GetDeviceRemovedReason() };
        record_stage(t, stage, String::new(), removed.is_ok());
        if let Err(e) = removed
            && !t.fault_isolated.swap(true, Ordering::AcqRel)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            let tid = super::thread_id();
            tracing::error!(
                stage,
                tid,
                ?debug_layer,
                dred = %dred,
                error = %e,
                report = %report(),
                "wbi: GPU DEVICE REMOVED AT BOUNDARY"
            );
        }
    }

    /// Fence + `GetDeviceRemovedReason()` probe at non-list GPU boundaries
    /// (`card_sync`, `before_present`, `after_present`). Waits on GPU completion
    /// when `VICTORY_WBI_SYNC` is `1`/`submit`, and always records `EXEC_RING`
    /// and checks `GetDeviceRemovedReason()` whenever `VICTORY_WBI_TRACE=1`.
    pub(super) fn check_sync_point(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        stage: &'static str,
        exec_override: Option<u64>,
    ) {
        let Some(t) = tracker() else {
            return;
        };
        let seq = exec_override.unwrap_or_else(|| note_event(stage));
        // SAFETY: live queue and permanently live tracker fence.
        let sig_res = unsafe { queue.Signal(&t.flush_fence, seq) };
        let wait_t0 = std::time::Instant::now();
        if super::wbi_sync_on() && sig_res.is_ok() {
            wait_flush_fence(t, seq);
        }
        let wait_us = wait_t0.elapsed().as_micros() as u64;
        // SAFETY: plain device removal & fence queries.
        let reason_res = unsafe { device.GetDeviceRemovedReason() };
        let fence_val = unsafe { t.flush_fence.GetCompletedValue() };
        let sig_ok = sig_res.is_ok();
        let removed = sig_res.and(reason_res.clone());
        record_stage(t, stage, format!("E{seq} wait_us={wait_us}"), removed.is_ok());
        if let Err(e) = removed
            && !t.fault_isolated.swap(true, Ordering::AcqRel)
        {
            let debug_layer = super::made_host().and_then(|h| h.log_messages());
            let dred = super::made_host().map(|h| h.removal_data(&[])).unwrap_or_default();
            let tid = super::thread_id();
            tracing::error!(
                stage,
                tid,
                exec_seq = seq,
                sig_ok,
                wait_us,
                fence_val = format_args!("{fence_val:#x}"),
                reason = ?reason_res,
                ?debug_layer,
                dred = %dred,
                error = %e,
                report = %report(),
                "wbi: GPU DEVICE REMOVED AT SYNC POINT"
            );
        }
    }

    pub(super) fn log_failed_runs(runs: &[&super::HostList]) {
        if !super::wbi_trace_on() {
            return;
        }
        let mut summary = String::new();
        for (i, r) in runs.iter().take(256).enumerate() {
            if i > 0 {
                summary.push_str(", ");
            }
            let wl = r.wbi_list.load(Ordering::Acquire);
            let up = r.upscale.load(Ordering::Relaxed) != 0;
            let hud = r.hudless.load(Ordering::Relaxed) != 0;
            let pipes_guard = r.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            let mut pipes = String::new();
            for (j, name) in pipes_guard.iter().enumerate() {
                if j > 0 {
                    pipes.push(',');
                }
                pipes.push_str(name);
            }
            let _ = write!(summary, "#{i}:L{wl}(up={up},hud={hud},pipes=[{pipes}])");
        }
        if runs.len() > 256 {
            let _ = write!(summary, " ... (+{} more)", runs.len() - 256);
        }
        tracing::error!("wbi failed submission runs ({}): {summary}", runs.len());
    }

    pub(super) fn format_report(
        op_in: u32,
        op_out: u32,
        list_in: u32,
        list_out: u32,
        ops: &[(u32, u32, String)],
        lists: &[(u32, String)],
        copy_state: &[(u32, u32, u32, String); COPY_CHANNELS],
    ) -> String {
        let mut out = format!(
            "markers op_in={op_in} op_out={op_out} list_in={list_in} list_out={list_out}"
        );
        let mut copy_parts = Vec::new();
        for (ch, (c_in, c_out, last_seq, label)) in copy_state.iter().enumerate() {
            if *c_in == 0 && *c_out == 0 && *last_seq == 0 {
                continue;
            }
            let flag = if c_in != c_out { " [IN!=OUT]" } else { "" };
            let name = COPY_CHANNEL_NAMES[ch];
            copy_parts.push(format!("{name}={c_in}/{c_out}{flag}(last=#{last_seq} [{label}])"));
        }
        if !copy_parts.is_empty() {
            let _ = write!(out, "; copy_queues: {}", copy_parts.join(", "));
        }
        let lookup_list = |seq: u32| -> Option<&str> {
            if seq == 0 || lists.is_empty() {
                return None;
            }
            let slot = &lists[(seq as usize) & (lists.len() - 1)];
            (slot.0 == seq).then_some(slot.1.as_str())
        };
        let lookup_op = |seq: u32| -> Option<&(u32, u32, String)> {
            if seq == 0 || ops.is_empty() {
                return None;
            }
            let slot = &ops[(seq as usize) & (ops.len() - 1)];
            (slot.0 == seq).then_some(slot)
        };
        if list_in != 0 {
            let summary = lookup_list(list_in).unwrap_or("active/unclosed");
            let _ = write!(out, "; list_in L{list_in}=[{summary}]");
        }
        if list_out != 0 && list_out != list_in {
            let summary = lookup_list(list_out).unwrap_or("missing");
            let _ = write!(out, "; list_out L{list_out}=[{summary}]");
        }
        if list_out != 0 && !lists.is_empty() {
            let mut recent_lists = Vec::new();
            for delta in -6i64..=6 {
                let seq = if delta < 0 {
                    list_out.wrapping_sub((-delta) as u32)
                } else {
                    list_out.wrapping_add(delta as u32)
                };
                if let Some(summary) = lookup_list(seq) {
                    recent_lists.push((seq, summary));
                }
            }
            if !recent_lists.is_empty() {
                out.push_str("; recent_lists:");
                for (seq, summary) in recent_lists {
                    let tag = if seq == list_in && seq == list_out {
                        " [IN,OUT]"
                    } else if seq == list_in {
                        " [IN]"
                    } else if seq == list_out {
                        " [OUT]"
                    } else {
                        ""
                    };
                    let _ = write!(out, "\n  L{seq}{tag}: [{summary}]");
                }
            }
        }
        let mut shown = HashSet::new();
        let mut entries = Vec::new();
        let push_seq = |seq: u32, shown: &mut HashSet<u32>, entries: &mut Vec<(u32, u32, String)>| {
            if seq != 0
                && let Some((s, l, label)) = lookup_op(seq)
                && shown.insert(*s)
            {
                entries.push((*s, *l, label.clone()));
            }
        };
        for delta in -2i64..=8 {
            let seq = if delta < 0 {
                op_out.wrapping_sub((-delta) as u32)
            } else {
                op_out.wrapping_add(delta as u32)
            };
            push_seq(seq, &mut shown, &mut entries);
        }
        if op_in != 0 {
            push_seq(op_in, &mut shown, &mut entries);
        }
        // Also surface upcoming ops belonging specifically to `list_in`, in case
        // parallel recording interleaved sequence numbers from other lists.
        if list_in != 0 && !ops.is_empty() {
            let mut list_hits = 0usize;
            for step in 1u32..=512 {
                let seq = op_out.wrapping_add(step);
                if let Some((s, l, label)) = lookup_op(seq)
                    && *l == list_in
                {
                    if shown.insert(*s) {
                        entries.push((*s, *l, label.clone()));
                    }
                    list_hits += 1;
                    if list_hits >= 4 {
                        break;
                    }
                }
            }
        }
        if !entries.is_empty() {
            out.push_str("; ops:");
            for (s, l, label) in entries {
                let tag = if s == op_in && s == op_out {
                    " [IN,OUT]"
                } else if s == op_in {
                    " [IN]"
                } else if s == op_out {
                    " [OUT]"
                } else {
                    ""
                };
                let _ = write!(out, "\n  #{s}(L{l}){tag}: {label}");
            }
        }
        out
    }

    pub(super) fn format_exec_order(
        list_in: u32,
        list_out: u32,
        last_done: u64,
        next_exec: u64,
        execs: &[(u64, u64, u32, String)],
    ) -> String {
        let mut out = format!("; exec_fence={last_done}/{}", next_exec.saturating_sub(1));
        if execs.is_empty() || next_exec <= 1 {
            return out;
        }
        let mask = execs.len() - 1;
        let newest = next_exec - 1;
        let oldest = newest.saturating_sub((execs.len() as u64).saturating_sub(1)).max(1);
        let lookup = |seq: u64| -> Option<&(u64, u64, u32, String)> {
            if seq == 0 {
                return None;
            }
            let slot = &execs[(seq as usize) & mask];
            (slot.0 == seq).then_some(slot)
        };
        // Find the newest execution entry matching `list_in` (or `list_out`), else fall back to `last_done`.
        let mut anchor = None;
        if list_in != 0 {
            let mut seq = newest;
            loop {
                if let Some(entry) = lookup(seq)
                    && entry.2 == list_in
                {
                    anchor = Some(seq);
                    break;
                }
                if seq <= oldest {
                    break;
                }
                seq -= 1;
            }
        }
        let center = anchor.unwrap_or_else(|| last_done.clamp(oldest, newest));
        let from = center.saturating_sub(6).max(oldest);
        let to = center.saturating_add(16).min(newest);
        out.push_str("; exec_order:");
        for seq in from..=to {
            if let Some((_, sub, lseq, tag)) = lookup(seq) {
                let lseq = *lseq;
                let mark = if seq == last_done && lseq == list_in && list_in != 0 {
                    " [DONE,IN]"
                } else if lseq == list_in && list_in != 0 {
                    " [IN]"
                } else if lseq == list_out && list_out != 0 {
                    " [OUT]"
                } else if seq == last_done {
                    " [DONE]"
                } else {
                    ""
                };
                let _ = write!(out, "\n  E{seq} S{sub} L{lseq}{mark}: {tag}");
            }
        }
        out
    }

    pub(super) fn format_stages(now_us: u64, next_stage: u64, stages: &[StageEntry]) -> String {
        if stages.is_empty() || next_stage <= 1 {
            return String::new();
        }
        let mask = stages.len() - 1;
        let newest = next_stage - 1;
        let max_show = stages.len().min(64) as u64;
        let oldest = newest.saturating_sub(max_show.saturating_sub(1)).max(1);
        let mut out = String::from("; stage_trace:");
        for seq in oldest..=newest {
            let slot = &stages[(seq as usize) & mask];
            if slot.seq != seq {
                continue;
            }
            let delta = now_us.saturating_sub(slot.us);
            let status = if slot.ok { "OK" } else { "REMOVED" };
            if slot.detail.is_empty() {
                let _ = write!(out, "\n  -{delta}us [tid={}] {} {}", slot.tid, slot.stage, status);
            } else {
                let _ = write!(out, "\n  -{delta}us [tid={}] {} ({}) {}", slot.tid, slot.stage, slot.detail, status);
            }
        }
        out
    }

    pub(super) fn report() -> String {
        if !super::wbi_trace_on() {
            return String::new();
        }
        let Some(t) = TRACKER.get().and_then(|o| o.as_ref()) else {
            return String::new();
        };
        sample_completed_exec(t);
        // SAFETY: `t.ptr` points into the 256-byte persistently mapped readback buffer.
        let (op_in, op_out, list_in, list_out, copy_markers) = unsafe {
            let mut cm = [(0u32, 0u32); COPY_CHANNELS];
            for (ch, slot) in cm.iter_mut().enumerate() {
                let base = 4 + ch * 2;
                *slot = (t.ptr.add(base).read_volatile(), t.ptr.add(base + 1).read_volatile());
            }
            (
                t.ptr.read_volatile(),
                t.ptr.add(1).read_volatile(),
                t.ptr.add(2).read_volatile(),
                t.ptr.add(3).read_volatile(),
                cm,
            )
        };
        let copy_state: [(u32, u32, u32, String); COPY_CHANNELS] = std::array::from_fn(|ch| {
            let (last_seq, label) = t.copy_labels[ch].lock().unwrap_or_else(|e| e.into_inner()).clone();
            (copy_markers[ch].0, copy_markers[ch].1, last_seq, label)
        });
        let ops = t.ops.lock().unwrap_or_else(|e| e.into_inner());
        let lists = t.lists.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = format_report(op_in, op_out, list_in, list_out, &ops, &lists, &copy_state);
        let last_done = t.last_completed_exec.load(Ordering::Relaxed);
        let next_exec = t.next_exec.load(Ordering::Relaxed);
        let execs = t.execs.lock().unwrap_or_else(|e| e.into_inner());
        text.push_str(&format_exec_order(list_in, list_out, last_done, next_exec, &execs));
        drop(execs);
        let now_us = super::now_us();
        let next_stage = t.next_stage.load(Ordering::Relaxed);
        let stages = t.stages.lock().unwrap_or_else(|e| e.into_inner());
        text.push_str(&format_stages(now_us, next_stage, &stages));
        text
    }

    #[cfg(test)]
    pub(super) fn test_ring_sizes() -> (usize, usize) {
        (OP_RING, LIST_RING)
    }
}

/// Records a `CopyBufferRegion` start breadcrumb for `COPY`-queue channel `ch`
/// (`0=relay_copy`, `1=tex_ahead_0`, `2=tex_ahead_1`, `3=upq_copy`).
#[cfg(feature = "diagnostics")]
pub(crate) fn wbi_copy_begin(
    ch: usize,
    list: &ID3D12GraphicsCommandList,
    label: impl FnOnce() -> String,
) -> u32 {
    wbi::copy_begin(ch, list, label)
}

/// Records a `CopyBufferRegion` completion breadcrumb matching [`wbi_copy_begin`].
#[cfg(feature = "diagnostics")]
pub(crate) fn wbi_copy_end(ch: usize, list: &ID3D12GraphicsCommandList, seq: u32) {
    wbi::copy_end(ch, list, seq);
}

/// Checks `GetDeviceRemovedReason()` on the host device whenever
/// `VICTORY_WBI_TRACE=1` from external modules (such as `hwrt::InitQueue`).
#[cfg(feature = "diagnostics")]
pub(crate) fn wbi_check_host_removed(stage: &'static str) {
    if let Some(h) = made_host() {
        wbi::check_removed(&h.device, stage);
    }
}

/// Lightweight cross-thread `GetDeviceRemovedReason()` probe recorded into
/// `STAGE_RING` (without touching `EXEC_RING`) from external modules with a
/// lazily formatted detail string.
#[cfg(feature = "diagnostics")]
pub(crate) fn wbi_probe_host_detail(stage: &'static str, detail: impl FnOnce() -> String) {
    if let Some(h) = made_host() {
        wbi::probe_detail(&h.device, stage, detail);
    }
}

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

// Indirect budgets packed: memory stack by skornuta (skornuta/victory-memory-stack 57fb136,
// GPL-3.0), patch 23.

/// Whether host lists' indirect-work budgets in memory the CPU maps share
/// buffers (`VICTORY_BUDGET_PACK=1`; off by default). Those words are 256
/// bytes, and each list made a shared buffer of its own for them: a
/// committed buffer takes 64 KiB, and 602 of them held 37 MB in the first
/// area upstream. With the switch a list's mapped budget is a 256-byte slot
/// of a 64 KiB buffer of [`BUDGET_SLABS`], zeroed when taken, given back
/// behind the submissions running when its list goes ([`retire`]).
///
/// Only the mapped words are packed. Shaders reach them through their
/// address (a root view: no barrier names the buffer), and with the card's
/// copy ([`card_budget`], on by default) the list only copies its notes
/// into them at its end, with the buffer promoted from common as every
/// buffer is, never moved between states by a barrier of ours. The card's
/// copy is moved between states by the list's own barriers, so it stays a
/// buffer of its own: other lists sharing it would see those barriers.
fn budget_pack() -> bool {
    crate::prod_default!("VICTORY_BUDGET_PACK")
}

/// The bytes of one budget, and of one buffer of [`BUDGET_SLABS`].
const BUDGET_SLOT: u64 = 256;
const BUDGET_SLAB: u64 = 64 << 10;

/// The packed budgets' buffers (buffer, mapping), and the free slots
/// (buffer by its place, offset), taken from the end.
#[allow(clippy::type_complexity)]
static BUDGET_SLABS: Mutex<(Vec<(ID3D12Resource, usize)>, Vec<(usize, u64)>)> = Mutex::new((Vec::new(), Vec::new()));

/// A host list's indirect-work budget in memory the CPU maps: a buffer of
/// its own (as without [`budget_pack`]), or a slot of a shared one.
enum Budget {
    Own(ID3D12Resource, usize),
    Packed(BudgetSlot),
}

/// A slot of [`BUDGET_SLABS`]: its buffer (held, for the copy of the
/// card's notes into it), where in it, and the slot's mapped address. Given
/// back when dropped, behind the submissions running then.
struct BudgetSlot {
    buffer: ID3D12Resource,
    slab: usize,
    offset: u64,
    data: usize,
}

/// Gives a slot back when dropped ([`retire`] drops it once the
/// submissions running at its list's end have finished).
struct BudgetFree(usize, u64);

impl Drop for BudgetFree {
    fn drop(&mut self) {
        BUDGET_SLABS.lock().unwrap_or_else(|e| e.into_inner()).1.push((self.0, self.1));
    }
}

impl Drop for BudgetSlot {
    fn drop(&mut self) {
        retire(BudgetFree(self.slab, self.offset));
    }
}

impl Budget {
    fn new() -> Option<Budget> {
        if !budget_pack() {
            let (b, d) = host()?.shared_buffer(BUDGET_SLOT)?;
            return Some(Budget::Own(b, d as usize));
        }
        let mut slabs = BUDGET_SLABS.lock().unwrap_or_else(|e| e.into_inner());
        if slabs.1.is_empty() {
            let (buffer, data) = host()?.shared_buffer(BUDGET_SLAB)?;
            name(&buffer, || "indirect budgets".into());
            let at = slabs.0.len();
            slabs.0.push((buffer, data as usize));
            // Taken from the end: the buffer's first slot first.
            slabs.1.extend((0..BUDGET_SLAB / BUDGET_SLOT).rev().map(|k| (at, k * BUDGET_SLOT)));
        }
        let (slab, offset) = slabs.1.pop()?;
        let (buffer, data) = &slabs.0[slab];
        let (buffer, data) = (buffer.clone(), data + offset as usize);
        drop(slabs);
        // A slot given back holds its last list's words: zeroed, as a new
        // buffer is.
        // SAFETY: the slot's 256 mapped bytes, ours alone now (its last
        // list's submissions have run).
        unsafe { std::ptr::write_bytes(data as *mut u8, 0, BUDGET_SLOT as usize) };
        Some(Budget::Packed(BudgetSlot { buffer, slab, offset, data }))
    }

    /// The mapped address of the budget's first word.
    fn data(&self) -> usize {
        match self {
            Budget::Own(_, data) => *data,
            Budget::Packed(slot) => slot.data,
        }
    }

    /// The buffer that holds the budget, and where in it.
    fn place(&self) -> (&ID3D12Resource, u64) {
        match self {
            Budget::Own(buffer, _) => (buffer, 0),
            Budget::Packed(slot) => (&slot.buffer, slot.offset),
        }
    }
}

/// What a list leaves out when it closes (`VICTORY_CLOSE_LEAN`): `notes` 1,
/// the copy of the clamp's notes out of the card's budget and the barriers
/// around it (the notes only feed the log: largest mesh group count,
/// records refused); any other value but `0`, 2, also the moves of the
/// list's indirect scratch buffers back to common. Each of these buffers
/// is the list's own and decays to common when the submission finishes,
/// as every buffer does, so the next recording finds it there anyway.
fn close_lean() -> u8 {
    static LEAN: OnceLock<u8> = OnceLock::new();
    *LEAN.get_or_init(|| match std::env::var("VICTORY_CLOSE_LEAN").as_deref() {
        Ok("0") => 0,
        Ok("notes") => 1,
        Err(_) if cfg!(test) => 0,
        _ => 2,
    })
}

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands and every command's time summed by
/// pipeline (`VICTORY_GPU_TIMING`, diagnostics builds).
#[cfg(feature = "diagnostics")]
fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING"))
}

/// Whether every noted command is timed on the card with the submissions
/// left as they are, summed by pipeline for the five-second report
/// (`VICTORY_GPU_TIMES`, diagnostics builds). `VICTORY_GPU_TIMING` reads
/// about ten times the real frame, as the card stands between its lists.
#[cfg(feature = "diagnostics")]
fn gpu_times() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMES"))
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on), or for
/// the frame recorder (`VICTORY_RECORD`).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::book::on()
        && let Ok(resource) = object.cast::<ID3D12Resource>()
    {
        let text = text();
        crate::book::made(&resource, || text.clone());
        return name_it(object, || text);
    }
    name_it(object, text);
}

fn name_it(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_any()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_any()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
struct Counted {
    /// Not reset since it was made.
    fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of scratch/upload memory for lists: the buffer, its mapping, its
/// cached GPU virtual address, and whether it uses CPU write-back (`L0`) memory.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
    gpu: u64,
    wb: bool,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Scratch chunks handed out front to back: the chunks (each with its
/// bytes), the one in use, the bytes used in it, and whether the chunks lie
/// in [`Host::shared_buffer`] memory instead of upload memory.
#[derive(Default)]
struct Scratch {
    chunks: Vec<(Chunk, u64)>,
    current: usize,
    used: u64,
    shared: bool,
}

impl Scratch {
    fn shared() -> Self {
        Scratch {
            chunks: Vec::new(),
            current: 0,
            used: 0,
            shared: true,
        }
    }
}

// SAFETY: the chunk pointers are persistent mappings of D3D12 buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks_to(std::mem::take(&mut self.chunks), self.shared);
    }
}

const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk when the chunks are shared ([`scratch_pool`]): most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
const SCRATCH_FIRST: u64 = 256 << 10;
/// The most bytes of chunks kept while no list holds them.
const SPARE_MOST: u64 = 128 << 20;
/// The few bytes of chunks kept even when the PC's memory is short
/// ([`spare_trim_to`]).
const SPARE_FLOOR: u64 = 16 << 20;
/// The same when host RAM is not limited.
const SPARE_KEPT: u64 = 1 << 30;

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
struct Spare<T> {
    kept: Vec<(T, u64)>,
    bytes: u64,
    /// The fewest bytes kept since the last [`Spare::trim`]: kept all that
    /// while and never asked for (memory stack by skornuta,
    /// skornuta/victory-memory-stack 57fb136, GPL-3.0).
    low: u64,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0, low: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    fn take(&mut self, size: u64) -> Option<T> {
        self.take_if(size, |_| true)
    }

    /// A kept thing of `size` bytes matching `pred`, the one given last.
    fn take_if(&mut self, size: u64, pred: impl Fn(&T) -> bool) -> Option<T> {
        let at = self.kept.iter().rposition(|(t, s)| *s == size && pred(t))?;
        self.bytes -= size;
        self.low = self.low.min(self.bytes);
        Some(self.kept.remove(at).0)
    }

    /// With [`allocator_trim`]: takes out the oldest things kept, up to the
    /// fewest bytes kept since the last trim (none of those was asked for in
    /// all that time), to be freed. The first trim knows no window yet and
    /// takes nothing.
    fn trim(&mut self) -> Vec<(T, u64)> {
        self.trim_above(0)
    }

    /// As [`Spare::trim`], keeping at least `floor` bytes warm.
    fn trim_above(&mut self, floor: u64) -> Vec<(T, u64)> {
        let mut out = Vec::new();
        let mut left = self.low.saturating_sub(floor);
        while let Some(at) = self.kept.iter().position(|(_, s)| *s <= left) {
            let (thing, size) = self.kept.remove(at);
            left -= size;
            self.bytes -= size;
            out.push((thing, size));
        }
        self.low = self.bytes;
        out
    }

    /// Release the oldest prefix down to the pressure limit. Preserve the
    /// most recently returned chunks and their order for exact-size reuse.
    fn trim_to(&mut self, most: u64) -> Vec<(T, u64)> {
        if self.bytes <= most { return Vec::new(); }
        if most == 0 {
            self.bytes = 0;
            self.low = 0;
            return std::mem::take(&mut self.kept);
        }
        let mut count = 0;
        for (_, size) in &self.kept {
            self.bytes -= size;
            count += 1;
            if self.bytes <= most { break; }
        }
        self.low = self.low.min(self.bytes);
        self.kept.drain(..count).collect()
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }
}

/// Whether [`HostList::fill_scratch`] uses shared memory so [`card_steps`]
/// can fill root constant buffers on the card (`VICTORY_SCRATCH_SHARED=0`:
/// upload memory, as before).
fn scratch_shared() -> bool {
    crate::toggled!("VICTORY_SCRATCH_SHARED")
}

/// Scratch chunks no list holds: upload memory, then shared memory.
static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());
static SPARE_SHARED: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// Whether pooled [`HostList`] scratch chunks (`<= SCRATCH_CHUNK`) use CPU
/// write-back (`L0`) memory: on by default on discrete NVIDIA adapters, or set
/// via `VICTORY_SCRATCH_WB=1`/`0`.
fn scratch_wb(host: &Host) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_SCRATCH_WB") {
        Some(v) if v == "0" => false,
        Some(_) => true,
        None => host.discrete_nvidia(),
    })
}

/// Picks a kept chunk of `size` bytes from `spare`: write-combined callers
/// (`wb == false`) only take write-combined chunks; write-back callers prefer
/// write-back chunks and reuse write-combined fallback chunks when none exist.
#[allow(dead_code)]
fn take_spare_wb<T>(spare: &mut Spare<T>, size: u64, wb: bool, is_wb: impl Fn(&T) -> bool) -> Option<T> {
    spare
        .take_if(size, |t| is_wb(t) == wb)
        .or_else(|| wb.then(|| spare.take(size)).flatten())
}

/// A scratch chunk of `size` bytes or more: one kept ([`SPARE`]) or a new
/// one; and its size. `wb` requests CPU write-back (`L0`) memory for hot
/// pooled scratch chunks; streaming callers (`plane_upload`) pass `false` so
/// they stay write-combined and never swap with write-back scratch chunks.
///
/// A small first chunk ([`SCRATCH_FIRST`]) asked for while none of them is
/// kept is a kept 4 MiB one of the same memory. Without that, on an RTX 5080
/// (Jason's balcony, Series S) the spares sat at their bound the whole time,
/// all of them 4 MiB ones, while some 35 small first chunks a frame were made
/// new and as many came back past the bound and were freed (about 1 ms each,
/// a committed upload buffer).
fn take_chunk(host: &Host, size: u64, wb: bool) -> Option<(Chunk, u64)> {
    take_chunk_kind(host, size, wb, false)
}

/// [`take_chunk`], from the shared-memory pool ([`SPARE_SHARED`]) with `shared`.
fn take_chunk_kind(host: &Host, size: u64, wb: bool, shared: bool) -> Option<(Chunk, u64)> {
    let pool = if shared { &SPARE_SHARED } else { &SPARE };
    {
        let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
        // A write-back chunk asked for and none kept: a write-combined one
        // serves (`take_spare_wb`).
        if let Some((chunk, size)) = take_kept(&mut spare, size, true, |c| shared || c.wb == wb)
            .or_else(|| (wb && !shared).then(|| take_kept(&mut spare, size, true, |_| true)).flatten())
        {
            ALIVE[3].fetch_sub(1, Ordering::Relaxed);
            ALIVE[4].fetch_sub(size, Ordering::Relaxed);
            ALIVE[5].fetch_add(1, Ordering::Relaxed);
            return Some((chunk, size));
        }
    }
    let (buffer, data, actual_wb) = if shared {
        let (b, d) = host.shared_buffer(size)?;
        (b, d, false)
    } else {
        host.upload_buffer_maybe_wb(size, wb)?
    };
    name(&buffer, || if shared { "list shared scratch" } else { "list scratch" }.into());
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    let chunk = Chunk {
        buffer,
        data: data as usize,
        gpu,
        wb: actual_wb,
    };
    Some((chunk, size))
}

/// A kept chunk matching `fits` for a list that asks for `size` bytes, and
/// its size: one of that size, else, for a small first chunk with `any`, a
/// kept 4 MiB one.
fn take_kept<T>(spare: &mut Spare<T>, size: u64, any: bool, fits: impl Fn(&T) -> bool) -> Option<(T, u64)> {
    spare.take_if(size, &fits).map(|c| (c, size)).or_else(|| {
        (any && size == SCRATCH_FIRST)
            .then(|| spare.take_if(SCRATCH_CHUNK, &fits).map(|c| (c, SCRATCH_CHUNK)))
            .flatten()
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_MOST`].
fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    give_chunks_to(chunks, false);
}

fn give_chunks_to(chunks: Vec<(Chunk, u64)>, shared: bool) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let pool = if shared { &SPARE_SHARED } else { &SPARE };
        let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
        let limit = if !crate::residency::limited_host_ram() {
            SPARE_KEPT
        } else {
            SPARE_MOST
        };
        for (chunk, size) in chunks {
            let other = ALIVE[4].load(Ordering::Relaxed).saturating_sub(spare.bytes);
            match spare.give(chunk, size, limit.saturating_sub(other)) {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // With `VICTORY_ALLOCATOR_TRIM=1`, every ten seconds: the chunks kept all
    // that while and never taken go too (memory stack by skornuta,
    // skornuta/victory-memory-stack 57fb136, GPL-3.0). No list holds them.
    if allocator_trim().is_some() {
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000 && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            for pool in [&SPARE, &SPARE_SHARED] {
                let trimmed = pool.lock().unwrap_or_else(|e| e.into_inner()).trim();
                for (chunk, size) in trimmed {
                    ALIVE[3].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[4].fetch_sub(size, Ordering::Relaxed);
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    SPARE_TRIMMED.fetch_add(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// [`give_chunks`] for a list whose submission has landed but which is reset only after the
/// bury lag ([`HostList::release_scratch`]): the chunks the spare pool takes go there, and
/// the others are handed back, to be freed at that reset as before (nothing is freed earlier
/// than it was).
fn spare_what_fits(chunks: Vec<(Chunk, u64)>) -> Vec<(Chunk, u64)> {
    let mut kept = Vec::new();
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    let limit = if !crate::residency::limited_host_ram() {
        SPARE_KEPT
    } else {
        SPARE_MOST
    };
    for (chunk, size) in chunks {
        match spare.give(chunk, size, limit) {
            None => {
                ALIVE[3].fetch_add(1, Ordering::Relaxed);
                ALIVE[4].fetch_add(size, Ordering::Relaxed);
            }
            Some(chunk) => kept.push((chunk, size)),
        }
    }
    kept
}

/// Bytes of spare scratch chunks freed by the trim ([`allocator_trim`])
/// since the start.
pub(crate) static SPARE_TRIMMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Copy sources of [`HostList::upload`] no list holds: upload buffers,
/// then shared buffers, by size class.
static UPLOAD_SPARE: [Mutex<Spare<Chunk>>; 2] = [const { Mutex::new(Spare::new()) }; 2];

/// The most bytes [`UPLOAD_SPARE`] keeps of each kind
/// (`VICTORY_UPLOAD_POOL_MB`, 1024, 128 on a small host; 0: no pool, a
/// buffer per copy as before). Every copy a list recorded made a buffer of
/// its own and waited for it to be resident: 19,324 shared buffers and 9.3 s
/// of waits in a 5-minute session (RTX 4090). Two kinds of it sit in L0:
/// with under 24 GiB of RAM they add up past the 8 GiB Windows gives the
/// card (issue #1520).
fn upload_pool_most() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        crate::residency::scaled_default(
            std::env::var("VICTORY_UPLOAD_POOL_MB").ok().and_then(|v| v.trim().parse().ok()),
            128,
            1024,
        )
    }) << 20
}

fn take_upload(shared: bool, class: u64) -> Option<Chunk> {
    UPLOAD_SPARE[usize::from(shared)].lock().unwrap_or_else(|e| e.into_inner()).take_if(class, |c| !c.wb)
}

/// The copy sources of a list whose submissions have run.
fn give_uploads(pooled: Vec<(Chunk, u64, bool)>) {
    if pooled.is_empty() {
        return;
    }
    let most = upload_pool_most();
    let mut freed = Vec::new();
    for (chunk, class, shared) in pooled {
        if let Some(chunk) = UPLOAD_SPARE[usize::from(shared)].lock().unwrap_or_else(|e| e.into_inner()).give(chunk, class, most) {
            freed.push(chunk);
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// Under memory pressure: the kept copy sources down to [`SPARE_MOST`] of
/// each kind, the ones given last kept, while plenty of the PC's memory is
/// free ([`keeps_under_pressure`]); else down to a hot floor, all of them
/// gone only when commit is critical ([`spare_trim_to`]).
fn trim_spare_uploads() {
    let most = spare_trim_to(keeps_under_pressure(), crate::residency::critical_commit());
    for spare in &UPLOAD_SPARE {
        let freed = spare.lock().unwrap_or_else(|e| e.into_inner()).trim_to(most);
        drop(freed); // Release D3D12 objects outside the lock.
    }
}

/// The bytes spares of copy sources are trimmed to. With plenty of the PC's
/// memory free ([`keeps_under_pressure`]) the usual [`SPARE_MOST`]; with
/// memory short a hot floor, all gone only when commit is critical: on a
/// 16 GB PC the host's memory pressure never clears (recovering needs 5 GiB
/// free), and wiping the spares whole at 1 Hz made each second's first
/// copies wait for fresh allocations (#1520). Every input is a parameter,
/// so a test can replay it.
fn spare_trim_to(keeps: bool, critical: bool) -> u64 {
    if keeps {
        SPARE_MOST
    } else if critical {
        0
    } else {
        SPARE_FLOOR
    }
}

/// Whether spares are kept, down to [`SPARE_MOST`], under memory pressure:
/// with 8 GiB or more of the PC's memory free. The pressure is then the
/// commit limit's, not the memory's: with 64 GB and a system-managed page
/// file the commit headroom stays under 4 GiB while the title runs, with
/// 20 GB of memory free, and the spares freed every second were made again
/// at once (RTX 4090: 12,925 chunks, 13.5 GB and 7.7 s of waits in a
/// 5-minute session). With memory short they all go, as before: on a
/// 16 GB PC keeping them cost some 40 ms a frame of waits for flights
/// (PR #57).
fn keeps_under_pressure() -> bool {
    crate::residency::physical_free() >= 8 << 30
}

/// [`trim_spare_chunks`] for a hard flush (F7).
pub(crate) fn drop_spare_chunks() {
    trim_spare_chunks();
}

/// Drops spare scratch chunks kept idle when host memory is pressured (down
/// to [`spare_trim_to`]'s line, over both pools).
/// Returns the bytes freed; zero if the pools were already empty.
pub fn trim_spare_chunks() -> u64 {
    uav_pool::trim_uav_spare_pressure();
    let mut left = spare_trim_to(keeps_under_pressure(), crate::residency::critical_commit());
    let mut freed: Vec<(Chunk, u64)> = Vec::new();
    for pool in [&SPARE, &SPARE_SHARED] {
        let mut spare = pool.lock().unwrap_or_else(|e| e.into_inner());
        if left == 0 {
            spare.bytes = 0;
            spare.low = 0;
            freed.append(&mut spare.kept);
        } else {
            // The chunks given last are kept.
            while spare.bytes > left && !spare.kept.is_empty() {
                let (chunk, size) = spare.kept.remove(0);
                spare.bytes -= size;
                freed.push((chunk, size));
            }
            spare.low = spare.low.min(spare.bytes);
            left = left.saturating_sub(spare.bytes);
        }
    }
    if freed.is_empty() {
        return 0;
    }
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    drop(freed);
    bytes
}

/// Every spare no list holds, at once: the scratch chunks and the pooled copy sources
/// ([`UPLOAD_SPARE`]), whatever [`keeps_under_pressure`] would keep. For an upload buffer
/// refused for want of memory ([`Host::upload_buffer`]): those spares are upload and shared
/// buffers in the same budget, the PC's memory the card may use, which can run out while the
/// PC still has memory free. The bytes freed.
fn free_all_spares() -> u64 {
    let chunks: Vec<(Chunk, u64)> = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.bytes = 0;
        spare.low = 0;
        std::mem::take(&mut spare.kept)
    };
    let count = chunks.len() as u64;
    let mut bytes: u64 = chunks.iter().map(|(_, s)| *s).sum();
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    let mut uploads = Vec::new();
    for spare in &UPLOAD_SPARE {
        let mut spare = spare.lock().unwrap_or_else(|e| e.into_inner());
        bytes += spare.bytes;
        spare.bytes = 0;
        spare.low = 0;
        uploads.extend(std::mem::take(&mut spare.kept));
    }
    // Freed outside the locks.
    drop(chunks);
    drop(uploads);
    bytes
}

/// What `make` gives, and when it failed for want of memory (`E_OUTOFMEMORY`)
/// what it gives once more after `free` gave memory back; with the bytes
/// `free` gave back (0: not asked again).
fn make_or_free_and_retry<T>(
    make: impl Fn() -> windows::core::Result<T>,
    free: impl FnOnce() -> u64,
) -> (windows::core::Result<T>, u64) {
    match make() {
        Err(e) if e.code() == windows::Win32::Foundation::E_OUTOFMEMORY => match free() {
            0 => (Err(e), 0),
            freed => (make(), freed),
        },
        made => (made, 0),
    }
}

/// Upload buffers made on the second try ([`make_or_free_and_retry`]).
static UPLOAD_RETRIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct CardShared {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// Batched piece-table variant ([`CARD_COMPARE_BATCH`]): collapses many
    /// scattered spans of one copy into a single dispatch.
    batch_root: ID3D12RootSignature,
    batch_pso: ID3D12PipelineState,
    /// 12-slot multi-buffer SM 6.0 variant ([`CARD_COMPARE_MULTI_SM6`]):
    /// collapses up to 12 distinct `(shadow, before)` buffers into a single
    /// compute dispatch so small per-shadow dispatches run in parallel across
    /// all GPU SMs instead of draining serially.
    multi: Option<(ID3D12RootSignature, ID3D12PipelineState)>,
    /// Persistent upload ring of `[piece, out_at_bytes]` job entries read by
    /// [`CARD_COMPARE_BATCH`] for `card_sync` (buffer, mapping, bytes). A plan
    /// writes only the entries it took ([`take_card_jobs`]).
    jobs: (ID3D12Resource, usize, u64),
    /// Dedicated upload ring of `[piece, out_at_bytes]` job entries for
    /// `card_check`, allowing `victory-check` to record post-submission compare
    /// lists in parallel with `send::take` and `card_sync`.
    check_jobs: (ID3D12Resource, usize, u64),
    /// One dword per piece compared, odd where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    differs: (ID3D12Resource, usize, u64),
    /// Device-local VRAM buffer written by `CARD_COMPARE` and copied to
    /// `differs` in one coalesced DMA transfer (no scattered 4B PCIe writes).
    differs_vram: ID3D12Resource,
}

// SAFETY: D3D12 objects (free-threaded) and persistent readback mapping,
// published once via `OnceLock` and read-only afterward.
unsafe impl Send for CardShared {}
unsafe impl Sync for CardShared {}

static CARD_SHARED: OnceLock<CardShared> = OnceLock::new();

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    fetch: Prelude,
    /// Entries of [`CardShared::jobs`] taken by plans still in flight
    /// ([`take_card_jobs`]).
    jobs_taken: u32,
    /// Entries of [`CardShared::check_jobs`] taken by plans still in flight.
    check_jobs_taken: u32,
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    fetched: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    fetched_large_at: u64,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    out: u32,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, guarded by
// `CARD_WORK`.
unsafe impl Send for CardWork {}

static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

/// Takes `n` entries of [`CardShared::jobs`] for the plan being made, or
/// `None` when fewer are left. The first a plan takes counts it as out
/// (`counted`, which the plan's compare then does not count again), so
/// that `Host::card_done` of another plan does not start the entries again
/// under it: the lock is not held while a plan records its lists.
fn take_card_jobs(n: u32, cap: u32, counted: &mut bool) -> Option<u32> {
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let work = work.as_mut()?;
    if n > cap.saturating_sub(work.jobs_taken) {
        return None;
    }
    if !*counted {
        work.out += 1;
        *counted = true;
    }
    let first = work.jobs_taken;
    work.jobs_taken += n;
    Some(first)
}

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, one group per 64 KiB piece (cut at multiples of
/// 64 KiB of title memory, as `Shadow::card_piece` cuts them): `differs`
/// gets a dword per piece, odd where a byte differs. The offsets are widened
/// to 16 bytes; buffers are multiples of 64 KiB, and a piece flagged for a
/// byte just outside the range costs a fetch that finds nothing.
///
/// A piece's 64 threads walk it side by side, each every 64th 16 bytes, and
/// one of them hashes their 64 hashes: 64 steps after one another. One thread
/// walked the piece before, 4,096 steps; the passes took 24.8 ms of a frame's
/// 82 on the card (capture replay1, 405 of them), most of it waiting for
/// those steps.
pub(crate) const CARD_COMPARE: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1)"
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint compare;  // 0: the hashes are stored; else compared with those stored (2: and then stored)
};
ByteAddressBuffer now : register(t0);
// 16 bytes per piece of the copy: the hash of its bytes when they were
// last sent up (or hashed whole, the first time).
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[256];
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    // Eight loads at once across 256 threads (32 KiB per step -> 2 iterations per 64 KiB piece).
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (thread < s) {
            uint4 o = parts[thread + s];
            h = (h ^ o) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            h = h.yzwx ^ (h >> 15);
            parts[thread] = h;
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        // The flag, and above it 31 bits of the hash (`torn`).
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at + id.x * 4u, (folded << 1u) | (changed ? 1u : 0u));
        // With the copy-back on its own thread: the next compare of the
        // piece finds what is written from here on; skip rewriting unchanged
        // hashes (>95% of pieces) to cut VRAM write traffic.
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// The hash [`CARD_COMPARE`] gives of a piece with its flag.
#[cfg(test)]
pub(crate) fn piece_hash(bytes: &[u8]) -> u32 {
    torn::hash(bytes)
}

/// One pass of [`CARD_COMPARE`] over a span's pieces, into `differs` from
/// dword `at` on (`mode` as the shader's `compare`): a group per piece, in
/// parts a dispatch can hold.
///
/// # Safety
/// The list is open with the compare's root signature, pipeline and buffers
/// set, and the pieces lie in the buffer.
unsafe fn card_pass(list: &ID3D12GraphicsCommandList, span: &crate::shadow::CardSpan, size: u32, at: u32, mode: u32) {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0;
    while done < span.pieces {
        let n = (span.pieces - done).min(MOST);
        let constants = [span.first + done, span.skew, size, n, (at + done) * 4, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
    }
}

/// Batched piece-table variant of [`CARD_COMPARE`]: instead of one `Dispatch`
/// per contiguous piece span, one dispatch processes an arbitrary list of
/// `(piece, out_at_bytes)` jobs for a `(copy, hashes, mode)` group. Produces
/// bit-identical hashes and `differs` dwords to [`CARD_COMPARE`].
pub(crate) const CARD_COMPARE_BATCH: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Batch : register(b0) {
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint job_base; // byte offset of the first uint2(piece, out_at_bytes) job in `jobs`
    uint compare;  // 0: store hashes; 1: compare; 2: compare and store
};
ByteAddressBuffer now : register(t0);
ByteAddressBuffer jobs : register(t1);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[256];
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 job = jobs.Load2(job_base + id.x * 8u);
    uint piece = job.x;
    uint out_at = job.y;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (thread < s) {
            uint4 o = parts[thread + s];
            h = (h ^ o) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            h = h.yzwx ^ (h >> 15);
            parts[thread] = h;
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at, (folded << 1u) | (changed ? 1u : 0u));
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// SM 6.0 wave-shuffle variant of [`CARD_COMPARE`]: halves `groupshared` from
/// 4 KiB to 2 KiB (`parts[128]`) and cuts threadgroup barriers from 9 to 3 by
/// reducing the final 32 lanes inside Wave 0 via register-only `WaveReadLaneAt`
/// (`WaveGetLaneCount() >= 32`, falling back to `parts` on narrower waves).
/// Produces bit-identical hashes and `differs` dwords to [`CARD_COMPARE`] and
/// [`torn::hash`].
pub(crate) const CARD_COMPARE_SM6: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1)"
cbuffer Span : register(b0) {
    uint first;
    uint skew;
    uint size;
    uint pieces;
    uint out_at;
    uint compare;
};
ByteAddressBuffer now : register(t0);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[128];
static const uint4 K_MUL = uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
uint4 mix_hash(uint4 h, uint4 v) {
    h = (h ^ v) * K_MUL;
    return h.yzwx ^ (h >> 15);
}
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = mix_hash(h, v0);
        h = mix_hash(h, v1);
        h = mix_hash(h, v2);
        h = mix_hash(h, v3);
        h = mix_hash(h, v4);
        h = mix_hash(h, v5);
        h = mix_hash(h, v6);
        h = mix_hash(h, v7);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = mix_hash(h, now.Load4(at));
    }
    if (thread >= 128u) parts[thread - 128u] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread < 128u) {
        h = mix_hash(h, parts[thread]);
        if (thread >= 64u) parts[thread] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 64u) {
        h = mix_hash(h, parts[thread + 64u]);
        if (thread >= 32u) parts[thread - 32u] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 32u) {
        h = mix_hash(h, parts[thread]);
        if (WaveGetLaneCount() >= 32u) {
            [unroll]
            for (uint s = 16u; s > 0u; s >>= 1u) {
                uint4 o = WaveReadLaneAt(h, (thread + s) & 31u);
                h = mix_hash(h, o);
            }
        }
    }
    if (WaveGetLaneCount() < 32u) {
        GroupMemoryBarrierWithGroupSync();
        if (thread < 32u) parts[thread] = h;
        GroupMemoryBarrierWithGroupSync();
        [unroll]
        for (uint s = 16u; s > 0u; s >>= 1u) {
            if (thread < s) {
                h = mix_hash(h, parts[thread + s]);
                parts[thread] = h;
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at + id.x * 4u, (folded << 1u) | (changed ? 1u : 0u));
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// SM 6.0 wave-shuffle variant of [`CARD_COMPARE_BATCH`]: bit-identical to
/// [`CARD_COMPARE_BATCH`] and [`torn::hash`] with half the `groupshared` memory
/// and 3 barriers instead of 9.
pub(crate) const CARD_COMPARE_BATCH_SM6: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Batch : register(b0) {
    uint skew;
    uint size;
    uint job_base;
    uint compare;
};
ByteAddressBuffer now : register(t0);
ByteAddressBuffer jobs : register(t1);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[128];
static const uint4 K_MUL = uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
uint4 mix_hash(uint4 h, uint4 v) {
    h = (h ^ v) * K_MUL;
    return h.yzwx ^ (h >> 15);
}
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 job = jobs.Load2(job_base + id.x * 8u);
    uint piece = job.x;
    uint out_at = job.y;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = mix_hash(h, v0);
        h = mix_hash(h, v1);
        h = mix_hash(h, v2);
        h = mix_hash(h, v3);
        h = mix_hash(h, v4);
        h = mix_hash(h, v5);
        h = mix_hash(h, v6);
        h = mix_hash(h, v7);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = mix_hash(h, now.Load4(at));
    }
    if (thread >= 128u) parts[thread - 128u] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread < 128u) {
        h = mix_hash(h, parts[thread]);
        if (thread >= 64u) parts[thread] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 64u) {
        h = mix_hash(h, parts[thread + 64u]);
        if (thread >= 32u) parts[thread - 32u] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 32u) {
        h = mix_hash(h, parts[thread]);
        if (WaveGetLaneCount() >= 32u) {
            [unroll]
            for (uint s = 16u; s > 0u; s >>= 1u) {
                uint4 o = WaveReadLaneAt(h, (thread + s) & 31u);
                h = mix_hash(h, o);
            }
        }
    }
    if (WaveGetLaneCount() < 32u) {
        GroupMemoryBarrierWithGroupSync();
        if (thread < 32u) parts[thread] = h;
        GroupMemoryBarrierWithGroupSync();
        [unroll]
        for (uint s = 16u; s > 0u; s >>= 1u) {
            if (thread < s) {
                h = mix_hash(h, parts[thread + s]);
                parts[thread] = h;
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at, (folded << 1u) | (changed ? 1u : 0u));
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// Maximum distinct `(shadow, before)` buffer pairs dispatched in one
/// [`CARD_COMPARE_MULTI_SM6`] pass (1 root constant + 13 SRVs + 13 UAVs =
/// 53 / 64 root-signature dwords, zero descriptor heap needed).
pub(crate) const CARD_MULTI_SLOTS: usize = 12;

/// Whether multi-buffer 12-slot SM 6.0 card hashing/comparison is enabled
/// (`VICTORY_CARD_COMPARE_MULTI=0` disables; on by default).
fn card_compare_multi() -> bool {
    crate::toggled!("VICTORY_CARD_COMPARE_MULTI")
}

/// 12-slot multi-buffer SM 6.0 wave-shuffle variant of [`CARD_COMPARE_BATCH_SM6`]:
/// executes scattered 64 KiB piece hashes/compares across up to 12 distinct
/// `(now, hashes)` buffer pairs in a single `Dispatch`, eliminating GPU wave
/// drain stalls between tiny per-shadow dispatches while remaining bit-identical
/// to [`CARD_COMPARE`] and [`torn::hash`].
pub(crate) const CARD_COMPARE_MULTI_SM6: &str = r#"
#define RS "RootConstants(num32BitConstants=1, b0), SRV(t12), UAV(u12), SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), SRV(t5), SRV(t6), SRV(t7), SRV(t8), SRV(t9), SRV(t10), SRV(t11), UAV(u0), UAV(u1), UAV(u2), UAV(u3), UAV(u4), UAV(u5), UAV(u6), UAV(u7), UAV(u8), UAV(u9), UAV(u10), UAV(u11)"
cbuffer Multi : register(b0) {
    uint job_base;
};
ByteAddressBuffer jobs : register(t12);
RWByteAddressBuffer differs : register(u12);
ByteAddressBuffer now0 : register(t0);
ByteAddressBuffer now1 : register(t1);
ByteAddressBuffer now2 : register(t2);
ByteAddressBuffer now3 : register(t3);
ByteAddressBuffer now4 : register(t4);
ByteAddressBuffer now5 : register(t5);
ByteAddressBuffer now6 : register(t6);
ByteAddressBuffer now7 : register(t7);
ByteAddressBuffer now8 : register(t8);
ByteAddressBuffer now9 : register(t9);
ByteAddressBuffer now10 : register(t10);
ByteAddressBuffer now11 : register(t11);
RWByteAddressBuffer hashes0 : register(u0);
RWByteAddressBuffer hashes1 : register(u1);
RWByteAddressBuffer hashes2 : register(u2);
RWByteAddressBuffer hashes3 : register(u3);
RWByteAddressBuffer hashes4 : register(u4);
RWByteAddressBuffer hashes5 : register(u5);
RWByteAddressBuffer hashes6 : register(u6);
RWByteAddressBuffer hashes7 : register(u7);
RWByteAddressBuffer hashes8 : register(u8);
RWByteAddressBuffer hashes9 : register(u9);
RWByteAddressBuffer hashes10 : register(u10);
RWByteAddressBuffer hashes11 : register(u11);
groupshared uint4 parts[128];
static const uint4 K_MUL = uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
uint4 mix_hash(uint4 h, uint4 v) {
    h = (h ^ v) * K_MUL;
    return h.yzwx ^ (h >> 15);
}
#define LOAD_PIECE(NOW) \
    [loop] \
    for (; at + 28672u < hi; at += 32768u) { \
        uint4 v0 = NOW.Load4(at + 0u); \
        uint4 v1 = NOW.Load4(at + 4096u); \
        uint4 v2 = NOW.Load4(at + 8192u); \
        uint4 v3 = NOW.Load4(at + 12288u); \
        uint4 v4 = NOW.Load4(at + 16384u); \
        uint4 v5 = NOW.Load4(at + 20480u); \
        uint4 v6 = NOW.Load4(at + 24576u); \
        uint4 v7 = NOW.Load4(at + 28672u); \
        h = mix_hash(h, v0); \
        h = mix_hash(h, v1); \
        h = mix_hash(h, v2); \
        h = mix_hash(h, v3); \
        h = mix_hash(h, v4); \
        h = mix_hash(h, v5); \
        h = mix_hash(h, v6); \
        h = mix_hash(h, v7); \
    } \
    [loop] \
    for (; at < hi; at += 4096u) { \
        h = mix_hash(h, NOW.Load4(at)); \
    }
#define FINISH_PIECE(HASHES) \
    if (compare != 0u) { \
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u); \
        bool changed = any(h != HASHES.Load4(piece * 16u)); \
        differs.Store(out_at, (folded << 1u) | (changed ? 1u : 0u)); \
        if (compare == 2u && changed) HASHES.Store4(piece * 16u, h); \
    } else { \
        HASHES.Store4(piece * 16u, h); \
    }
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint4 job = jobs.Load4(job_base + id.x * 16u);
    uint piece = job.x;
    uint out_at = job.y;
    uint size = job.z;
    uint meta = job.w;
    uint slot = meta & 15u;
    uint compare = (meta >> 4u) & 3u;
    uint skew = meta >> 8u;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    switch (slot) {
        case 0u: { LOAD_PIECE(now0) } break;
        case 1u: { LOAD_PIECE(now1) } break;
        case 2u: { LOAD_PIECE(now2) } break;
        case 3u: { LOAD_PIECE(now3) } break;
        case 4u: { LOAD_PIECE(now4) } break;
        case 5u: { LOAD_PIECE(now5) } break;
        case 6u: { LOAD_PIECE(now6) } break;
        case 7u: { LOAD_PIECE(now7) } break;
        case 8u: { LOAD_PIECE(now8) } break;
        case 9u: { LOAD_PIECE(now9) } break;
        case 10u: { LOAD_PIECE(now10) } break;
        default: { LOAD_PIECE(now11) } break;
    }
    if (thread >= 128u) parts[thread - 128u] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread < 128u) {
        h = mix_hash(h, parts[thread]);
        if (thread >= 64u) parts[thread] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 64u) {
        h = mix_hash(h, parts[thread + 64u]);
        if (thread >= 32u) parts[thread - 32u] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 32u) {
        h = mix_hash(h, parts[thread]);
        if (WaveGetLaneCount() >= 32u) {
            [unroll]
            for (uint s = 16u; s > 0u; s >>= 1u) {
                uint4 o = WaveReadLaneAt(h, (thread + s) & 31u);
                h = mix_hash(h, o);
            }
        }
    }
    if (WaveGetLaneCount() < 32u) {
        GroupMemoryBarrierWithGroupSync();
        if (thread < 32u) parts[thread] = h;
        GroupMemoryBarrierWithGroupSync();
        [unroll]
        for (uint s = 16u; s > 0u; s >>= 1u) {
            if (thread < s) {
                h = mix_hash(h, parts[thread + s]);
                parts[thread] = h;
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }
    if (thread != 0u) return;
    switch (slot) {
        case 0u: { FINISH_PIECE(hashes0) } break;
        case 1u: { FINISH_PIECE(hashes1) } break;
        case 2u: { FINISH_PIECE(hashes2) } break;
        case 3u: { FINISH_PIECE(hashes3) } break;
        case 4u: { FINISH_PIECE(hashes4) } break;
        case 5u: { FINISH_PIECE(hashes5) } break;
        case 6u: { FINISH_PIECE(hashes6) } break;
        case 7u: { FINISH_PIECE(hashes7) } break;
        case 8u: { FINISH_PIECE(hashes8) } break;
        case 9u: { FINISH_PIECE(hashes9) } break;
        case 10u: { FINISH_PIECE(hashes10) } break;
        default: { FINISH_PIECE(hashes11) } break;
    }
}
"#;

/// Dispatches `count` pre-written 16-byte `[piece, out_at_bytes, size, meta]`
/// entries starting at 8-byte slot `first_slot` via [`CARD_COMPARE_MULTI_SM6`].
///
/// # Safety
/// The list is open with `multi` root/PSO, `jobs`, `differs`, and all 12
/// `(now, hashes)` root descriptors bound, and all job entries lie within
/// `jobs`, `now*`, `hashes*`, and `differs`.
unsafe fn card_multi_pass(
    list: &ID3D12GraphicsCommandList,
    first_slot: u32,
    count: u32,
) -> u64 {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0u32;
    let mut dispatches = 0u64;
    while done < count {
        let n = (count - done).min(MOST);
        let job_base = (first_slot + done * 2) * 8;
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 1, (&job_base as *const u32).cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
        dispatches += 1;
    }
    dispatches
}

/// Dispatches `count` pre-written `[piece, out_at_bytes]` entries starting at
/// job index `first_job` via [`CARD_COMPARE_BATCH`]. Returns the number of
/// `Dispatch` calls emitted.
///
/// # Safety
/// The list is open with `batch_root`, `batch_pso`, `now`, `jobs`, `hashes`,
/// and `differs` bound, and all job entries lie within `now`, `hashes`, and
/// `differs`.
unsafe fn card_batch_pass(
    list: &ID3D12GraphicsCommandList,
    skew: u32,
    size: u32,
    first_job: u32,
    count: u32,
    mode: u32,
) -> u64 {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0u32;
    let mut dispatches = 0u64;
    while done < count {
        let n = (count - done).min(MOST);
        let constants = [skew, size, (first_job + done) * 8, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
        dispatches += 1;
    }
    dispatches
}

/// Whether the pieces hashed again after ranges were sent up to a copy in
/// the card's memory are hashed in runs of pieces that touch, each piece
/// once (`VICTORY_CARD_REHASH_RUNS=1`; off by default), and not in a pass
/// per range sent up.
///
/// These passes are ours, they run on the card before every submission's
/// lists: a pass takes the time of one piece however few its pieces are.
/// Run 102 sent up 514 ranges a frame: 514 such passes. The same pieces are hashed either way;
/// a piece hashed when it need not be, or not hashed when it should, costs
/// a fetch that finds nothing and loses no shader write.
fn rehash_runs() -> bool {
    crate::prod_default!("VICTORY_CARD_REHASH_RUNS")
}

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
static CARD_PASSES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// One declared range of a copy in the card's memory, in a submission.
struct CardRange {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    declared: (usize, usize),
    span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    at: u32,
    /// Whether the card compares it; else every piece is fetched.
    compared: bool,
    /// Looked at by `crate::picked`, and not declared: what is found changed
    /// there was written through a view nobody declared. Not landed.
    picked: bool,
}

impl CardPlan {
    /// `crate::picked` is told where what it looked at changed, by the
    /// compare's results.
    fn picked_found(&self, differs: &[u32]) {
        for r in self.ranges.iter().filter(|r| r.picked) {
            let changed = (0..r.span.pieces).find(|p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
            if let Some(p) = changed {
                crate::picked::found(&r.shadow, r.shadow.card_piece(&r.span, p).0);
            }
        }
    }
}

/// What a submission does for copies in the card's memory.
struct CardPlan {
    ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    check: Option<ID3D12CommandList>,
    /// Standalone WBI list sequence of `check`, if `VICTORY_WBI_TRACE=1`.
    #[cfg(feature = "diagnostics")]
    check_wbi: u32,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    lists: Vec<(bool, Prelude)>,
    /// With [`relay`]: the number of the send to copies in the card's memory
    /// that the submission ran behind ([`QUEUE_ORDER`]).
    sent_as: u64,
    /// With [`upcheck`]: the look at what it sent up.
    looks: Option<upcheck::Looks>,
    /// With [`send`]: the memory its sends come from.
    sends: Option<send::Memory>,
    /// Per-shadow backups held until the GPU finishes a submission whose packed upload failed.
    _fallback_uploads: Vec<ID3D12Resource>,
}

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
    /// Monotonic counter incremented on each committed in-list GPU write batch.
    in_list_write_seq: u64,
    /// Latest `in_list_write_seq` already GPU-copied into `(reader_ptr, lo, hi)`
    /// on this open command list so consecutive reads without an intervening
    /// write do not emit redundant `CopyBufferRegion` calls.
    in_list_synced: std::collections::HashMap<(usize, usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the list last wrote title
    /// memory (host copy, address, bytes): declaring them again would
    /// change nothing.
    gpu_written: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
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
    /// Current per-recording GPU buffer `(buffer, capacity, used)` for
    /// inline placed constant snapshots ([`place`]).
    placed_cbv: Option<(ID3D12Resource, u64, u64)>,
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
            for &(_, all_from, all_to, _, _, flags) in &spans {
                if (flags & 8) != 0 && all_from < all_to {
                    ask_ranges.push((all_from, all_to));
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
                pure_refresh,
            });
        });
    }
}

impl Deferred {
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
        self.placed_cbv = None;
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
fn landable(line: &[Option<u64>], completed: u64) -> usize {
    line.iter().position(|f| f.is_some_and(|f| f > completed)).unwrap_or(line.len())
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

/// The most host lists in the air before the flights are settled
/// (`VICTORY_LATE_WAIT_LISTS`, 256; `=128` is the value before: with the
/// relay it stopped the submitting thread twice a frame for 92-103 ms in
/// all while the card stood idle 64-113 ms a frame, runs 158, 159 and 162;
/// 32 settled the flights three times a
/// frame in run 92 and 64 still 1.3-1.7 times in run 99, with 12,919 tables
/// asked and none refused; watch "tables asked, N refused"): their dynamic
/// descriptor slots, upload
/// memory and scratch chunks are held until then, and a frame's lists held
/// all at once ran the slots out before (run 45).
fn late_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_LATE_WAIT_LISTS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(256).max(1)
    })
}

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
struct Sent {
    /// Its number among the submissions started.
    number: u64,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// What was taken off it to be done on the card.
    own: Option<card_steps::Taken>,
    /// Cross-shadow GPU-to-GPU synchronisation work owned until landing.
    cross: Option<cross::CrossWork>,
    /// Pooled prelude command lists recorded off-line by `victory-send`, owned
    /// until this flight's GPU fence completes and recycled into [`PRELUDES`].
    preludes: Option<PreludeWork>,
    /// Single-sided (non-carded) host buffers read or written on the GPU by
    /// this flight as `(shadow_ptr_key, lo, hi, gpu_written)`, guarded against
    /// CPU overwrites (and premature CPU snapshot reads when `gpu_written`)
    /// until `flight.fence` completes. All referenced `Arc<Shadow>`s stay alive
    /// via `Flight::lists`, `Flight::back`, and `Flight::cross` until landing.
    noncarded_reads: std::sync::Arc<Vec<(usize, usize, usize, bool)>>,
    /// Title-memory ranges written when its deferred buffer readbacks land.
    back_copy_ranges: Vec<(usize, usize)>,
    /// Title-memory ranges written when its shader textures are copied back.
    texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Published ([`split_send`]): what the thread that sends it does.
    handoff: Option<Box<Handoff>>,
}

/// Whether the descriptor slots a published submission's steps on the card
/// fill ([`card_steps::Slots`]) are written by [`sender`], not by the line's
/// thread (on by default in production when [`split_send`] is active;
/// `VICTORY_OFF_LINE=0` writes them on the line's thread).
///
/// Ported from Biskwit/VIctory-reloaded (commit 821867c, "perf(host): the
/// card steps' slots and list closes off the line", GPL-3.0-or-later), where
/// it is on by default with the split. Only its slots half is here: its
/// other half closed host lists when they are reset instead of when one is
/// taken for a title's list, and this tree already leaves those lists open
/// for the title's next reset (`HostList::leave_open`). Its diagnostics
/// count of slot records (`VICTORY_SLOT_ORDER_COUNT`) is left out too.
///
/// Why: there the line's thread was 37 of a 39 ms frame (split-now-tl-3),
/// 1.9 ms of it these slots (11,000 a frame, 7 ms on all threads), while the
/// sender was idle 30 ms; frames came out about 1.7 ms shorter
/// (split-now-off2-1..3, i9-12900K + RTX 4090).
///
/// The slots, published: the sender writes them after the submission's
/// heaps' records and before its lists go to the queue, in the order
/// submissions were published, as the slots that wait for textures.
/// - Nothing of the preparing reads host heap slots (what a draw reads
///   through a table it made itself, when recorded), so the next
///   submission's preparing does not wait for them.
/// - Records the title copied before the submission are made first, and
///   the slot after them, as the card's fill comes after them on the
///   console. (Before, the line's thread wrote the slot first and the
///   records' round after it.) In Biskwit's cell, no slot such a step fills
///   had its title record changed at all (counted, split-now-cnt-1): the
///   order changed nothing there.
/// - The title writes such a slot again only once the submission ran (its
///   fence), so no later record of its is written over.
/// - A slot two submissions fill is written in their order: both by the
///   sender, or the later one by the line's thread once every published
///   one was sent ([`wait_sent`]).
pub(crate) fn off_line() -> bool {
    crate::prod_default!("VICTORY_OFF_LINE") && split_send()
}

/// Whether a submission's preparing and its sending are done by two threads
/// in a row (opt-in with `VICTORY_SUBMIT_SPLIT=1`; unset or anything else:
/// one thread does both, exactly as before): the line's thread prepares the
/// next submission while [`sender`] sends this one. Only with the relay's
/// second stage, its fetches on the copy queue and the sends taken at
/// preparing (`relay_exact`, `relay_copy` = `VICTORY_RELAY_COPY=1`,
/// `send::own`); without any of those the switch does nothing. The copy
/// queue must really be there ([`Host::relay_copying`]): if the card gave
/// none, the fetches go to the drawing queue, and one of those takes every
/// flight in the line as given to the queue already (`line().target`,
/// [`QUEUE_ORDER`]), which a published one is not until it is sent.
///
/// Ported from Biskwit/VIctory-reloaded (commit d5bd9d8, "perf(host): prepare
/// a submission while one is sent", GPL-3.0-or-later), where it is on by
/// default; here it is off until measured on more machines. It was also
/// carried, off by default, in Keel62155/VIctoryUnified.
///
/// One thread did both, 45 of a 47 ms frame (timeline split-tl-1), some 7 ms
/// of it after the submission was prepared: the lists that send to copies
/// in the card's memory and the compare, the wait for the heaps' records,
/// the slots that wait for textures, the lists' sending. Nothing of the next
/// submission's preparing needs those.
///
/// The line's thread prepares as before, takes what goes up to copies in the
/// card's memory (`card_take`, numbered in the queue's order) and puts the
/// placed copies' bytes into their references. Then it *publishes* the
/// submission under the submission lock: its fence value, and its flight,
/// bottom-of-pipe writes and declared ranges in [`LINE`]; the rest goes to
/// [`SENDS`]. The sender takes them in that order, records what was taken
/// (`card_record`), gives the flight its compare plan, waits for the heaps'
/// records, sends the lists and signals the fence value.
///
/// What the next submission's preparing may assume of a published one:
/// - It is in the air. Whatever asks what flights write (the line's ranges,
///   the copies done on the card, bottom-of-pipe writes, `writes_pending`)
///   sees it, so the next one waits for it to land where it would have, or
///   has the card read behind it. Such a wait ends: the relay lands it once
///   the card reached its fence, and the sender needs nothing the waiter
///   holds (below).
/// - Its CPU work is done: title memory its steps wrote, its declared ranges
///   and snapshots, its bytes for copies in the card's memory (taken, so the
///   next one's refreshes of those CPU sides do not reach it), its placed
///   copies' references.
/// - Not done: nothing of it is on the queue, its compare plan is not made
///   (only [`Host::relay_land`] reads it, once the card ran it), its slots
///   that wait for textures are not made, nor (with [`off_line`]) the slots
///   its steps on the card fill.
///
/// Order: no submission of ours goes to the queue ahead of a published one.
/// Every other one (waited for, the present's copy) first waits, under the
/// submission lock, until every one published was sent ([`wait_sent`]), and
/// gets a higher fence value. The relay's fetches go to the copy queue and
/// know their order from their plans' numbers, not from the drawing queue.
///
/// Locks: the sender never takes the submission lock nor waits for the
/// line's thread, only for landings of flights it sent (`card_results_low`)
/// and for the heaps' records' thread. So a holder of the submission lock
/// may wait for published flights to land (a title's thread at a blocking
/// fence wait, a submission that is waited for, the line's thread).
///
/// A published submission is sent or the host fails: the sender alone takes
/// from [`SENDS`] and does every one; a failed send or signal, a lost card or
/// a panic on it is [`fail`], as on the one thread before.
fn split_send() -> bool {
    // The copy queue is asked for last: only a run with the switch on makes
    // it here, before the first submission is published, and the answer
    // stays (the thread that lands flights takes the same one).
    crate::prod_default!("VICTORY_SUBMIT_SPLIT")
        && relay_exact()
        && relay_copy()
        && host_made().is_some_and(|host| host.relay_copying().is_some())
}

/// Handle to an asynchronously-dispatched `send::take` job running on the
/// dedicated `victory-take` worker thread so `send::take` begins at t=0 on
/// `publish` without queueing behind `victory-send`'s previous `card_record`.
struct AsyncSendTake {
    result: std::sync::Arc<(Mutex<Option<Option<send::Own>>>, std::sync::Condvar)>,
}

impl AsyncSendTake {
    fn wait(self) -> Option<send::Own> {
        let (lock, cv) = &*self.result;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(own) = slot.take() {
                return own;
            }
            slot = cv.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct TakeJob {
    seq: u64,
    dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    result: std::sync::Arc<(Mutex<Option<Option<send::Own>>>, std::sync::Condvar)>,
}

// SAFETY: `Shadow` and `send::Own` are `Send`; `TakeJob` transfers ownership to `victory-take`.
unsafe impl Send for TakeJob {}

static TAKE_QUEUE: Mutex<std::collections::VecDeque<TakeJob>> = Mutex::new(std::collections::VecDeque::new());
static TAKE_WAKE: std::sync::Condvar = std::sync::Condvar::new();

fn start_async_send_take(
    dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
) -> AsyncSendTake {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-take".into()).spawn(take_worker) {
            fail(format_args!("no thread to run async send::take: {e}"));
        }
    });
    let seq = TAKE_PUBLISHED.fetch_add(1, Ordering::AcqRel) + 1;
    let result = std::sync::Arc::new((Mutex::new(None), std::sync::Condvar::new()));
    let job = TakeJob { seq, dirty, placed, result: std::sync::Arc::clone(&result) };
    TAKE_QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
    TAKE_WAKE.notify_one();
    AsyncSendTake { result }
}

fn take_worker() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    // SAFETY: this thread's own priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    crate::cores::keep_on_fast_cores("victory-take");
    crate::queue::no_drain_here();
    let Some(host) = host() else {
        return;
    };
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let job = {
                let mut q = TAKE_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = q.pop_front() {
                        break job;
                    }
                    q = TAKE_WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let taking = crate::timeline::span("copies in the card's memory: taken (async)");
            let own = send::take(host, &job.dirty);
            taking.end();
            for (shadow, at, bytes) in job.placed {
                shadow.placed_copy(at, &bytes);
            }
            {
                let (lock, cv) = &*job.result;
                *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(own);
                cv.notify_all();
            }
            mark_send_taken(job.seq);
        }
    }));
    if ended.is_err() {
        fail(format_args!("the thread running async send::take panicked"));
    }
}

/// What [`Host::submit`] took for copies in the card's memory, for
/// [`Host::card_record`].
struct CardTake {
    declared: Vec<Declared>,
    looked: Vec<crate::picked::Range>,
    sent_as: u64,
    dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    whole: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    own: Option<send::Own>,
    prepared_check: Option<PreparedCheck>,
    /// When `Some`, `victory-take` is executing `send::take` in parallel and
    /// `victory-send` joins the result right before `card_record`.
    pending_send_take: Option<AsyncSendTake>,
}

/// Whether published submissions (`VICTORY_SUBMIT_SPLIT=1`) defer `send::take`
/// onto `victory-send` (`VICTORY_ASYNC_SEND_TAKE`, default on via `toggled!`).
fn async_send_take() -> bool {
    crate::toggled!("VICTORY_ASYNC_SEND_TAKE")
}

static TAKE_PUBLISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TAKE_DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TAKE_LOCK: Mutex<u64> = Mutex::new(0);
static TAKE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn mark_send_taken(seq: u64) {
    let mut done = TAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if seq > *done {
        *done = seq;
    }
    TAKE_DONE.store(*done, Ordering::Release);
    drop(done);
    TAKE_MOVED.notify_all();
}

/// Waits until `victory-send` has finished reading `Card::staging` for every
/// published submission whose `send::take` was deferred asynchronously.
fn wait_send_taken() {
    let target = TAKE_PUBLISHED.load(Ordering::Acquire);
    if target == 0 || TAKE_DONE.load(Ordering::Acquire) >= target {
        return;
    }
    let prof = crate::watch::prof_refresh();
    let t = prof.then(std::time::Instant::now);
    let _waiting = crate::timeline::span("waiting for async send::take");
    crate::shadow::spin_for(crate::shadow::wait_spin().min(200), || {
        TAKE_DONE.load(Ordering::Acquire) >= target
    });
    if TAKE_DONE.load(Ordering::Acquire) < target {
        let mut done = TAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        while *done < target {
            done = TAKE_MOVED.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
    if let Some(t) = t {
        SUBMIT_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

/// Hand-off slot allowing `victory-send` (`VICTORY_SUBMIT_SPLIT=1`) to record
/// pooled prelude command lists in parallel with `card_record` off the
/// `victory-submit` critical path, while [`Flight`] retains ownership of the
/// underlying `Prelude` allocators/lists until the flight's GPU fence lands.
struct PreludeSlot(std::sync::Arc<Mutex<Vec<(Prelude, u64)>>>);

/// Resources owned by [`Flight`] for off-line recorded preludes until landing.
struct PreludeWork {
    recorded: std::sync::Arc<Mutex<Vec<(Prelude, u64)>>>,
}

// SAFETY: `Prelude` COM objects are free-threaded and recycled only after the
// owning flight's GPU fence completes.
unsafe impl Send for PreludeWork {}

fn prepare_preludes() -> (PreludeWork, PreludeSlot) {
    let recorded = std::sync::Arc::new(Mutex::new(Vec::new()));
    let slot = PreludeSlot(std::sync::Arc::clone(&recorded));
    (PreludeWork { recorded }, slot)
}

fn give_back_preludes(work: PreludeWork) {
    let items = std::mem::take(&mut *work.recorded.lock().unwrap_or_else(|e| e.into_inner()));
    if items.is_empty() {
        return;
    }
    let mut dropped = 0u64;
    {
        let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
        for prelude in items {
            if kept.len() < PRELUDES_KEPT {
                kept.push(prelude);
            } else {
                drop(prelude);
                dropped += 1;
            }
        }
    }
    if dropped > 0 {
        PRELUDES_ALIVE.fetch_sub(dropped, Ordering::Relaxed);
    }
}

/// Records one self-contained [`PreludePlan`] into a pooled `(Prelude, u64)`
/// command allocator/list taken from [`PRELUDES`] (never touching `&HostList`).
fn record_prelude_pooled(plan: &PreludePlan, wbi_list: u32) -> Option<(ID3D12CommandList, (Prelude, u64), u32)> {
    #[cfg(not(feature = "diagnostics"))]
    let _ = wbi_list;
    let kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop();
    let Some(((mut allocator, list), mut made)) =
        kept.or_else(|| host().and_then(|h| h.make_prelude()).map(|p| (p, now_ms())))
    else {
        fail(format_args!("no host list for a state prelude"));
    };
    let fresh = allocator_refresh(&mut allocator, &mut made, &ALLOCATOR_TRIMS[1]);
    // SAFETY: the prelude is not executing; all textures referenced by `plan`
    // are kept alive by `plan._keep`, `plan.syncs`, `plan.uploads`.
    let recorded = unsafe {
        (if fresh { Ok(()) } else { allocator.Reset() }).and_then(|()| {
            list.Reset(&allocator, None)?;
            #[cfg(feature = "diagnostics")]
            let wbi_tok = wbi::begin_standalone(&list, || {
                format!(
                    "prelude(L{wbi_list}) alias={} to_copy={} syncs={} up={} bar={}",
                    plan.aliasing.len(),
                    plan.to_copy.len(),
                    plan.syncs.len(),
                    plan.uploads.len(),
                    plan.barriers.len(),
                )
            });
            if !plan.aliasing.is_empty() {
                crate::barstat::rb(&list, &plan.aliasing);
            }
            if !plan.to_copy.is_empty() {
                crate::barstat::rb(&list, &plan.to_copy);
            }
            for (depth, twin, colour) in &plan.syncs {
                record_twin_copy(&list, &depth.texture, twin, *colour);
            }
            for (upload, _) in &plan.uploads {
                upload.record(&list);
            }
            if !plan.barriers.is_empty() {
                crate::barstat::rb(&list, &plan.barriers);
            }
            #[cfg(feature = "diagnostics")]
            wbi::end_standalone(&list, wbi_tok, "prelude");
            list.Close()?;
            #[cfg(feature = "diagnostics")]
            {
                Ok(wbi_tok.0)
            }
            #[cfg(not(feature = "diagnostics"))]
            {
                Ok(0u32)
            }
        })
    };
    let wbi_seq = match recorded {
        Ok(seq) => seq,
        Err(e) => fail(format_args!("a host state prelude did not record ({e})")),
    };
    let cl = list.cast().ok()?;
    Some((cl, ((allocator, list), made), wbi_seq))
}

/// Parallel worker pool (`victory-prelude-0..3`) used by `victory-send` to
/// record pooled prelude command lists, `card_steps` `OwnRecord`, and
/// `cross::record_into` concurrently with `card_record`.
struct PooledPreludeOut(ID3D12CommandList, (Prelude, u64), u32);
// SAFETY: D3D12 COM objects are free-threaded.
unsafe impl Send for PooledPreludeOut {}

struct PooledCrossOut(ID3D12CommandList);
// SAFETY: D3D12 COM objects are free-threaded.
unsafe impl Send for PooledCrossOut {}

struct PooledCrossJob {
    ops: Vec<cross::CrossOp>,
    uploads: Vec<cross::PreUpload>,
    slot: cross::CrossSlot,
}
// SAFETY: all contained D3D12 resources, `Arc<Shadow>`, and `CrossSlot` are
// constructed on `victory-submit` and consumed exclusively by one send worker
// before `ExecuteCommandLists`.
unsafe impl Send for PooledCrossJob {}

struct PooledPreludeState {
    asked: u64,
    done_workers: usize,
    spawned_workers: usize,
    jobs: Vec<(u32, PreludePlan)>,
    results: Vec<Option<PooledPreludeOut>>,
    jobs_ptr: usize,
    jobs_len: usize,
    results_ptr: usize,
}
// SAFETY: `jobs_ptr`/`results_ptr` point into `jobs`/`results` held alive
// until every spawned worker increments `done_workers` for this batch.
unsafe impl Send for PooledPreludeState {}

static POOLED_PRELUDE_WORKER: (Mutex<PooledPreludeState>, std::sync::Condvar) = (
    Mutex::new(PooledPreludeState {
        asked: 0,
        done_workers: 0,
        spawned_workers: 0,
        jobs: Vec::new(),
        results: Vec::new(),
        jobs_ptr: 0,
        jobs_len: 0,
        results_ptr: 0,
    }),
    std::sync::Condvar::new(),
);
static POOLED_PRELUDE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static POOLED_HAS_OWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static POOLED_OWN_JOB: Mutex<Option<card_steps::OwnRecord>> = Mutex::new(None);
static POOLED_HAS_CROSS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static POOLED_CROSS_JOB: Mutex<Option<PooledCrossJob>> = Mutex::new(None);
static POOLED_CROSS_OUT: Mutex<Option<PooledCrossOut>> = Mutex::new(None);
static POOLED_PRELUDE_STARTED: std::sync::Once = std::sync::Once::new();
static POOLED_PRELUDE_THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// # Safety
/// `jobs_ptr` and `results_ptr` must remain valid and unaliased for `jobs_len`
/// elements until all workers complete this batch.
unsafe fn run_pooled_prelude_batch(jobs_ptr: usize, jobs_len: usize, results_ptr: usize) {
    if POOLED_HAS_OWN.swap(false, Ordering::AcqRel)
        && let Some(own_rec) = POOLED_OWN_JOB.lock().unwrap_or_else(|e| e.into_inner()).take()
    {
        own_rec.record();
    }
    if POOLED_HAS_CROSS.swap(false, Ordering::AcqRel)
        && let Some(job) = POOLED_CROSS_JOB.lock().unwrap_or_else(|e| e.into_inner()).take()
        && let Some(host) = host()
        && let Some(cl) = cross::record_into(host, &job.ops, job.uploads, job.slot)
    {
        *POOLED_CROSS_OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(PooledCrossOut(cl));
    }
    loop {
        let idx = POOLED_PRELUDE_NEXT.fetch_add(1, Ordering::AcqRel);
        if idx >= jobs_len {
            break;
        }
        // SAFETY: `idx < jobs_len`; immutable for the batch, claimed once.
        let (wbi_list, plan) = unsafe { &*(jobs_ptr as *const (u32, PreludePlan)).add(idx) };
        let out = record_prelude_pooled(plan, *wbi_list).map(|(cl, p, seq)| PooledPreludeOut(cl, p, seq));
        // SAFETY: exclusive write to slot `idx`.
        unsafe { *(results_ptr as *mut Option<PooledPreludeOut>).add(idx) = out };
    }
}

struct PooledPreludeFlight {
    jobs_ptr: usize,
    jobs_len: usize,
    results_ptr: usize,
    slots: Vec<usize>,
    joined: bool,
}

impl PooledPreludeFlight {
    #[allow(clippy::result_large_err)]
    fn start(
        prelude_jobs: Vec<(usize, u32, PreludePlan)>,
        own_record: Option<card_steps::OwnRecord>,
        cross_job: Option<PooledCrossJob>,
    ) -> Result<Self, (Vec<(usize, u32, PreludePlan)>, Option<card_steps::OwnRecord>, Option<PooledCrossJob>)> {
        const WORKERS: usize = 4;
        POOLED_PRELUDE_STARTED.call_once(|| {
            let mut spawned = 0usize;
            for wid in 0..WORKERS {
                let name = format!("victory-prelude-{wid}");
                let ok = std::thread::Builder::new()
                    .name(name.clone())
                    .spawn(move || {
                        crate::cores::keep_helper_on_fast_cores(&name);
                        let mut priority = crate::cores::Priority::new();
                        let mut seen = 0u64;
                        loop {
                            let (jp, jl, rp) = {
                                let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                                while st.asked == seen {
                                    st = POOLED_PRELUDE_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
                                }
                                seen = st.asked;
                                (st.jobs_ptr, st.jobs_len, st.results_ptr)
                            };
                            priority.keep();
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                // SAFETY: buffers stay pinned until every worker signals `done_workers`.
                                unsafe { run_pooled_prelude_batch(jp, jl, rp) };
                            }));
                            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                            st.done_workers += 1;
                            if st.done_workers >= st.spawned_workers {
                                POOLED_PRELUDE_WORKER.1.notify_all();
                            }
                        }
                    })
                    .is_ok();
                if ok {
                    spawned += 1;
                }
            }
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            st.spawned_workers = spawned;
            POOLED_PRELUDE_THREAD.store(spawned > 0, Ordering::Release);
        });
        if !POOLED_PRELUDE_THREAD.load(Ordering::Acquire) {
            return Err((prelude_jobs, own_record, cross_job));
        }
        if let Some(own) = own_record {
            *POOLED_OWN_JOB.lock().unwrap_or_else(|e| e.into_inner()) = Some(own);
            POOLED_HAS_OWN.store(true, Ordering::Release);
        } else {
            POOLED_HAS_OWN.store(false, Ordering::Release);
        }
        *POOLED_CROSS_OUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(cross) = cross_job {
            *POOLED_CROSS_JOB.lock().unwrap_or_else(|e| e.into_inner()) = Some(cross);
            POOLED_HAS_CROSS.store(true, Ordering::Release);
        } else {
            POOLED_HAS_CROSS.store(false, Ordering::Release);
        }
        let mut slots = Vec::with_capacity(prelude_jobs.len());
        let (jobs_ptr, jobs_len, results_ptr) = {
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            st.jobs.clear();
            st.results.clear();
            st.jobs.reserve(prelude_jobs.len());
            st.results.resize_with(prelude_jobs.len(), || None);
            for (slot, wbi_list, plan) in prelude_jobs {
                slots.push(slot);
                st.jobs.push((wbi_list, plan));
            }
            let jp = st.jobs.as_ptr() as usize;
            let jl = st.jobs.len();
            let rp = st.results.as_mut_ptr() as usize;
            st.jobs_ptr = jp;
            st.jobs_len = jl;
            st.results_ptr = rp;
            st.done_workers = 0;
            POOLED_PRELUDE_NEXT.store(0, Ordering::Release);
            st.asked += 1;
            POOLED_PRELUDE_WORKER.1.notify_all();
            (jp, jl, rp)
        };
        Ok(Self {
            jobs_ptr,
            jobs_len,
            results_ptr,
            slots,
            joined: false,
        })
    }

    fn wait_workers(&mut self) {
        if self.joined {
            return;
        }
        let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
        while st.done_workers < st.spawned_workers {
            st = POOLED_PRELUDE_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        self.joined = true;
    }

    fn finish(
        mut self,
        lists: &mut [Option<ID3D12CommandList>],
        #[cfg(feature = "diagnostics")] list_seqs: &mut [u32],
        slot_out: Option<PreludeSlot>,
    ) -> Option<ID3D12CommandList> {
        // SAFETY: batch buffers stay pinned inside `POOLED_PRELUDE_WORKER` until `wait_workers`.
        unsafe { run_pooled_prelude_batch(self.jobs_ptr, self.jobs_len, self.results_ptr) };
        self.wait_workers();
        let mut owned = Vec::with_capacity(self.slots.len());
        {
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            for (idx, &slot) in self.slots.iter().enumerate() {
                if let Some(PooledPreludeOut(prelude, alloc, prelude_wbi)) =
                    st.results.get_mut(idx).and_then(Option::take)
                {
                    lists[slot] = Some(prelude);
                    owned.push(alloc);
                    #[cfg(feature = "diagnostics")]
                    if wbi_trace_on() {
                        list_seqs[slot] = prelude_wbi;
                    }
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = prelude_wbi;
                }
            }
            st.jobs.clear();
            st.results.clear();
        }
        if let Some(slot) = slot_out {
            *slot.0.lock().unwrap_or_else(|e| e.into_inner()) = owned;
        }
        POOLED_CROSS_OUT.lock().unwrap_or_else(|e| e.into_inner()).take().map(|out| out.0)
    }
}

impl Drop for PooledPreludeFlight {
    fn drop(&mut self) {
        if !self.joined {
            // SAFETY: batch buffers stay pinned inside `POOLED_PRELUDE_WORKER` until `wait_workers`.
            unsafe { run_pooled_prelude_batch(self.jobs_ptr, self.jobs_len, self.results_ptr) };
            self.wait_workers();
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            st.jobs.clear();
            st.results.clear();
        }
    }
}

/// A published submission ([`split_send`]), for [`sender`].
struct Handoff {
    /// Its number among the submissions started, and its fence value.
    number: u64,
    fence: u64,
    lists: Vec<Option<ID3D12CommandList>>,
    /// Where each run's lists begin in `lists`, and the runs at which
    /// another part begins.
    firsts: Vec<usize>,
    parts: Vec<usize>,
    /// Planned texture-state preludes recorded in parallel by `victory-send`
    /// while `card_record` runs, eliminating `prel` wait on `victory-submit`.
    prelude_jobs: Vec<(usize, u32, PreludePlan)>,
    /// Ownership slot populated by `victory-send` with pooled prelude allocators.
    prelude_slot: Option<PreludeSlot>,
    /// Cross-shadow GPU copy ops recorded by `victory-send` off the submit path.
    cross_ops: Vec<cross::CrossOp>,
    /// Transient upload copies replacing CPU refreshes on conflicting non-carded buffers.
    cross_uploads: Vec<cross::PreUpload>,
    /// Ownership slot populated by `victory-send` when recording `cross_ops`.
    cross_slot: Option<cross::CrossSlot>,
    take: Option<CardTake>,
    flown: bool,
    heaps: crate::descriptor::SyncedHeaps,
    /// The slots its steps on the card fill ([`off_line`]).
    slots: Option<card_steps::Slots>,
    /// Deferred D3D12 command recording for `card_steps` `own.list` on `victory-send`.
    own_record: Option<card_steps::OwnRecord>,
    /// Per-list diagnostic labels aligned with `lists` (`VICTORY_WBI_TRACE=1`).
    #[cfg(feature = "diagnostics")]
    list_tags: Vec<String>,
    /// Per-list WBI list sequence numbers aligned with `lists` (`VICTORY_WBI_TRACE=1`).
    #[cfg(feature = "diagnostics")]
    list_seqs: Vec<u32>,
    /// Per-list recorded WBI ops aligned with `lists` (`VICTORY_WBI_SYNC=1/submit`).
    #[cfg(feature = "diagnostics")]
    list_ops: Vec<Option<Vec<String>>>,
}

// SAFETY: D3D12 objects are free-threaded; a handoff is touched by the
// thread that publishes it and then by the sender alone.
unsafe impl Send for Handoff {}

enum SendItem {
    Submit(Box<Handoff>),
    Present {
        number: u64,
        fence: u64,
        run: Box<dyn FnOnce() + Send>,
    },
}

/// With [`split_send`]: the submissions and presents published and not taken
/// by [`sender`] yet, oldest first; how many were published, and how many sent.
static SENDS: Mutex<(std::collections::VecDeque<SendItem>, u64, u64)> =
    Mutex::new((std::collections::VecDeque::new(), 0, 0));
static SENDS_MOVED: std::sync::Condvar = std::sync::Condvar::new();
/// In-flight async presents queued or running on `victory-send` (`VICTORY_ASYNC_PRESENT`).
static SENDS_PRESENTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Ready presenter configuration `(width, height, format_raw, has_composer)` published
/// after swap-chain init/resize so `async_present_enabled_for` only offloads steady-state
/// frames that will never create/resize the swap chain or call `settle_now`.
static READY_PRESENT: [std::sync::atomic::AtomicU32; 4] = [const { std::sync::atomic::AtomicU32::new(0) }; 4];

thread_local! {
    /// True while running on `victory-send` so direct present submission skips
    /// `wait_sent()` (all prior `Handoff`s are already on the host queue in order).
    static IN_SENDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Pre-reserved `(flight_number, fence_value)` allocated under `host.submitted`
    /// in exact `SENDS` FIFO order when `victory-submit` published this async present.
    static SENDER_PRESENT_TICKET: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// Since the last frame-rate line, of [`sender`]: submissions sent,
/// microseconds it worked, of them waiting for landings; microseconds other
/// submissions waited for it ([`wait_sent`]).
static SEND_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

fn ensure_sender_started() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-send".into()).spawn(sender) {
            fail(format_args!("no thread to send prepared submissions (VICTORY_SUBMIT_SPLIT): {e}"));
        }
        tracing::info!("submissions are sent by a thread of their own, the next one prepared meanwhile (VICTORY_SUBMIT_SPLIT)");
    });
}

/// A submission is published ([`split_send`]): the sender sends it.
fn publish(handoff: Box<Handoff>) {
    ensure_sender_started();
    EVER_PUBLISHED.store(true, Ordering::Relaxed);
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    sends.0.push_back(SendItem::Submit(handoff));
    sends.1 += 1;
    drop(sends);
    SENDS_MOVED.notify_all();
}

/// Whether async Present handoff onto `victory-send` is safe for this frame:
/// active only when `VICTORY_SUBMIT_SPLIT`, `late_free_present`, and
/// `VICTORY_ASYNC_PRESENT` are on, frame generation and readbacks are off,
/// and the swap chain (plus composer if needed) already matches this texture's
/// dimensions and format so `present_placed` never resizes or calls `settle_now`.
pub(crate) fn async_present_enabled_for(
    texture: &ID3D12Resource,
    has_overlay: bool,
    placement_whole: bool,
    frame: u64,
) -> bool {
    if !split_send()
        || !late_free_present()
        || !crate::toggled!("VICTORY_ASYNC_PRESENT")
        || crate::streamline::fg_active()
        || crate::screenshot::pending()
    {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if (crate::capture::wanted(frame) && !crate::capture::ahead()) || crate::capture::listed(frame) {
        return false;
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = frame;
    #[cfg(test)]
    if present_seen::wanted() {
        return false;
    }
    let rw = READY_PRESENT[0].load(Ordering::Acquire);
    let rh = READY_PRESENT[1].load(Ordering::Acquire);
    let rf = READY_PRESENT[2].load(Ordering::Acquire);
    let rc = READY_PRESENT[3].load(Ordering::Acquire);
    if rw == 0 || rh == 0 {
        return false;
    }
    // SAFETY: a live texture resource.
    let desc = unsafe { texture.GetDesc() };
    let needs_compose = has_overlay || !placement_whole;
    let base_view = crate::compose::view(&desc);
    let single = !needs_compose && swap_format(desc.Format).is_none();
    let Some(format) = swap_format(desc.Format).or((needs_compose || single).then_some(DXGI_FORMAT_R16G16B16A16_FLOAT))
    else {
        return false;
    };
    let composer_ok = !needs_compose || (base_view.is_some() && (rc & 1) != 0);
    let single_ok = !single || (base_view.is_some() && (rc & 2) != 0);
    desc.Width as u32 == rw && desc.Height == rh && format.0 as u32 == rf && composer_ok && single_ok
}

/// Publishes a steady-state frame Present onto `victory-send` behind all prior
/// published submissions, reserving its monotonic fence value and `line()`
/// flight under `host.submitted` in exact `SENDS` FIFO order so `victory-send`
/// never signals out of order against subsequent Frame N+1 submissions.
pub(crate) fn publish_present(run: impl FnOnce() + Send + 'static) {
    let Some(host) = host() else {
        run();
        return;
    };
    late_threads();
    ensure_sender_started();
    EVER_PUBLISHED.store(true, Ordering::Relaxed);
    // Bound in-flight async presents BEFORE acquiring `host.submitted`.
    if SENDS_PRESENTS.load(Ordering::Acquire) >= 2 {
        let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
        while SENDS_PRESENTS.load(Ordering::Acquire) >= 2 {
            sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
        }
    }
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    *submitted += 1;
    let fence = *submitted;
    let number = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
    {
        let mut line = line();
        let Line { line: items, lists: flying, target, .. } = &mut *line;
        *flying += 1;
        *target = fence;
        items.push(Late::Run(Flight {
            number,
            fence,
            lists: Vec::new(),
            order: Vec::new(),
            card: None,
            back: Vec::new(),
            own: None,
            cross: None,
            preludes: None,
            noncarded_reads: cross::empty_noncarded_reads(),
            back_copy_ranges: Vec::new(),
            texture_back_ranges: Vec::new(),
        }));
    }
    LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
    {
        let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
        SENDS_PRESENTS.fetch_add(1, Ordering::AcqRel);
        sends.0.push_back(SendItem::Present { number, fence, run: Box::new(run) });
        sends.1 += 1;
    }
    drop(submitted);
    SENDS_MOVED.notify_all();
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
}

/// Waits until `victory-send` has finished every published submission and present.
pub(crate) fn wait_published_sent() {
    if !IN_SENDER.get() {
        wait_sent();
    }
}

/// Whether anything was ever published ([`publish`]); until then
/// [`wait_sent`] has nothing to wait for and does not take [`SENDS`], so a run
/// without `VICTORY_SUBMIT_SPLIT` never touches it.
static EVER_PUBLISHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Waits until [`sender`] has sent every submission published so far.
fn wait_sent() {
    // (Set by the thread that publishes, under the submission lock, which
    // every caller of this holds: never missed by one that must wait.)
    if !EVER_PUBLISHED.load(Ordering::Relaxed) || IN_SENDER.get() {
        return;
    }
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    if sends.1 == sends.2 {
        return;
    }
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for published submissions to be sent");
    while sends.1 != sends.2 {
        sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
    }
    SEND_STATS[3].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// The thread that sends published submissions ([`split_send`]), in order.
fn sender() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    // SAFETY: this thread's own priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    crate::cores::keep_on_fast_cores("victory-send");
    // It does work the line of the title's submissions waits for.
    crate::queue::no_drain_here();
    IN_SENDER.set(true);
    let Some(host) = host() else {
        return;
    };
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let item = {
                let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(item) = sends.0.pop_front() {
                        break item;
                    }
                    sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
                }
            };
            match item {
                SendItem::Submit(handoff) => host.send_published(*handoff),
                SendItem::Present { number, fence, run } => {
                    SENDER_PRESENT_TICKET.set(Some((number, fence)));
                    run();
                    if let Some((_, unspent_fence)) = SENDER_PRESENT_TICKET.take() {
                        // Defensive fallback if `present_placed` returned early:
                        // always signal the reserved monotonic fence so `line()`
                        // and `relay` never stall behind it.
                        // SAFETY: `host.queue` and `host.fence` are live; `victory-send`
                        // executes all `SENDS` items in strict monotonic fence order.
                        let _ = unsafe { host.queue.Signal(&host.fence, unspent_fence) };
                        host.card_sent();
                        LINE_MOVED.notify_one();
                        RELAY_MOVED.notify_one();
                    }
                    SENDS_PRESENTS.fetch_sub(1, Ordering::AcqRel);
                }
            }
            SENDS.lock().unwrap_or_else(|e| e.into_inner()).2 += 1;
            SENDS_MOVED.notify_all();
        }
    }));
    if ended.is_err() {
        // Nothing published would ever be sent, nor land.
        fail(format_args!("the thread that sends prepared submissions panicked (VICTORY_SUBMIT_SPLIT)"));
    }
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
struct Flight {
    number: u64,
    /// The value signalled on the host's fence behind it.
    fence: u64,
    lists: Vec<crate::list::Detached>,
    order: Vec<usize>,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// The list of ours that ran ahead of them ([`card_steps`]).
    own: Option<card_steps::Taken>,
    /// Cross-shadow GPU-to-GPU synchronisation work owned until landing.
    cross: Option<cross::CrossWork>,
    /// Pooled preludes recorded off-line by `victory-send`, owned until landing.
    preludes: Option<PreludeWork>,
    /// Single-sided (non-carded) host buffers read or written on the GPU by
    /// this flight as `(shadow_ptr_key, lo, hi, gpu_written)`, guarded against
    /// CPU overwrites (and premature CPU snapshot reads when `gpu_written`)
    /// until `flight.fence` completes. All referenced `Arc<Shadow>`s stay alive
    /// via `Flight::lists`, `Flight::back`, and `Flight::cross` until landing.
    noncarded_reads: std::sync::Arc<Vec<(usize, usize, usize, bool)>>,
    back_copy_ranges: Vec<(usize, usize)>,
    texture_back_ranges: Vec<(usize, usize)>,
}

/// One thing in the line of what waits for the card, in order.
// A flight is far larger than the other variants; boxing it would add an
// allocation per flight on the submission path, so it stays inline.
#[allow(clippy::large_enum_variant)]
enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence signalled behind the flights before it. The line holds a
    /// reference to the fence: the title may release it before the signal.
    Signal(crate::fence::FenceRef, u64),
}

struct Line {
    line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    written: Vec<(usize, usize)>,
    /// Host lists in the flights.
    lists: usize,
    /// The value signalled on the host's fence behind the last flight.
    target: u64,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    poke: bool,
    /// Host lists of settled flights, reset and given back outside the
    /// submission lock ([`land`]: a settle may run under a caller's own
    /// locks).
    landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`relay`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    in_hand: Vec<(usize, crate::queue::Written, usize)>,
    /// With [`card_steps`]: what the flights being landed write.
    landing: Vec<card_steps::Writer>,
    /// With [`relay`]: things of the line landed so far, and how many the
    /// landing under way took ([`settle_unlocked`]).
    landed_items: u64,
    taking: u64,
}

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

static LINE: Mutex<Line> = Mutex::new(Line {
    line: Vec::new(),
    written: Vec::new(),
    lists: 0,
    target: 0,
    settling: false,
    poke: false,
    landed: Vec::new(),
    in_hand: Vec::new(),
    landing: Vec::new(),
    landed_items: 0,
    taking: 0,
});
/// Told when a flight joins [`LINE`] or it is poked.
static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

impl Line {
    /// What steps of a submission wait for (or are done on the card for).
    fn blocking(&self) -> &Vec<(usize, usize)> {
        &self.written
    }

    /// A flight's declared writes and texture read-backs join `written`.
    fn joined(&mut self, back: &[Declared], textures: &[(usize, usize)], copies: &[(usize, usize)]) {
        join_ranges(
            &mut self.written,
            back.iter()
                .flat_map(|(_, r)| r.iter().copied())
                .chain(textures.iter().copied())
                .chain(copies.iter().copied()),
        );
    }
}

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
pub(crate) const WHY_SYNC: usize = 2;
const WHY_CARD_DONE: usize = 3;
const WHY_VALUE: usize = 4;
const WHY_STALE: usize = 5;
const WHY_READ: usize = 6;
const WHY_RUN: usize = 7;
const WHY_MOST: usize = 8;
const WHY_FENCE: usize = 10;

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..); flights settled;
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, a texture); page remaps that waited for
/// flights which may write the pages ([`land_before_remap`]).
static LATE_STATS: [std::sync::atomic::AtomicU64; 19] = [const { std::sync::atomic::AtomicU64::new(0) }; 19];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// The kinds of read that make a submission wait for the card ([`READ_WAITED`]): the places
/// a `WHY_READ` settle can come from, in the order [`late_blocked`] tries them.
const READ_BUFFER_COPY: usize = 0;
const READ_COPY_PLACED: usize = 1;
const READ_FILL: usize = 2;
const READ_TEXTURE: usize = 3;
const READ_PLANE: usize = 4;
const READ_KINDS: [&str; 5] = [
    "a buffer copy's memory",
    "a buffer copy at its place",
    "a fill of upload memory",
    "a texture's memory",
    "a movie plane",
];

/// Since the last frame-rate line: microseconds of `title memory read` waits, by what was read.
///
/// `LATE_STATS[13..]` counts how often each kind blocks a submission —about once a frame —while the wait they cause
/// is 226-249 ms a frame, so the count says nothing about which kind owns the time. This does.
static READ_WAITED: [std::sync::atomic::AtomicU64; READ_KINDS.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; READ_KINDS.len()];

thread_local! {
    /// Which kind of read the next `WHY_READ` settle is for; set by [`late_blocked`].
    static READ_KIND: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// Whether anything is in the air.
fn flying() -> bool {
    if !late() {
        return false;
    }
    let line = line();
    // (With the relay: also while flights are being landed.)
    line.settling || line.line.iter().any(|l| matches!(l, Late::Run(_)))
}

/// With flights in the air ([`late`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures) and
/// runs steps of ours that may read or write it anywhere; what the
/// flights' shaders write is not there yet.
fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let (written, copies) = {
        let line = line();
        if line.blocking().is_empty() {
            return None;
        }
        (line.blocking().clone(), card_steps::copies(&line))
    };
    blocked_by(&written, runs, true).or_else(|| card_steps::copied_read(&copies, runs).then_some(WHY_READ))
}

/// Diagnostics: the waits for flights, by what waited, why it was not done
/// on the card ([`card_steps`]), its bytes, and the declared write it lies
/// in (start, bytes).
#[cfg(feature = "diagnostics")]
type Blamed = (&'static str, &'static str, usize, usize, usize);
/// How often and how long, and the address the last one read.
#[cfg(feature = "diagnostics")]
static BLAME: Mutex<Option<std::collections::HashMap<Blamed, (u64, u64, usize)>>> = Mutex::new(None);
/// What the wait that comes next is for, and why not on the card.
#[cfg(feature = "diagnostics")]
static BLAMED: Mutex<(Option<(Blamed, usize)>, &'static str)> = Mutex::new((None, ""));

/// Diagnostics: shader writes declared over a megabyte or more: the range
/// (from, to) and what declares it ([`wide_write`]): how often, and its
/// shaders.
#[cfg(feature = "diagnostics")]
static WIDE_WRITES: Mutex<Option<std::collections::HashMap<(usize, usize, usize), (u64, String)>>> = Mutex::new(None);

/// Diagnostics: a draw or dispatch declares that it writes `len` bytes at
/// `address`, through a root view of `pipeline`, a view in a table (0) or a
/// raw address (1).
#[cfg(feature = "diagnostics")]
pub(crate) fn wide_write(address: u64, len: u64, pipeline: usize) {
    if len < 1 << 20 {
        return;
    }
    let mut all = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let e = all
        .get_or_insert_with(Default::default)
        .entry((address as usize, (address + len) as usize, pipeline))
        .or_insert_with(|| {
            let shaders = match pipeline {
                0 => "a view in a table".into(),
                1 => "a raw address".into(),
                p => crate::pipeline::host_pipeline(p as crate::object::This).map_or_else(String::new, |p| {
                    p.stages.iter().map(|s| s.shader.hash.to_string()).collect::<Vec<_>>().join("+")
                }),
            };
            (0, shaders)
        });
    e.0 += 1;
}

#[cfg(feature = "diagnostics")]
fn blame(kind: &'static str, written: &[(usize, usize)], at: usize, len: usize) {
    let i = written.partition_point(|r| r.1 <= at);
    let (from, to) = written.get(i).copied().unwrap_or((0, 0));
    let mut blamed = BLAMED.lock().unwrap_or_else(|e| e.into_inner());
    let why = blamed.1;
    blamed.0 = Some(((kind, why, len, from, to - from), at));
}

/// Why [`card_steps`] left the submission to the wait that comes next.
#[cfg(feature = "diagnostics")]
fn refused(why: &'static str) {
    *BLAMED.lock().unwrap_or_else(|e| e.into_inner()) = (None, why);
}

/// The wait that comes next is for these ranges ([`stale_under_flights`]).
#[cfg(feature = "diagnostics")]
fn blame_stale(stale: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)]) {
    if let Some((shadow, from, _)) = stale.first() {
        let (start, len) = shadow.span();
        let key = ("title memory changed under shader writes", crate::shadow::stale_why(), 0, start as usize, len as usize);
        BLAMED.lock().unwrap_or_else(|e| e.into_inner()).0 = Some((key, *from));
    }
}

/// The wait for what [`blame`] last named, or a wait of another reason than
/// title memory read, took `us`.
#[cfg(feature = "diagnostics")]
fn blamed(why: usize, us: u64) {
    let (named, refused) = std::mem::take(&mut *BLAMED.lock().unwrap_or_else(|e| e.into_inner()));
    let (key, at) = match (why, named) {
        (WHY_READ | WHY_STALE, Some(named)) => named,
        (WHY_READ, None) => (("a host copy of what a copy done on the card wrote", refused, 0, 0, 0), 0),
        _ => {
            let kind = match why {
                WHY_SYNC => "a synchronous submission, a present or the sweep",
                WHY_VALUE => "a memory value",
                WHY_STALE => "title memory changed under shader writes",
                WHY_RUN => "a step of ours",
                WHY_MOST => "lists in the air",
                WHY_FENCE => "a blocking fence wait",
                _ => "another reason",
            };
            ((kind, "", 0, 0, 0), 0)
        }
    };
    let mut all = BLAME.lock().unwrap_or_else(|e| e.into_inner());
    let e = all.get_or_insert_with(Default::default).entry(key).or_default();
    *e = (e.0 + 1, e.1 + us, at);
}

/// For the frame-rate line: the five that waited longest.
#[cfg(feature = "diagnostics")]
fn log_blame(frames: f64) {
    let all = BLAME.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let wide = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by_key(|(_, (_, us, _))| std::cmp::Reverse(*us));
    for ((kind, why, len, from, size), (n, us, at)) in all.into_iter().take(5) {
        // The passes that declare it written, the ones that do so most.
        let mut passes: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
        for ((a, b, _), (n, shaders)) in &wide {
            if *a < at + len && at < *b {
                *passes.entry(shaders).or_default() += n;
            }
        }
        let mut passes: Vec<(&str, u64)> = passes.into_iter().collect();
        passes.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
        let passes: Vec<String> =
            passes.into_iter().take(5).map(|(shaders, n)| format!("{shaders} {:.1}x", n as f64 / frames)).collect();
        tracing::info!(
            "waited for flights, per frame: {:.1} ms in {:.2} waits for {kind} +{len:#x} (last at {at:#x}), in shader writes declared \
             over {from:#x}+{size:#x} (declared per frame over a megabyte or more there, by shader: {}){}{why}",
            us as f64 / 1e3 / frames,
            n as f64 / frames,
            passes.join(", "),
            match (why.is_empty(), kind) {
                (true, _) => "",
                (_, "title memory changed under shader writes") => "; not put in under them: ",
                _ => "; not done on the card: ",
            },
        );
    }
}

/// Whether flights that write `written` stop a read of `len` bytes at `src`.
fn read_blocked(written: &[(usize, usize)], src: usize, len: usize) -> bool {
    touches(written, src, src + len)
}

/// Whether they stop a title buffer copy, and if so whether by its source.
fn copy_blocked(written: &[(usize, usize)], dst: usize, src: usize, len: usize) -> Option<bool> {
    let read = read_blocked(written, src, len);
    (read || touches(written, dst, dst + len)).then_some(read)
}

/// [`late_blocked`] against `written`, the title memory flights' shaders
/// may write (in order, joined); `count` whether the kind of read is
/// counted for the frame line.
fn blocked_by(written: &[(usize, usize)], runs: &[&HostList], count: bool) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    // Destinations of copies at their place, if a step reads them.
    let mut placed: Vec<(usize, usize)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            match step {
                &Step::Copy(dst, src, len) => {
                    if let Some(_read) = copy_blocked(written, dst, src, len) {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            if _read {
                                blame("a buffer copy's source", written, src, len);
                            } else {
                                blame("a buffer copy's destination", written, dst, len);
                            }
                        }
                            READ_KIND.with(|k| k.set(READ_BUFFER_COPY));
                        return Some(WHY_READ);
                    }
                }
                &Step::Fill(_, src, len, _) => {
                    if read_blocked(written, src, len) {
                        if count {
                            LATE_STATS[16].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a fill of upload memory", written, src, len);
                        }
                            READ_KIND.with(|k| k.set(READ_FILL));
                        return Some(WHY_READ);
                    }
                }
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    if touches(written, at, at + len) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a texture", written, at, len);
                        }
                            READ_KIND.with(|k| k.set(READ_TEXTURE));
                        return Some(WHY_READ);
                    }
                }
                &Step::Plane((at, len), _) => {
                    if touches(written, at, at.saturating_add(len)) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a movie plane", written, at, len);
                        }
                            READ_KIND.with(|k| k.set(READ_PLANE));
                        return Some(WHY_READ);
                    }
                }
                Step::Run(_) => return Some(WHY_RUN),
                Step::Placed(p) => match p.waits(written) {
                    place::Waits::No => {}
                    place::Waits::ForReaders => placed.push((p.dst, p.dst + p.len)),
                    place::Waits::Yes => {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a buffer copy at its place", written, p.src, p.len);
                        }
                            READ_KIND.with(|k| k.set(READ_COPY_PLACED));
                        return Some(WHY_READ);
                    }
                },
                Step::Refresh(..) | Step::GpuWrite(..) | Step::Host(..) => {}
            }
        }
    }
    (!placed.is_empty() && place::read_by(runs, placed)).then_some(WHY_READ)
}

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
fn stale_under_flights(runs: &[&HostList]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    use std::sync::Arc;
    // Per copy, the span of what is refreshed (a flush brings that much
    // up to date at most).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    // Where each copy is in it, if shaders may be writing it (none begins to
    // while this runs): a frame has 20,000 refreshes of some 4,500 copies.
    let mut places: ByCopy<Option<usize>> = ByCopy::default();
    for list in runs {
        let def = list.deferred();
        if let Some((_, cb)) = &def.coming_bundle {
            for (shadow, from, to, _) in &cb.spans {
                let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                    shadow.writes_pending().then(|| {
                        spans.push((shadow.clone(), *from, *to));
                        spans.len() - 1
                    })
                });
                if let Some(i) = *place {
                    let s = &mut spans[i];
                    (s.1, s.2) = (s.1.min(*from), s.2.max(*to));
                }
            }
        }
        for step in &def.copies {
            if let Step::Refresh(shadow, address, len) = step {
                let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                    shadow.writes_pending().then(|| {
                        spans.push((shadow.clone(), *address, *address + *len));
                        spans.len() - 1
                    })
                });
                if let Some(i) = *place {
                    let s = &mut spans[i];
                    (s.1, s.2) = (s.1.min(*address), s.2.max(*address + *len));
                }
            }
        }
    }
    stale_of(spans)
}

/// Of `spans` (a copy shaders may be writing, and the span of what a
/// submission refreshes of it), those [`stale_under_flights`] answers.
fn stale_of(
    spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    stale_of_with(&[], spans)
}

fn stale_of_with(
    ahead: &[(usize, usize)],
    mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    if crate::watch::prof_refresh() && !spans.is_empty() {
        FRONT_DETAIL[7].fetch_add(spans.len() as u64, Ordering::Relaxed);
        FRONT_DETAIL[8].fetch_add(1, Ordering::Relaxed);
    }
    if late_exact() {
        // The title's bytes are put in beside the flights' writes; a
        // settle is still due where that could not be done. At most this
        // many changed runs go up to copies in the card's memory, each a
        // copy of its own there. With [`card_steps`] the pages of the
        // title's ring of constants come here too, which were waited for
        // before: hundreds of short runs each, at about 1.5 us a run.
        let runs_left = if card_steps::stage() > 0 { 4096i64 } else { 512i64 };
        if spans.len() <= 1 {
            let mut left = runs_left as usize;
            spans.retain(|(shadow, from, to)| {
                shadow.merge_under_writes_with(ahead, *from, *to - *from, &mut left)
            });
            return spans;
        }
        // Only truly giant spans (`>= 32 MiB`) keep serial inner page-level
        // parallelism across all `victory-under` threads; smaller shadows run
        // concurrently via `land::each_under` so a `merging` lock wait on one
        // shadow overlaps with merging the remaining shadows instead of stalling.
        const BIG_SPAN: usize = 32 << 20;
        let left = std::sync::atomic::AtomicI64::new(runs_left);
        let mut keep = vec![false; spans.len()];
        let mut small: Vec<usize> = Vec::new();
        for (i, (shadow, from, to)) in spans.iter().enumerate() {
            if to.saturating_sub(*from) >= BIG_SPAN {
                keep[i] = shadow.merge_under_writes_shared(ahead, *from, *to - *from, &left, true);
            } else {
                small.push(i);
            }
        }
        if small.len() == 1 {
            let i = small[0];
            let (ref shadow, from, to) = spans[i];
            keep[i] = shadow.merge_under_writes_shared(ahead, from, to - from, &left, true);
        } else if small.len() > 1 {
            let flags: Vec<std::sync::atomic::AtomicBool> =
                (0..small.len()).map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
            crate::land::each_under(small.len(), &|j| {
                let (ref shadow, from, to) = spans[small[j]];
                if shadow.merge_under_writes_shared(ahead, from, to - from, &left, false) {
                    flags[j].store(true, Ordering::Relaxed);
                }
            });
            for (j, flag) in flags.into_iter().enumerate() {
                keep[small[j]] = flag.into_inner();
            }
        }
        let mut idx = 0usize;
        spans.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });
        return spans;
    }
    spans.retain(|(shadow, from, to)| shadow.stale_under_writes(*from, *to - *from));
    spans
}

/// How many parts of submissions, and lists, the line's thread gives to the
/// host as one (`VICTORY_JOIN_PARTS=<n>`; off by default, 1; `VICTORY_JOIN_LISTS`,
/// 48).
///
/// The idea is fxceless/victory-fork's, commit 39731795 (GPL-3.0-or-later, as
/// this): the title's lists wait for memory values, which cuts a frame into
/// some 29 parts, each prepared on its own: the write watch asked, the heaps'
/// records, the title's bytes under the flights' writes, a list that sends
/// what changed and one that compares. (Run submit-1, the dorm, 12 of 28 parts
/// joined, eight at most: the thread works 51.4 ms a frame instead of 54.8, the
/// frame is 0.6 to 3 ms shorter.) What differs here: the parts are taken
/// off one queue's entries of the line (`crate::queue`), still go to the queue
/// in calls of their own, and everything they refresh is brought up to date in
/// front of the first ([`refresh_front`], without which a later part's title
/// bytes under an earlier part's declared writes would go missing).
pub(crate) fn joins() -> (usize, usize) {
    if ahead_of_writes() { joins_asked() } else { (1, 1) }
}

fn joins_asked() -> (usize, usize) {
    static MOST: OnceLock<(usize, usize)> = OnceLock::new();
    let of = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok());
    let (parts, lists) = *MOST.get_or_init(|| {
        let (def_parts, def_lists) = if cfg!(test) {
            (1, 48)
        } else if crate::list::thin::on() {
            (24, 128)
        } else {
            (8, 48)
        };
        (of("VICTORY_JOIN_PARTS").unwrap_or(def_parts).max(1), of("VICTORY_JOIN_LISTS").unwrap_or(def_lists).max(1))
    });
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_JOIN_PARTS") {
        return (if on { 8 } else { 1 }, lists);
    }
    (parts, lists)
}

/// Whether `joinable` allows a following submission containing `Step::Copy`
/// to merge when every copy destination (expanded to 64 KiB pieces and physical
/// aliases) is disjoint from `ahead`'s reads, writes, and shader heaps
/// (`VICTORY_JOIN_COPY_SAFE=0` restores the blanket rejection).
fn join_copy_safe() -> bool {
    crate::toggled!("VICTORY_JOIN_COPY_SAFE")
}

/// Reason counters for stopping submission joining (printed when
/// `VICTORY_PROF_REFRESH=1`):
/// 0: empty, 1: folded, 2: value_wait, 3: fence_wait, 4: present/other,
/// 5: cap(parts/lists), 6: copy_conflict, 7: run_step, 8: blocked_by.
pub(crate) static JOIN_STOP: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Whether the part `next` can be prepared together with `ahead`, which goes
/// before it and has not been sent: nothing done on the CPU for it reads what
/// those give their shaders, write back or write when they are done, and it
/// changes no title memory that they read or write ([`Step::Copy`], [`Step::Run`]).
pub(crate) fn joinable<'a>(ahead: impl Iterator<Item = &'a HostList>, next: &[&HostList]) -> bool {
    let mut next_copies: Vec<(usize, usize)> = Vec::new();
    for list in next {
        for step in &list.deferred().copies {
            match step {
                Step::Run(_) => {
                    JOIN_STOP[7].fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                &Step::Copy(dst, _, len) if len > 0 => {
                    next_copies.push((dst, len));
                }
                _ => {}
            }
        }
    }
    if !next_copies.is_empty() {
        if !join_copy_safe() {
            JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if next_copies.iter().any(|&(dst, len)| crate::descriptor::in_shader_heap(dst, len)) {
            JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    let ahead: Vec<&HostList> = ahead.collect();
    let decl = declared_writes(&ahead);
    let mut other_written: Vec<(usize, usize)> = Vec::new();
    for list in &ahead {
        let deferred = list.deferred();
        other_written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
        other_written.extend(deferred.backs.iter().map(|&(_, at, [row, rows, pitch])| (at, at + rows.saturating_sub(1) * pitch + row)));
        other_written.extend(deferred.texture_backs.iter().map(crate::texback::Back::range));
        for step in &deferred.copies {
            if let Step::Placed(p) = step && p.len > 0 {
                other_written.push((p.dst, p.dst.saturating_add(p.len)));
            }
        }
    }
    let mut other_joined = Vec::new();
    join_ranges(&mut other_joined, other_written);
    let mut written: Vec<(usize, usize)> = decl.iter().flat_map(|(_, ranges)| ranges.iter().copied()).collect();
    written.extend_from_slice(&other_joined);
    let mut joined = Vec::new();
    join_ranges(&mut joined, written);
    if (!decl.is_empty() || !other_joined.is_empty()) && cross::on() {
        let (mut decl_min, mut decl_max) = (usize::MAX, 0usize);
        for (_, ranges) in &decl {
            for &(a, b) in ranges {
                decl_min = decl_min.min(a);
                decl_max = decl_max.max(b);
            }
        }
        let cross_conflict = |reader: &std::sync::Arc<crate::shadow::Shadow>, from: usize, to: usize| -> bool {
            let (r_start, r_size) = reader.span();
            let lo = from.max(r_start as usize);
            let hi = to.min((r_start + r_size) as usize);
            if lo >= hi {
                return false;
            }
            if !other_joined.is_empty() && touches(&other_joined, lo, hi) {
                return true;
            }
            if lo < decl_max && hi > decl_min {
                for (writer, ranges) in &decl {
                    if !std::sync::Arc::ptr_eq(writer, reader)
                        && ranges.iter().any(|&(a, b)| a < hi && b > lo)
                    {
                        return true;
                    }
                }
            }
            false
        };
        for list in next {
            let def = list.deferred();
            let coming_hit = def.coming_bundle.as_ref().is_some_and(|(_, cb)| {
                cb.spans.iter().any(|(shadow, from, to, _)| *from < *to && cross_conflict(shadow, *from, *to))
            });
            let hit = coming_hit
                || if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                    summary.spans.iter().any(|(shadow, from, to, ..)| cross_conflict(shadow, *from, *to))
                } else {
                    def.copies.iter().any(|step| match step {
                        Step::Refresh(shadow, at, len) if *len > 0 => cross_conflict(shadow, *at, at.saturating_add(*len)),
                        _ => false,
                    })
                };
            if hit {
                cross::note_join_cross_raw();
                JOIN_STOP[8].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
    }
    if !next_copies.is_empty() {
        const BLOCK: usize = 64 << 10;
        let mut ahead_reads: Vec<(usize, usize)> = Vec::new();
        for list in &ahead {
            let deferred = list.deferred();
            if let Some((_, cb)) = &deferred.coming_bundle {
                ahead_reads.extend(cb.spans.iter().filter(|s| s.1 < s.2).map(|s| (s.1, s.2)));
            }
            for step in &deferred.copies {
                match step {
                    Step::Refresh(_, at, len) if *len > 0 => ahead_reads.push((*at, at.saturating_add(*len))),
                    &Step::Fill(_, src, len, _) if len > 0 => ahead_reads.push((src, src.saturating_add(len))),
                    Step::Texture(staging) => {
                        let (at, len) = staging.memory();
                        if len > 0 {
                            ahead_reads.push((at, at.saturating_add(len)));
                        }
                    }
                    &Step::Plane((at, len), _) if len > 0 => ahead_reads.push((at, at.saturating_add(len))),
                    &Step::Copy(dst, src, len) if len > 0 => {
                        ahead_reads.push((src, src.saturating_add(len)));
                        ahead_reads.push((dst, dst.saturating_add(len)));
                    }
                    Step::Placed(p) if p.len > 0 => {
                        ahead_reads.push((p.src, p.src.saturating_add(p.len)));
                        ahead_reads.push((p.dst, p.dst.saturating_add(p.len)));
                    }
                    _ => {}
                }
            }
        }
        let mut reads_joined = Vec::new();
        join_ranges(&mut reads_joined, ahead_reads);
        for &(dst, len) in &next_copies {
            let lo = dst / BLOCK * BLOCK;
            let hi = dst.saturating_add(len).div_ceil(BLOCK).saturating_mul(BLOCK);
            if touches(&reads_joined, lo, hi) || touches(&joined, lo, hi) {
                JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
                return false;
            }
            for (_, others) in crate::inplace::shown_elsewhere_in(std::iter::once((lo, hi))) {
                for other in others {
                    let o_hi = other.saturating_add(BLOCK);
                    if touches(&reads_joined, other, o_hi) || touches(&joined, other, o_hi) {
                        JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                }
            }
        }
    }
    if blocked_by(&joined, next, false).is_some() {
        JOIN_STOP[8].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    true
}

/// Whether a bottom-of-pipe write of `list` meets `wait`.
pub(crate) fn will_meet(list: &HostList, wait: &crate::list::ValueWait) -> bool {
    let (address, bytes) = wait.place();
    // The last write there says.
    let deferred = list.deferred();
    let last = deferred.writes.iter().rev().find(|(at, _, n)| *at < address + bytes && address < *at + *n);
    matches!(last, Some((at, crate::queue::Written::Value(v), n)) if *at == address && *n >= bytes && wait.holds_for(*v))
}

/// Whether a submission's snapshots ([`crate::shadow::take_snapshots`]) are
/// taken on the kept threads while the submitting thread brings the copies
/// in the card's memory up to date, and waited for before anything writes
/// the copies again (`VICTORY_SNAP_BESIDE=1`; off by default: one after the
/// other on this thread). They touch other copies (no snapshots of copies
/// in the card's memory), and only read the copies' CPU sides.
fn snap_beside() -> bool {
    crate::prod_default!("VICTORY_SNAP_BESIDE")
}

/// Lists and the order they run in.
type Run<T> = (Vec<T>, Vec<usize>);

/// `order`'s first `cut` places and the rest, each with the lists they name;
/// as it was if a list is named on both sides.
fn split<T>(lists: Vec<T>, order: Vec<usize>, cut: usize) -> Result<[Run<T>; 2], Run<T>> {
    let (first, second) = order.split_at(cut);
    if first.is_empty() || second.is_empty() || first.iter().any(|i| second.contains(i)) {
        return Err((lists, order));
    }
    let behind: Vec<bool> = (0..lists.len()).map(|i| second.contains(&i)).collect();
    let place = |i: usize| behind[..i].iter().filter(|&&b| b == behind[i]).count();
    let orders = [first, second].map(|half| half.iter().map(|&i| place(i)).collect::<Vec<_>>());
    let mut halves: [Vec<T>; 2] = [Vec::new(), Vec::new()];
    for (list, behind) in lists.into_iter().zip(&behind) {
        halves[usize::from(*behind)].push(list);
    }
    let [a, b] = halves;
    let [x, y] = orders;
    Ok([(a, x), (b, y)])
}

/// A fence signal on a queue ([`late`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Whether it
/// did; if not the caller sets the fence now.
pub(crate) fn late_signal(fence: crate::object::This, value: u64) -> bool {
    if !late() {
        return false;
    }
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return false;
    }
    line.line.push(Late::Signal(crate::fence::FenceRef::retain(fence), value));
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

/// A queue stands at `wait`, which memory does not meet now ([`late`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind that
/// flight, which is the order the wait asks for. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again.
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> bool {
    if let Some(met) = late_met_known(wait) {
        return met;
    }
    settle_now(WHY_VALUE);
    wait.met()
}

/// Whether any shader, texture, or buffer readback range of `flight` overlaps `[from, to)`.
fn flight_touches(flight: &Flight, from: usize, to: usize) -> bool {
    flight
        .back
        .iter()
        .flat_map(|(_, ranges)| ranges.iter().copied())
        .chain(flight.texture_back_ranges.iter().copied())
        .chain(flight.back_copy_ranges.iter().copied())
        .any(|(lo, hi)| lo < to && from < hi)
}

/// View of a [`Late`] entry for pure evaluation of [`late_met_known`]
/// (also exercised directly by unit tests).
#[derive(Clone, Copy)]
enum LateEntry {
    Run { touches_wait: bool },
    Write(usize, crate::queue::Written, usize),
    Signal,
}

/// Evaluates [`late_met_known`] against chronological `in_hand` writes followed
/// by `items`, returning `Some(true)` if the latest write to `wait`'s slot
/// satisfies it, `Some(false)` if no flight can meet it (or the latest write
/// fails it), and `None` if an overlapping shader/texture write or unknown
/// write leaves the final value undecided until settled.
fn late_met_in(
    in_hand: &[(usize, crate::queue::Written, usize)],
    items: impl DoubleEndedIterator<Item = LateEntry>,
    written: &[(usize, usize)],
    wait: &crate::list::ValueWait,
) -> Option<bool> {
    let (address, bytes) = wait.place();
    let end = address.saturating_add(bytes);
    // Walk newest-to-oldest: the latest overlapping write or flight decides.
    for item in items.rev() {
        match item {
            LateEntry::Write(at, what, n) if at < end && address < at.saturating_add(n) => {
                return match what {
                    crate::queue::Written::Value(v) if at == address && n >= bytes => {
                        Some(wait.holds_for(v))
                    }
                    _ => None,
                };
            }
            LateEntry::Run { touches_wait: true, .. } => return None,
            _ => {}
        }
    }
    // `line.written` still covers flights currently being landed (`in_hand`),
    // whose relative order against `in_hand` writes is not retained separately.
    if touches(written, address, end) {
        return None;
    }
    for &(at, what, n) in in_hand.iter().rev() {
        if at >= end || address >= at.saturating_add(n) {
            continue;
        }
        return match what {
            crate::queue::Written::Value(v) if at == address && n >= bytes => {
                Some(wait.holds_for(v))
            }
            _ => None,
        };
    }
    Some(false)
}

/// [`late_met`] without a wait for the card; `None`: it has to be waited for.
pub(crate) fn late_met_known(wait: &crate::list::ValueWait) -> Option<bool> {
    let (address, bytes) = wait.place();
    let end = address.saturating_add(bytes);
    let met = {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return Some(false);
        }
        let entries = line.line.iter().map(|item| match item {
            Late::Run(f) => LateEntry::Run {
                touches_wait: flight_touches(f, address, end),
            },
            Late::Write(at, what, n) => LateEntry::Write(*at, *what, *n),
            Late::Signal(..) => LateEntry::Signal,
        });
        late_met_in(&line.in_hand, entries, &line.written, wait)
    };
    if met == Some(true) {
        LATE_STATS[13].fetch_add(1, Ordering::Relaxed);
    }
    met
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
pub(crate) fn settle_now(why: usize) {
    if !late() {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    host.settle(&mut submitted, why);
}

/// Title memory `[address, address + len)` is about to show other physical
/// pages: a queue's page-mapping copy, which the console runs behind the
/// work sent before it. Flights in the air ([`late`]) whose shaders may
/// write that memory land first, so that what they wrote goes to the pages
/// it was written to; landed after the remap, it went to the pages mapped
/// in their place (another resource's, which the title shows at other
/// addresses too).
///
/// Ported from Steenax6/VIctory-NVID 20315a5. From a thread of the title's
/// that holds none of our locks, as [`settle_for_fence`] is called; never
/// from the thread that lands flights, which it waits for.
pub(crate) fn land_before_remap(address: u64, len: u64) {
    if !late() || len == 0 {
        return;
    }
    let (from, to) = (address as usize, address.saturating_add(len) as usize);
    let use_relay = relay();
    let pending = {
        let line = line();
        // With `relay()`, `line.written` is NOT cleared while `line.settling` is
        // true — it keeps the union of both currently-settling flights and queued
        // flights until `relay_land` finishes writing back into title memory and
        // recomputes `line.written` (`relay_land`). Skipping unrelated `line.settling`
        // prevents 2–5 ms/frame spurious stalls on title `CopyPageMappings` threads.
        (!use_relay && line.settling) || touches(&line.written, from, to)
    };
    if !pending {
        return;
    }
    LATE_STATS[18].fetch_add(1, Ordering::Relaxed);
    if use_relay {
        // Called from a title thread that does NOT hold the submission lock: wait
        // via `sender_wait` so `victory-submit`'s `WORKING` / `CARD_CLOCK_US`
        // counters are never clobbered.
        sender_wait(|line| !touches(&line.written, from, to));
    } else {
        settle_now(WHY_SYNC);
    }
}

/// [`settle_now`] at a present, and for a fence the title blocks on.
pub(crate) fn settle_for_present() {
    settle_now(WHY_SYNC);
}
pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

/// Resets the host lists of settled flights and keeps them for reuse, as
/// a queue does for the lists it ran (`crate::list::recycle`).
fn land() {
    let landed: Vec<_> = {
        let mut line = line();
        let n = line.landed.len().saturating_sub(landed_lag());
        line.landed.drain(..n).collect()
    };
    for (lists, order) in landed {
        crate::list::recycle(lists, &order);
    }
}

/// Whether a fence's completed value shows `target` run. `u64::MAX` is not
/// a value the card reaches: it is what `GetCompletedValue` answers when the
/// device is gone.
fn fence_reached(completed: u64, target: u64) -> bool {
    completed != u64::MAX && completed >= target
}

/// What [`wait_host_fence`] says when `target` was not reached. A lost
/// device is named as such: its fences all read `u64::MAX`, and printed as
/// a value (`fence 18446744073709551615 did not reach 312701`) it read as
/// an underflow of ours (#972). Why it was lost, hung or reset, is not asked
/// here: [`fail`] adds the device's removal reason to the same line
/// (`; device removed: ... (0x887A0006)`).
fn fence_short(context: &str, completed: u64, target: u64) -> String {
    if completed == u64::MAX {
        format!("{context}: the device was lost before fence value {target} was reached (once it is, every fence reads u64::MAX)")
    } else {
        format!("{context}: fence {completed} did not reach {target}")
    }
}

/// Waits for `target` on `fence` and reports what went wrong instead of
/// carrying on: a failed wait used to fall through to the landing step with
/// nothing run, settling flights off an unsent fence value, and a lost
/// device (a completed value of `u64::MAX`) made every wait pass at once.
///
/// # Safety
///
/// `event` is the calling thread's own, never closed while it waits.
unsafe fn wait_host_fence(fence: &ID3D12Fence, target: u64, event: HANDLE, context: &str) {
    // SAFETY: the caller's fence and event, alive for the whole wait.
    if let Err(e) = unsafe { fence.SetEventOnCompletion(target, event) } {
        fail(format_args!(
            "{context}: SetEventOnCompletion({target}) failed: {e}"
        ));
    }
    let status = unsafe { WaitForSingleObject(event, INFINITE) };
    if status != WAIT_OBJECT_0 {
        fail(format_args!("{context}: fence wait failed: {status:?}"));
    }
    let completed = unsafe { fence.GetCompletedValue() };
    if !fence_reached(completed, target) {
        fail(format_args!("{}", fence_short(context, completed, target)));
    }
}

/// The thread that settles the flights once the card has run them all
/// ([`late`]): without it a bottom-of-pipe write would reach the title only
/// at the next call that settles, and a title thread that polls such a
/// value while the submitting thread waits for that thread would never
/// see it.
fn late_helper() {
    crate::cores::keep_on_fast_cores("victory-late-wait");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        tracing::warn!("no event for the thread that settles submissions sent ahead");
        return;
    };
    loop {
        let target = {
            let mut line = line();
            loop {
                if line.poke {
                    line.poke = false;
                    break None;
                }
                // (With the relay the flights are another thread's.)
                if !relay() && !line.line.is_empty() && !line.settling {
                    break Some(line.target);
                }
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(target) = target else {
            let mut helping = crate::timeline::span("helper: landed lists reset and given back");
            land();
            helping.next("helper: looking at what queues hold");
            crate::queue::release_held(false);
            continue;
        };
        // The card first, without the submission lock: the submitting
        // thread prepares and sends meanwhile.
        #[cfg(feature = "diagnostics")]
        let _card = crate::timeline::card_wait(Some(target));
        // SAFETY: our fence and event.
        unsafe { wait_host_fence(&host.fence, target, event, "late helper") };
        {
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            // Something newer went up meanwhile: the card is waited for
            // again, the submitting thread is not held up for it.
            if line().target != target {
                continue;
            }
            host.settle(&mut submitted, WHY_CARD_DONE);
        }
        land();
        crate::queue::release_held(false);
    }
}

/// Starts the threads of [`late`], once: the one that settles flights when
/// the card has run them and looks at what queues hold, and with [`relay`]
/// the one that lands flights.
fn late_threads() {
    static HELPER: std::sync::Once = std::sync::Once::new();
    HELPER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-late-wait".into()).spawn(late_helper) {
            tracing::warn!(error = %e, "no thread to settle submissions sent ahead: they are settled by the calls that follow");
        }
        tracing::info!(
            most = late_most(),
            "submissions are sent to the card without a wait for each (VICTORY_LATE_WAIT=1)"
        );
        if relay() {
            // Without it nothing would ever land.
            if let Err(e) = std::thread::Builder::new().name("victory-relay".into()).spawn(relay_worker) {
                fail(format_args!("no thread to land submissions sent ahead (VICTORY_RELAY=1): {e}"));
            }
            tracing::info!(
                exact = relay_exact(),
                "what shaders wrote is copied back by a thread of its own, beside the submitting thread (VICTORY_RELAY=1)"
            );
        }
    });
}

/// With [`relay`]: waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    let was_working = working(false);
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span(match why {
        WHY_SYNC => "waiting for landings: everything (a present, the sweep)",
        WHY_VALUE => "waiting for landings: a memory value",
        WHY_STALE => "waiting for landings: title memory changed under shader writes",
        WHY_READ => "waiting for landings: title memory read",
        WHY_MOST => "waiting for landings: lists in the air",
        WHY_FENCE => "waiting for landings: a blocking fence wait",
        _ => "waiting for landings: another reason",
    });
    while !done(&line) {
        // Nothing left to land: no landing would wake this again (a range
        // still pending that no flight in the line holds). The caller
        // falls back to its own settle.
        if line.line.is_empty() && !line.settling {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            RELAY_IDLE_WAITS.fetch_add(1, Ordering::Relaxed);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(why, "a wait for landings found the line empty and its wait not met; given up (counted in idle waits)");
            }
            break;
        }
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
    if why == WHY_READ {
        let kind = READ_KIND.with(std::cell::Cell::take);
        if kind < READ_KINDS.len() {
            READ_WAITED[kind].fetch_add(us, Ordering::Relaxed);
        }
    } else {
        READ_KIND.with(|k| k.set(usize::MAX));
    }
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    blamed(why, us);
}

/// As [`relay_wait`], for [`sender`], which does not hold the submission
/// lock: the wait alone. None of that thread's counts are touched, which are
/// the lock holder's and may be moving on its thread at this moment: whether
/// it works or stands ([`WORKING`], the card's clock), the settles and their
/// waits by reason ([`LATE_STATS`], `LATE_WAITED`), the frame line's wait for
/// the card (`SUBMISSION_US`), and what the lock holder last named as the
/// memory it waits for (`blamed`). The sender's wait has its own count
/// ([`SEND_STATS`]).
fn sender_wait(done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    let _waiting = crate::timeline::span("waiting for landings: lists in the air");
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`relay`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
struct RelayFetch {
    list: Prelude,
    /// With [`relay_copy`]: the card's copy queue, which `list` is for.
    queue: Option<ID3D12CommandQueue>,
    fence: ID3D12Fence,
    event: HANDLE,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Buffer, mapping, bytes.
    buffer: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    buffer_large_at: u64,
    /// Pieces caught while a later flight was writing them.
    suspects: torn::Suspects,
    /// What earlier fetches brought of flights not landed yet.
    had: crate::land::Had,
}

fn relay_timing() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_RELAY_TIMING").is_some_and(|v| v == "1")
    });
    *ON
}

/// The thread that lands flights ([`relay`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists and looking at what queues hold are left to [`late_helper`].
fn relay_worker() {
    crate::cores::keep_background_on_fast_cores("victory-relay");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead (VICTORY_RELAY=1)"));
    };
    let mut fetch: Option<RelayFetch> = None;
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let fences: Vec<Option<u64>> = line
                    .line
                    .iter()
                    .map(|l| match l {
                        Late::Run(flight) => Some(flight.fence),
                        _ => None,
                    })
                    .collect();
                // SAFETY: a plain query.
                let completed = unsafe { host.fence.GetCompletedValue() };
                let n = landable(&fences, completed);
                if n == 0 {
                    // The first thing is a flight the card has not run.
                    break Err(fences[0].unwrap_or(0));
                }
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.taking = n as u64;
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                if card_steps::stage() > 0 || cross::on() {
                    line.landing = card_steps::writers(&items);
                }
                break Ok(items);
            }
        };
        match next {
            Ok(items) => host.relay_land(items, &mut fetch),
            Err(target) => {
                let waiting = std::time::Instant::now();
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(Some(target));
                // SAFETY: the host's fence and this thread's event.
                unsafe { wait_host_fence(&host.fence, target, event, "relay") };
                let fence_us = waiting.elapsed().as_micros() as u64;
                RELAY_STATS[2].fetch_add(fence_us, Ordering::Relaxed);
                if fence_us >= 5_000 && relay_timing() {
                    tracing::info!(target, fence_us, "slow relay fence wait");
                }
            }
        }
    }
}

/// [`relay`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards). In two steps:
/// what is to be looked through and what of it differs ([`RelayBack::look`],
/// which needs nothing that the fetch from the card's memory brings), and
/// the merge.
struct RelayBack {
    work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    found: Option<Vec<Vec<(usize, usize)>>>,
}

fn relay_hand_back(back: &[Declared]) -> RelayBack {
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    RelayBack { work, found: None }
}

impl RelayBack {
    /// Looks the ranges through, once; its time counts as `stat`.
    fn look(&mut self, stat: usize) {
        if self.work.is_empty() || self.found.is_some() {
            return;
        }
        let scanning = std::time::Instant::now();
        // Looked through without a lock: a piece that changes meanwhile (a
        // later flight writing, the title's bytes going in) is found now or
        // by that flight's landing, and the merge looks again under the
        // lock.
        self.found = Some(crate::shadow::find_all(&self.work));
        crate::land::spent(stat, scanning);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    }

    /// What differs goes into title memory.
    fn merge(mut self) {
        use crate::land;
        self.look(land::stat::SCAN);
        let Some(found) = self.found else {
            return;
        };
        let merging = std::time::Instant::now();
        let mut written: Vec<u64> = Vec::new();
        if land::on() {
            // Pieces in the same block of title memory in one job, in order.
            let pieces: Vec<(usize, usize, usize)> =
                found.iter().enumerate().flat_map(|(i, found)| found.iter().map(move |&(at, n)| (i, at, n))).collect();
            let start = |i: usize| self.work[i].0.span().0 as usize;
            let mut order: Vec<usize> = (0..pieces.len()).collect();
            order.sort_by_key(|&p| (start(pieces[p].0) + pieces[p].1) / crate::land::BLOCK);
            let cut: Vec<(usize, usize)> = order.iter().map(|&p| (start(pieces[p].0) + pieces[p].1, pieces[p].2)).collect();
            let jobs = land::jobs(&cut);
            let put: Vec<std::sync::atomic::AtomicU64> = self.work.iter().map(|_| Default::default()).collect();
            let job_notes: Vec<std::sync::Mutex<land::Notes>> = (0..jobs.len()).map(|_| std::sync::Mutex::new(land::Notes::default())).collect();
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                let mut notes = land::Notes::default();
                for &p in &order[jobs[j].clone()] {
                    let (i, at, n) = pieces[p];
                    put[i].fetch_add(self.work[i].0.land_back(at, n, &mut notes), Ordering::Relaxed);
                }
                *job_notes[j].lock().unwrap_or_else(|e| e.into_inner()) = notes;
                land::spent(land::stat::BACK_ALL, working);
            });
            let mut merged_notes = land::Notes::default();
            for slot in job_notes {
                merged_notes.extend_from(slot.into_inner().unwrap_or_else(|e| e.into_inner()));
            }
            merged_notes.flush();
            land::count(land::stat::JOBS, jobs.len() as u64);
            written.extend(put.iter().map(|p| p.load(Ordering::Relaxed)));
        } else {
            let (mut now, mut title) = (Vec::new(), Vec::new());
            for ((shadow, ..), found) in self.work.iter().zip(found) {
                let merge = |(at, n)| shadow.relay_merge(at, n, &mut now, &mut title) as u64;
                written.push(found.into_iter().map(merge).sum());
            }
        }
        land::spent(land::stat::BACK, merging);
        for ((_, from, to), written) in self.work.iter().zip(written) {
            COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written as usize);
            let _ = (from, to);
        }
    }
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let sends: Vec<f64> = SEND_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if sends[0] > 0.0 || split_send() {
        tracing::info!(
            "the thread that sends prepared submissions, per frame (VICTORY_SUBMIT_SPLIT): {:.1} sent, it worked {:.1} ms, \
             {:.1} of them waiting for landings; other submissions waited {:.1} ms for it",
            sends[0],
            sends[1] / 1000.0,
            sends[2] / 1000.0,
            sends[3] / 1000.0
        );
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles ({:.1} flights each time), {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1} (pages remapped under flights' writes {:.1}), the card had run them {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         a texture {:.1}), a step of ours {:.1}, {} lists in the air {:.1}, \
         a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights",
        s[0],
        s[1],
        if s[1] > 0.0 { s[11] / s[1] } else { 0.0 },
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[18],
        s[WHY_CARD_DONE],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        late_most(),
        s[WHY_MOST],
        s[WHY_FENCE],
        s[13],
        s[14],
    );
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::info!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             the card had run them {:.1}, a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, a blocking fence wait {:.1}, \
             a reason with no place of its own: {:.1} and {:.1} (a wait that landed outside the WHY_ places above; \
             they were counted in the total but never named until now)",
            w[WHY_SYNC],
            w[WHY_CARD_DONE],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_FENCE],
            w[0],
            w[1],
        );
        let reads: Vec<f64> = READ_WAITED.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        let named: f64 = reads.iter().sum();
        tracing::info!(
            "of the title memory read wait, per frame, by what was read: {} ({} in all, against {:.1} ms for why read)",
            READ_KINDS
                .iter()
                .zip(&reads)
                .map(|(name, ms)| format!("{name} {ms:.1} ms"))
                .collect::<Vec<_>>()
                .join(", "),
            format!("{named:.1} ms"),
            w[WHY_READ],
        );
    }
    if relay() {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "the relay per frame (VICTORY_RELAY=1): {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        let idle = RELAY_IDLE_WAITS.load(Ordering::Relaxed);
        if idle > 0 {
            tracing::info!("waits for landings given up with nothing left to land: {idle} since the start");
        }
        {
            let private_mib = crate::shadow::PRIVATE_CPU_BYTES.load(Ordering::Relaxed) >> 20;
            if private_mib != 0 {
                tracing::info!(private_mib, "CPU mirrors in pageable process memory");
            }
            let t: Vec<f64> = send::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::info!(
                "bytes of submissions' own sent up per frame: {:.1} MB in {:.0} runs, {:.0} words in scatters; {:.2} ms \
                 taking them out of the CPU sides",
                t[0] / (1 << 20) as f64,
                t[1],
                t[2],
                t[3] / 1000.0,
            );
        }
        let t: Vec<f64> = torn::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        if t[0] > 0.0 {
            tracing::info!(
                "fetched pieces checked per frame (VICTORY_FETCH_CHECK): {:.1}, of which {:.2} were not what their flight ended                  with (caught while a later flight was at them, or title bytes went up meanwhile); {:.2} were found whole when                  fetched again",
                t[0],
                t[1],
                t[2],
            );
        }
    }
    crate::land::log(frames);
    {
        let t: Vec<f64> = place::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        let constants = place::CONSTANTS.swap(0, Ordering::Relaxed) as f64 / frames;
        tracing::info!(
            "title buffer copies at their place in the lists, per frame: {:.1} of {:.1} KB, {:.1} of them out \
             of what shaders wrote; {:.2} copies into textures out of what shaders wrote; {:.1} constants read in place",
            t[0],
            t[1] / 1024.0,
            t[2],
            t[3],
            constants,
        );
    }
    place::log_narrow(frames);
    card_steps::log(frames);
    cross::log(frames);
    crate::barstat::log(frames);
    crate::port::log(frames);
    crate::port_cbv::log(frames);
    crate::picked::log(frames);
    #[cfg(feature = "diagnostics")]
    log_blame(frames);
    if late_exact() {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::info!(
            "title bytes put in under flights' shader writes per frame (VICTORY_LATE_WAIT=2): {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}

pub(crate) mod aside;
mod frame_log;
#[cfg(test)]
#[path = "../tests/unit/host/bus.rs"]
mod bus;
mod card_steps;
mod cross;
#[cfg(feature = "diagnostics")]
pub(crate) mod indirects;
mod font;
pub mod hud;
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
        let list = self.make_list();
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

    fn make_list(&self) -> windows::core::Result<HostList> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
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
            let meter = crate::cardmeter::begin(&list, crate::cardmeter::Kind::Lists).raw();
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
                list6,
                list7,
                deferred: Mutex::default(),
                scratch: Mutex::default(),
                shared_scratch: Mutex::new(Scratch::shared()),
                states: Mutex::default(),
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
                reset_gen: std::sync::atomic::AtomicU64::new(next_epoch()),
                refresh_gen: std::sync::atomic::AtomicU64::new(next_epoch()),
                has_pending_writes: std::sync::atomic::AtomicBool::new(false),
                batch_write_state: std::sync::atomic::AtomicU8::new(0),
                title_calls: std::sync::atomic::AtomicU64::new(0),
                has_placed: std::sync::atomic::AtomicBool::new(false),
                upscale: std::sync::atomic::AtomicU64::new(0),
                hudless: std::sync::atomic::AtomicU64::new(0),
                left_open: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
                mesh_bound: std::sync::atomic::AtomicBool::new(false),
                rests: std::sync::atomic::AtomicU64::new(0),
                _alive: Counted::new(),
                meter: AtomicU32::new(meter),
                pipeline_meter: AtomicU32::new(u32::MAX),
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
                    state: Mutex::new((0, None)),
                    sent: std::sync::Condvar::new(),
                })
            })
            .as_ref()?;
        WATCH.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("victory-card-clock".into()).spawn(move || card_clock_watch(clock)) {
                tracing::warn!(error = %e, "no thread for the card's clock: the frame line's idle times stay 0");
            }
        });
        Some(clock)
    }

    /// Lists of ours just went to the queue: the clock's signal goes
    /// behind them, and an idle stretch of the card, if one was under way,
    /// ends here ([`CARD_CLOCK_US`]).
    fn card_sent(&self) {
        let Some(clock) = self.card_clock() else {
            return;
        };
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        // Invalidate an older observation even if the new signal fails. The watcher can
        // only open the next gap after observing this value with no later send.
        state.0 += 1;
        let target = state.0;
        // SAFETY: our queue and the clock's fence.
        let _ = unsafe { self.queue.Signal(&clock.fence, target) };
        if let Some((since, worked_then)) = state.1.take() {
            crate::timeline::point("queue empty interval ends", target);
            let idle_us = since.elapsed().as_micros() as u64;
            CARD_CLOCK_US[0].fetch_add(idle_us, Ordering::Relaxed);
            HUD_CARD_IDLE_US.fetch_add(idle_us, Ordering::Relaxed);
            CARD_CLOCK_US[1].fetch_add(worked().saturating_sub(worked_then), Ordering::Relaxed);
        }
        drop(state);
        clock.sent.notify_one();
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
        let (jobs, jobs_data) = self.upload_buffer_own(JOBS).ok_or_else(windows::core::Error::empty)?;
        name(&jobs, || "card compare batch jobs".into());
        let (check_jobs, check_jobs_data) = self.upload_buffer_own(JOBS).ok_or_else(windows::core::Error::empty)?;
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

#[derive(PartialEq, Eq)]
struct CheckBatchKey {
    buf_gpu: u64,
    before_gpu: u64,
    skew: u32,
    size: u32,
    mode: u32,
}

struct CheckEntry {
    buf_gpu: u64,
    before_gpu: u64,
    span: crate::shadow::CardSpan,
    hash_size: u32,
    at: u32,
    mode: u32,
}

// SAFETY: `ID3D12Resource` is free-threaded COM.
unsafe impl Send for CheckEntry {}

struct CheckJob {
    check: Prelude,
    entries: Vec<CheckEntry>,
    groups: Vec<(CheckBatchKey, Option<(u32, u32)>, Vec<usize>)>,
    /// Reserved start 8-byte slot in `shared.check_jobs` when dispatching all
    /// `entries` through 12-slot [`CARD_COMPARE_MULTI_SM6`].
    multi_first_slot: Option<u32>,
    /// Deduplicated `(shadow.buffer, before_buffer)` pairs for targeted Enhanced
    /// buffer barriers (`None` when > 32 unique buffers -> scoped global fallback).
    barrier_bufs: Option<(Vec<ID3D12Resource>, Vec<ID3D12Resource>)>,
    at_start: u32,
    at_end: u32,
    range_count: usize,
}

// SAFETY: `Prelude` and `CheckEntry` hold free-threaded COM objects uniquely owned by this job.
unsafe impl Send for CheckJob {}

struct CheckDone {
    recorded: windows::core::Result<ID3D12CommandList>,
    check: Prelude,
    #[cfg(feature = "diagnostics")]
    check_wbi: u32,
}

// SAFETY: D3D12 COM objects are free-threaded and uniquely owned.
unsafe impl Send for CheckDone {}

fn record_check_job(job: CheckJob) -> CheckDone {
    let CheckJob {
        check,
        entries,
        groups,
        multi_first_slot,
        barrier_bufs,
        at_start,
        at_end,
        range_count,
    } = job;
    let Some(shared) = CARD_SHARED.get() else {
        return CheckDone {
            recorded: Err(windows::core::Error::empty()),
            check,
            #[cfg(feature = "diagnostics")]
            check_wbi: 0,
        };
    };
    let (allocator, list) = &check;
    #[cfg(feature = "diagnostics")]
    let mut check_wbi = 0u32;
    // SAFETY: the list's last run finished (its submission was waited for, and
    // it came back after that); live buffers; `shared` is `OnceLock` read-only
    // and `check_jobs` slices are disjoint per in-flight plan.
    let recorded = unsafe {
        (|| -> windows::core::Result<ID3D12CommandList> {
            allocator.Reset()?;
            list.Reset(allocator, None)?;
            #[cfg(feature = "diagnostics")]
            let wbi_tok = {
                let tok = wbi::begin_standalone(list, || {
                    format!("card_check ranges={range_count}")
                });
                check_wbi = tok.0;
                tok
            };
            #[cfg(not(feature = "diagnostics"))]
            let _ = range_count;
            let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Check);
            // Synchronize prior shading/copy writes to `shadow.buffer`, `before`,
            // and `shared.differs_vram` into `card_check`'s compute dispatches.
            // Prefer per-buffer Enhanced barriers so unrelated graphics/compute
            // pipelines and caches stay hot; fall back to a stage/access-scoped
            // Enhanced global barrier if > 32 unique shadows, or legacy global UAV
            // only if Enhanced Barriers are unavailable.
            let enhanced_list7 = if host().is_some_and(place::enhanced_barriers) && place::narrow_access() {
                list.cast::<ID3D12GraphicsCommandList7>().ok()
            } else {
                None
            };
            if let Some(ref list7) = enhanced_list7 {
                if let Some((ref shadow_bufs, ref before_bufs)) = barrier_bufs {
                    let mut bars: Vec<D3D12_BUFFER_BARRIER> =
                        Vec::with_capacity(shadow_bufs.len() + before_bufs.len() + 1);
                    for buf in shadow_bufs {
                        bars.push(D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY,
                            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                                | D3D12_BARRIER_ACCESS_COPY_DEST,
                            AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                            // SAFETY: non-owning borrow inside `ManuallyDrop`; `shadow_bufs`
                            // owns `buf` across this `Barrier` call.
                            pResource: std::mem::transmute_copy(buf),
                            Offset: 0,
                            Size: u64::MAX,
                        });
                    }
                    for buf in before_bufs {
                        bars.push(D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            // SAFETY: non-owning borrow inside `ManuallyDrop`; `before_bufs`
                            // owns `buf` across this `Barrier` call.
                            pResource: std::mem::transmute_copy(buf),
                            Offset: 0,
                            Size: u64::MAX,
                        });
                    }
                    bars.push(D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_COPY,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                            | D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        // SAFETY: non-owning borrow inside `ManuallyDrop`; `shared` is `'static`.
                        pResource: std::mem::transmute_copy(&shared.differs_vram),
                        Offset: 0,
                        Size: u64::MAX,
                    });
                    crate::barstat::enhanced(0, bars.len(), 0);
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: bars.len() as u32,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: bars.as_ptr(),
                        },
                    }]);
                } else {
                    let g = [D3D12_GLOBAL_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS | D3D12_BARRIER_ACCESS_COPY_DEST,
                        AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    }];
                    crate::barstat::enhanced(1, 0, 0);
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_GLOBAL,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pGlobalBarriers: g.as_ptr(),
                        },
                    }]);
                }
            } else {
                let barrier = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER::default()),
                    },
                };
                crate::barstat::rb(list, &[barrier]);
            }
            let differs_gpu = shared.differs_vram.GetGPUVirtualAddress();
            let jobs_gpu = shared.check_jobs.0.GetGPUVirtualAddress();
            if let (Some((m_root, m_pso)), Some(mut cur_slot)) = (shared.multi.as_ref(), multi_first_slot) {
                let mut by_buf: Vec<(u64, u64, Vec<usize>)> = Vec::new();
                for (idx, e) in entries.iter().enumerate() {
                    if let Some((_, _, idxs)) = by_buf
                        .iter_mut()
                        .find(|(b, h, _)| *b == e.buf_gpu && *h == e.before_gpu)
                    {
                        idxs.push(idx);
                    } else {
                        by_buf.push((e.buf_gpu, e.before_gpu, vec![idx]));
                    }
                }
                list.SetComputeRootSignature(m_root);
                list.SetPipelineState(m_pso);
                list.SetComputeRootShaderResourceView(1, jobs_gpu);
                list.SetComputeRootUnorderedAccessView(2, differs_gpu);
                for chunk in by_buf.chunks(CARD_MULTI_SLOTS) {
                    let (pad_buf, pad_before) = (chunk[0].0, chunk[0].1);
                    for s in 0..CARD_MULTI_SLOTS {
                        let (buf_gpu, before_gpu) = chunk
                            .get(s)
                            .map_or((pad_buf, pad_before), |&(b, h, _)| (b, h));
                        list.SetComputeRootShaderResourceView(3 + s as u32, buf_gpu);
                        list.SetComputeRootUnorderedAccessView(15 + s as u32, before_gpu);
                    }
                    let start_slot = cur_slot;
                    let mut out = (shared.check_jobs.1 as *mut [u32; 2])
                        .add(start_slot as usize)
                        .cast::<[u32; 4]>();
                    let mut chunk_pieces = 0u32;
                    for (s, (_, _, idxs)) in chunk.iter().enumerate() {
                        for &idx in idxs {
                            let e = &entries[idx];
                            debug_assert!(e.span.skew < (1 << 24));
                            let meta = (s as u32) | ((e.mode & 3) << 4) | (e.span.skew << 8);
                            for p in 0..e.span.pieces {
                                out.write([e.span.first + p, (e.at + p) * 4, e.hash_size, meta]);
                                out = out.add(1);
                                chunk_pieces += 1;
                            }
                        }
                    }
                    if chunk_pieces > 0 {
                        let dispatches = card_multi_pass(list, start_slot, chunk_pieces);
                        CARD_PASSES[2].fetch_add(dispatches, Ordering::Relaxed);
                        cur_slot += chunk_pieces * 2;
                    }
                }
            } else {
                let mut bound_batch: Option<bool> = None;
                let mut last_bound = (0u64, 0u64);
                for (key, batch_pieces, indices) in groups {
                    if let Some((total_pieces, first_job)) = batch_pieces {
                        if bound_batch != Some(true) {
                            list.SetComputeRootSignature(&shared.batch_root);
                            list.SetPipelineState(&shared.batch_pso);
                            list.SetComputeRootShaderResourceView(2, jobs_gpu);
                            list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                            bound_batch = Some(true);
                            last_bound = (0, 0);
                        }
                        if last_bound != (key.buf_gpu, key.before_gpu) {
                            list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                            list.SetComputeRootUnorderedAccessView(3, key.before_gpu);
                            last_bound = (key.buf_gpu, key.before_gpu);
                        }
                        let mut out = (shared.check_jobs.1 as *mut [u32; 2]).add(first_job as usize);
                        for idx in indices {
                            let e = &entries[idx];
                            for p in 0..e.span.pieces {
                                out.write([e.span.first + p, (e.at + p) * 4]);
                                out = out.add(1);
                            }
                        }
                        let dispatches = card_batch_pass(list, key.skew, key.size, first_job, total_pieces, key.mode);
                        CARD_PASSES[2].fetch_add(dispatches, Ordering::Relaxed);
                    } else {
                        if bound_batch != Some(false) {
                            list.SetComputeRootSignature(&shared.root);
                            list.SetPipelineState(&shared.pso);
                            list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                            bound_batch = Some(false);
                            last_bound = (0, 0);
                        }
                        if last_bound != (key.buf_gpu, key.before_gpu) {
                            list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                            list.SetComputeRootUnorderedAccessView(2, key.before_gpu);
                            last_bound = (key.buf_gpu, key.before_gpu);
                        }
                        for idx in indices {
                            let e = &entries[idx];
                            card_pass(list, &e.span, key.size, e.at, key.mode);
                            CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            if at_end > at_start {
                let byte_off = u64::from(at_start) * 4;
                let byte_len = u64::from(at_end - at_start) * 4;
                if let Some(ref list7) = enhanced_list7 {
                    let b = [D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        SyncAfter: D3D12_BARRIER_SYNC_COPY,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        // SAFETY: non-owning borrow inside `ManuallyDrop`; `shared` is `'static`.
                        pResource: std::mem::transmute_copy(&shared.differs_vram),
                        Offset: 0,
                        Size: u64::MAX,
                    }];
                    crate::barstat::enhanced(0, 1, 0);
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: b.as_ptr(),
                        },
                    }]);
                    list.CopyBufferRegion(&shared.differs.0, byte_off, &shared.differs_vram, byte_off, byte_len);
                } else {
                    crate::barstat::rb(list, &[transition(
                        &shared.differs_vram,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    list.CopyBufferRegion(&shared.differs.0, byte_off, &shared.differs_vram, byte_off, byte_len);
                    crate::barstat::rb(list, &[transition(
                        &shared.differs_vram,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COMMON,
                    )]);
                }
            }
            crate::cardmeter::end(list, timed);
            #[cfg(feature = "diagnostics")]
            wbi::end_standalone(list, wbi_tok, "card_check");
            list.Close()?;
            list.cast()
        })()
    };
    CheckDone {
        recorded,
        check,
        #[cfg(feature = "diagnostics")]
        check_wbi,
    }
}

struct CheckWorkerState {
    asked: u64,
    done: u64,
    job: Option<CheckJob>,
    result: Option<CheckDone>,
}

static CHECK_WORKER: (Mutex<CheckWorkerState>, std::sync::Condvar) = (
    Mutex::new(CheckWorkerState {
        asked: 0,
        done: 0,
        job: None,
        result: None,
    }),
    std::sync::Condvar::new(),
);

struct RecordingCheck(Option<u64>);

impl RecordingCheck {
    fn finish(mut self) -> Option<CheckDone> {
        let mine = self.0.take()?;
        let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
        while st.done < mine {
            st = CHECK_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.result.take()
    }
}

impl Drop for RecordingCheck {
    fn drop(&mut self) {
        if let Some(mine) = self.0.take() {
            let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            while st.done < mine {
                st = CHECK_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            let _ = st.result.take();
        }
    }
}

enum CheckFlight {
    Async(RecordingCheck),
    Inline(Box<CheckDone>),
}

impl CheckFlight {
    fn finish(self) -> Option<CheckDone> {
        match self {
            CheckFlight::Async(r) => r.finish(),
            CheckFlight::Inline(d) => Some(*d),
        }
    }
}

fn begin_record_check(job: CheckJob) -> CheckFlight {
    static STARTED: std::sync::Once = std::sync::Once::new();
    static THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    STARTED.call_once(|| {
        let made = std::thread::Builder::new()
            .name("victory-check".into())
            .spawn(|| {
                crate::cores::keep_helper_on_fast_cores("victory-check");
                let mut priority = crate::cores::Priority::new();
                let mut seen = 0u64;
                loop {
                    let job = {
                        let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                        while st.asked == seen {
                            st = CHECK_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        seen = st.asked;
                        st.job.take()
                    };
                    priority.keep();
                    let result = job.map(record_check_job);
                    let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                    st.result = result;
                    st.done = seen;
                    CHECK_WORKER.1.notify_all();
                }
            })
            .is_ok();
        THREAD.store(made, Ordering::Release);
    });
    if !THREAD.load(Ordering::Acquire) {
        return CheckFlight::Inline(Box::new(record_check_job(job)));
    }
    let mine = {
        let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
        st.job = Some(job);
        st.result = None;
        st.asked += 1;
        let m = st.asked;
        CHECK_WORKER.1.notify_one();
        m
    };
    CheckFlight::Async(RecordingCheck(Some(mine)))
}

struct PreparedCheck {
    ranges: Vec<CardRange>,
    flight: Option<CheckFlight>,
    out_counted: bool,
}

impl Host {
    /// Prepares the post-submission `card_check` compare ranges, reserves
    /// `differs` / `check_jobs` slots under a single `CARD_WORK` lock, and
    /// launches `victory-check` to record the compare command list in parallel
    /// with `send::take` and `card_sync`.
    fn prepare_card_check(
        &self,
        declared: &[Declared],
        looked: &[crate::picked::Range],
        synced: &[(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)],
        flown: bool,
    ) -> Option<PreparedCheck> {
        use std::sync::Arc;
        let shared = CARD_SHARED.get()?;
        let mut prepared_ranges: Vec<(Arc<crate::shadow::Shadow>, usize, usize, crate::shadow::CardSpan, bool, bool)> = Vec::new();
        for (shadow, ranges) in declared {
            let mut sorted = ranges.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            let twin = shadow.card_has_before();
            for (from, to) in spans {
                let Some(span) = shadow.card_span(from, to) else {
                    continue;
                };
                prepared_ranges.push((shadow.clone(), from, to, span, twin, false));
            }
        }
        let _ = synced;
        for (shadow, from, len) in looked {
            let twin = shadow.card_has_before();
            if twin && let Some(span) = shadow.card_span(*from, from + len) {
                prepared_ranges.push((shadow.clone(), *from, from + len, span, true, true));
            }
        }
        let jobs_cap = (shared.check_jobs.2 / 8) as u32;
        let mut ranges: Vec<CardRange> = Vec::with_capacity(prepared_ranges.len());
        let mut entries: Vec<CheckEntry> = Vec::new();
        let mut groups: Vec<(CheckBatchKey, Option<(u32, u32)>, Vec<usize>)> = Vec::new();
        let mut multi_first_slot: Option<u32> = None;
        let mut seen_shadow_ptrs: Vec<usize> = Vec::new();
        let mut barrier_shadows: Vec<ID3D12Resource> = Vec::new();
        let mut barrier_befores: Vec<ID3D12Resource> = Vec::new();
        let mut barrier_overflow = false;
        let check_setup = {
            let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
            let work = work.as_mut()?;
            let at_start = work.taken;
            let mut at = at_start;
            let mut any_compared = false;
            for (shadow, from, to, span, twin, picked_range) in prepared_ranges {
                let fits = u64::from(at + span.pieces) * 4 <= shared.differs.2;
                if picked_range && !fits {
                    continue;
                }
                let compared = twin && fits;
                if compared && span.pieces > 0
                    && let Some(before_gpu) = shadow.card_before_gpu()
                {
                    if !barrier_overflow {
                        let raw = shadow.buffer.as_raw() as usize;
                        if !seen_shadow_ptrs.contains(&raw) {
                            if seen_shadow_ptrs.len() >= 32 {
                                barrier_overflow = true;
                                barrier_shadows.clear();
                                barrier_befores.clear();
                            } else if let Some(before_buf) = shadow.card_before_buffer() {
                                seen_shadow_ptrs.push(raw);
                                barrier_shadows.push(shadow.buffer.clone());
                                barrier_befores.push(before_buf.clone());
                            } else {
                                barrier_overflow = true;
                                barrier_shadows.clear();
                                barrier_befores.clear();
                            }
                        }
                    }
                    let hash_size = shadow.card_hash_size() as u32;
                    let mode = if flown && !picked_range { 2 } else { 1 };
                    entries.push(CheckEntry {
                        buf_gpu: shadow.buffer_gpu(),
                        before_gpu,
                        span,
                        hash_size,
                        at,
                        mode,
                    });
                }
                ranges.push(CardRange {
                    shadow,
                    declared: (from, to),
                    span,
                    at,
                    compared,
                    picked: picked_range,
                });
                if compared {
                    at += span.pieces;
                    any_compared = true;
                }
            }
            work.taken = at;
            work.out += 1;
            if any_compared {
                let mut raw_groups: Vec<(CheckBatchKey, u64, Vec<usize>)> = Vec::new();
                let mut total_pieces_all = 0u64;
                for (idx, e) in entries.iter().enumerate() {
                    total_pieces_all += u64::from(e.span.pieces);
                    let key = CheckBatchKey {
                        buf_gpu: e.buf_gpu,
                        before_gpu: e.before_gpu,
                        skew: e.span.skew,
                        size: e.hash_size,
                        mode: e.mode,
                    };
                    if let Some((_, pieces, indices)) = raw_groups.iter_mut().find(|(k, _, _)| *k == key) {
                        *pieces += u64::from(e.span.pieces);
                        indices.push(idx);
                    } else {
                        raw_groups.push((key, u64::from(e.span.pieces), vec![idx]));
                    }
                }
                let try_multi = shared.multi.is_some()
                    && card_compare_multi()
                    && raw_groups.len() >= 2
                    && total_pieces_all > 0;
                if try_multi
                    && let Some(need_slots) = u32::try_from(total_pieces_all).ok().and_then(|t| t.checked_mul(2))
                    && need_slots <= jobs_cap.saturating_sub(work.check_jobs_taken)
                {
                    multi_first_slot = Some(work.check_jobs_taken);
                    work.check_jobs_taken += need_slots;
                } else {
                    groups.reserve(raw_groups.len());
                    for (key, total_pieces_u64, indices) in raw_groups {
                        let reserved = (indices.len() > 1)
                            .then(|| u32::try_from(total_pieces_u64).ok())
                            .flatten()
                            .and_then(|t| {
                                if t <= jobs_cap.saturating_sub(work.check_jobs_taken) {
                                    let first = work.check_jobs_taken;
                                    work.check_jobs_taken += t;
                                    Some((t, first))
                                } else {
                                    None
                                }
                            });
                        groups.push((key, reserved, indices));
                    }
                }
            }
            any_compared.then(|| (work.check.pop(), at_start, at))
        };
        let barrier_bufs = (!barrier_overflow && !barrier_shadows.is_empty())
            .then_some((barrier_shadows, barrier_befores));
        let flight = check_setup.map(|(cached_check, at_start, at_end)| {
            let Some(check) = cached_check.or_else(|| self.make_prelude()) else {
                fail(format_args!("no host list for the compare of host copies in the card's memory"));
            };
            begin_record_check(CheckJob {
                check,
                entries,
                groups,
                multi_first_slot,
                barrier_bufs,
                at_start,
                at_end,
                range_count: ranges.len(),
            })
        });
        Some(PreparedCheck {
            ranges,
            flight,
            out_counted: true,
        })
    }

    /// Before a submission's lists: what changed on the CPU sides of copies in
    /// the card's memory goes up to them (submitted ahead of the lists), and a
    /// list is made to compare what the shaders may write with their bytes
    /// from before, which the caller puts on the queue after the submission's
    /// lists. `None` if there is nothing to do.
    ///
    /// `flown`: the submission is sent ahead with [`relay`]. Its compare
    /// then stores the hashes it makes (see [`flagged_pieces`] and
    /// `relay`).
    /// `picked`: ranges that may be written too, and ranges to look at
    /// (`crate::picked`).
    fn card_before(&self, declared: &[Declared], picked: &crate::picked::Ranges, flown: bool) -> Option<CardPlan> {
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "card_before_enter");
        // With the relay: the order of the queue is held from here until
        // what is taken is on the queue, and the taking is numbered.
        let mut order = relay().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        let take = self.card_take(declared, picked, order.as_deref_mut(), Some(flown), false, None)?;
        #[cfg(feature = "diagnostics")]
        wbi::probe_detail(&self.device, "card_take_after", || {
            format!("dirty={} decl={} own={}", take.dirty.len(), take.declared.len(), take.own.is_some())
        });
        self.card_record(take, order, flown)
    }

    /// [`Host::card_before`]'s first half: what changed on the copies' CPU
    /// sides is taken, numbered with `order` (the order of the queue, which
    /// the caller holds), with its bytes as they are now ([`send`]); copies
    /// declared for the first time get the buffers of their hashes.
    /// When `early_check` is `Some(flown)`, `victory-check` begins recording
    /// `card_check` before `send::take` so check recording overlaps upload copy.
    fn card_take(
        &self,
        declared: &[Declared],
        picked: &crate::picked::Ranges,
        order: Option<&mut u64>,
        early_check: Option<bool>,
        defer_send_take: bool,
        placed_for_take: Option<&mut Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>>,
    ) -> Option<CardTake> {
        use std::sync::Arc;
        if !crate::shadow::cards() {
            return None;
        }
        // The ranges this submission's shaders may write, per copy.
        let declared: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
        let declared = if crate::picked::lands() { crate::picked::with(declared, &picked.written) } else { declared };
        // (Of a copy with a declared range here, that says it.)
        let looked: Vec<crate::picked::Range> =
            picked.looked.iter().filter(|l| !declared.iter().any(|(s, _)| Arc::ptr_eq(s, &l.0))).cloned().collect();
        let sent_as = match order {
            Some(order) => {
                *order += 1;
                *order
            }
            None => 0,
        };
        let gathering = crate::timeline::span("copies in the card's memory: what changed");
        let mut dirty = crate::shadow::card_dirty(sent_as);
        gathering.end();
        if declared.is_empty() && dirty.is_empty() && looked.is_empty() {
            return None;
        }
        // (Not under CARD_WORK's lock, which the thread that sends holds while
        // it records: the work is made once, before any copy is the card's.)
        if !self.card_ready() {
            return None;
        }
        // A copy whose shader writes are declared for the first time gets
        // its bytes from before, whole.
        let mut whole: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
        for shadow in declared.iter().map(|d| &d.0).chain(looked.iter().map(|l| &l.0)) {
            if shadow.card_make_before(|size| {
                let before = self.uav_buffer_local(crate::shadow::card_hash_bytes(size))?;
                name(&before, || "title buffer on the card, hashes of its pieces".into());
                Some(before)
            }) {
                whole.push(shadow.clone());
                if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                    dirty.push((shadow.clone(), Arc::new(Vec::new())));
                }
            }
        }
        // Launch post-submission `card_check` recording on `victory-check`
        // before `send::take` so check command-list recording overlaps the
        // parallel BAR/upload copy and `card_sync` recording.
        let prepared_check = early_check.and_then(|flown| self.prepare_card_check(&declared, &looked, &dirty, flown));
        let (own, pending_send_take) = if defer_send_take && !dirty.is_empty() && async_send_take() {
            let placed = placed_for_take.map(std::mem::take).unwrap_or_default();
            (None, Some(start_async_send_take(dirty.clone(), placed)))
        } else {
            // The bytes as they are now, whatever later submissions put there.
            let taking = crate::timeline::span("copies in the card's memory: taken");
            let prof = crate::watch::prof_refresh();
            let t_stake = prof.then(std::time::Instant::now);
            let own = send::take(self, &dirty);
            if let Some(t) = t_stake {
                SUBMIT_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            taking.end();
            (own, None)
        };
        Some(CardTake {
            declared,
            looked,
            sent_as,
            dirty,
            whole,
            own,
            prepared_check,
            pending_send_take,
        })
    }

    /// [`Host::card_before`]'s second half: the list that sends what was
    /// taken goes to the queue (`order`, if held, is let go once it is
    /// there), and the compare of the declared ranges is recorded.
    fn card_record(&self, take: CardTake, order: Option<std::sync::MutexGuard<'_, u64>>, flown: bool) -> Option<CardPlan> {
        use std::sync::Arc;
        let CardTake {
            declared,
            looked,
            sent_as,
            dirty,
            whole,
            own,
            prepared_check,
            pending_send_take: _,
        } = take;
        let shared = CARD_SHARED.get()?;
        let prepared = match prepared_check {
            Some(p) => p,
            None => self.prepare_card_check(&declared, &looked, &dirty, flown)?,
        };
        let mut used: Vec<(bool, Prelude)> = Vec::new();
        let mut looks = None;
        // Whether this plan is counted out yet (`take_card_jobs`).
        let mut out_counted = prepared.out_counted;
        let mut fallback_uploads = Vec::new();
        if !dirty.is_empty() {
            let sync = CARD_WORK
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                .and_then(|w| w.sync.pop())
                .or_else(|| self.make_prelude());
            let Some(sync) = sync else {
                fail(format_args!("no host list to bring host copies in the card's memory up to date"));
            };
            let _recording = crate::timeline::span("copies in the card's memory: the list");
            let (allocator, list) = &sync;
            // SAFETY: the list's last run finished (it ran ahead of a
            // submission that was waited for, and came back after that);
            // live buffers, and the ranges lie in them.
            let mut step = "allocator.Reset";
            let recorded = unsafe {
                (|| -> windows::core::Result<()> {
                    allocator.Reset()?;
                    step = "list.Reset";
                    list.Reset(allocator, None)?;
                    #[cfg(feature = "diagnostics")]
                    wbi::probe(&self.device, "card_record_after_reset");
                    #[cfg(feature = "diagnostics")]
                    let wbi_tok = wbi::begin_standalone(list, || {
                        format!("card_sync dirty={} own={}", dirty.len(), own.is_some())
                    });
                    let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
                    if upcheck::on() {
                        looks = upcheck::record(self, list, &dirty);
                    }
                    // Every copy first, then one barrier call, then every
                    // pass: a wait between each copy and its pass had the
                    // card do them one after the other.
                    let mut sent = Vec::new();
                    let enhanced_list7 = self
                        .enhanced_barriers()
                        .then(|| list.cast::<ID3D12GraphicsCommandList7>().ok())
                        .flatten();
                    let mut sent_eb: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
                    let mut transitioned = Vec::new();
                    if let Some(own) = &own {
                        own.record(self, list, &dirty, |shadow| looks.as_ref().is_some_and(|l| l.hold(shadow)));
                    }
                    #[cfg(feature = "diagnostics")]
                    wbi::probe(&self.device, "card_record_after_own");
                    for (shadow, ranges) in &dirty {
                        let Some((staging, before, _)) = shadow.card_sides() else {
                            continue;
                        };
                        if own.is_none() && !ranges.is_empty() {
                            if let Some(staging) = staging {
                                for &(a, b) in ranges.iter() {
                                    list.CopyBufferRegion(&shadow.buffer, a as u64, staging, a as u64, (b - a) as u64);
                                }
                            } else {
                                let upload = self.snapshot_shadow_ranges(list, shadow, ranges);
                                fallback_uploads.push(upload);
                            }
                        }
                        let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                        crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
                        crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                        #[cfg(feature = "diagnostics")]
                        traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
                        if own.is_none() && !ranges.is_empty() {
                            let raw = shadow.buffer.as_raw();
                            if enhanced_list7.is_some() {
                                if !transitioned.contains(&raw) {
                                    transitioned.push(raw);
                                    let sync_after = if place::narrow_access() {
                                        place::BUF_SYNC_ALL
                                    } else {
                                        D3D12_BARRIER_SYNC_ALL
                                    };
                                    sent_eb.push(D3D12_BUFFER_BARRIER {
                                        SyncBefore: D3D12_BARRIER_SYNC_COPY,
                                        SyncAfter: sync_after,
                                        AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                                        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                        pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                                        Offset: 0,
                                        Size: u64::MAX,
                                    });
                                }
                            } else if before.is_some() && !transitioned.contains(&raw) {
                                transitioned.push(raw);
                                sent.push(transition(
                                    &shadow.buffer,
                                    D3D12_RESOURCE_STATE_COPY_DEST,
                                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                ));
                            }
                        }
                    }
                    if let Some(list7) = &enhanced_list7 {
                        if !sent_eb.is_empty() {
                            let group = D3D12_BARRIER_GROUP {
                                Type: D3D12_BARRIER_TYPE_BUFFER,
                                NumBarriers: sent_eb.len() as u32,
                                Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: sent_eb.as_ptr() },
                            };
                            list7.Barrier(&[group]);
                            crate::barstat::enhanced(0, sent_eb.len(), 0);
                            for b in sent_eb.drain(..) {
                                let _ = std::mem::ManuallyDrop::into_inner(b.pResource);
                            }
                        }
                    } else if !sent.is_empty() {
                        crate::barstat::rb(list, &sent);
                    }
                    let mut post_hash_eb: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
                    let differs_gpu = shared.differs_vram.GetGPUVirtualAddress();
                    let jobs_gpu = shared.jobs.0.GetGPUVirtualAddress();
                    let jobs_cap = (shared.jobs.2 / 8) as u32;
                    let mut sync_items: Vec<(u64, u64, u32, Vec<crate::shadow::CardSpan>, u64)> = Vec::new();
                    let mut sync_total_pieces = 0u64;
                    for (shadow, ranges) in &dirty {
                        let (Some(before_gpu), size) = (shadow.card_before_gpu(), shadow.card_hash_size()) else {
                            continue;
                        };
                        // No twin (it cost the card the copy's size again,
                        // 399 MB in run 75): `before` holds a 128-bit hash
                        // of each 64 KiB piece. The pieces just sent up are
                        // hashed again, all of them the first time; the
                        // compare after the lists hashes the declared
                        // pieces and flags those whose hash is another.
                        let joins = rehash_runs() || own.is_some();
                        let is_whole = whole.iter().any(|s| Arc::ptr_eq(s, shadow));
                        let runs: Vec<crate::shadow::CardSpan> = if is_whole {
                            vec![shadow.card_run(0, usize::MAX)]
                        } else if joins {
                            // (The same pieces in fewer passes, `rehash_runs`: a
                            // bitset of the pieces the ranges touch.)
                            shadow.card_piece_runs(ranges)
                        } else {
                            ranges.iter().map(|&(a, b)| shadow.card_run(a, b)).collect()
                        };
                        if runs.is_empty() {
                            continue;
                        }
                        let total_pieces_u64: u64 = runs.iter().map(|r| u64::from(r.pieces)).sum();
                        if total_pieces_u64 == 0 {
                            continue;
                        }
                        CARD_PASSES[1].fetch_add(total_pieces_u64, Ordering::Relaxed);
                        sync_total_pieces += total_pieces_u64;
                        sync_items.push((shadow.buffer_gpu(), before_gpu, size as u32, runs, total_pieces_u64));
                        if enhanced_list7.is_some() {
                            // Read-only `SHADER_RESOURCE -> COMMON` WAR barrier:
                            // zero dirty cache lines to flush, keeps `shadow.buffer`
                            // accessible for subsequent draws/copies (unlike
                            // `NO_ACCESS`, which triggers D3D12 id=1332).
                            let war_sync = if place::narrow_access() {
                                place::BUF_SYNC_WRITERS
                            } else {
                                D3D12_BARRIER_SYNC_ALL
                            };
                            let (war_ab, war_aa) = (
                                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                                D3D12_BARRIER_ACCESS_COMMON,
                            );
                            post_hash_eb.push(D3D12_BUFFER_BARRIER {
                                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                SyncAfter: war_sync,
                                AccessBefore: war_ab,
                                AccessAfter: war_aa,
                                pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                                Offset: 0,
                                Size: u64::MAX,
                            });
                            if let Some((_, Some(before), _)) = shadow.card_sides() {
                                post_hash_eb.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                    AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                    pResource: std::mem::ManuallyDrop::new(Some(before.clone())),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        }
                    }
                    let multi_slot = (shared.multi.is_some()
                        && card_compare_multi()
                        && sync_items.len() >= 2
                        && sync_total_pieces > 0)
                        .then(|| {
                            let need = u32::try_from(sync_total_pieces).ok()?.checked_mul(2)?;
                            take_card_jobs(need, jobs_cap, &mut out_counted)
                        })
                        .flatten();
                    if let (Some((m_root, m_pso)), Some(mut cur_slot)) = (shared.multi.as_ref(), multi_slot) {
                        list.SetComputeRootSignature(m_root);
                        list.SetPipelineState(m_pso);
                        list.SetComputeRootShaderResourceView(1, jobs_gpu);
                        list.SetComputeRootUnorderedAccessView(2, differs_gpu);
                        for chunk in sync_items.chunks(CARD_MULTI_SLOTS) {
                            let (pad_buf, pad_before) = (chunk[0].0, chunk[0].1);
                            for s in 0..CARD_MULTI_SLOTS {
                                let (buf_gpu, before_gpu) = chunk
                                    .get(s)
                                    .map_or((pad_buf, pad_before), |item| (item.0, item.1));
                                list.SetComputeRootShaderResourceView(3 + s as u32, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(15 + s as u32, before_gpu);
                            }
                            let start_slot = cur_slot;
                            let mut out = (shared.jobs.1 as *mut [u32; 2])
                                .add(start_slot as usize)
                                .cast::<[u32; 4]>();
                            let mut chunk_pieces = 0u32;
                            for (s, item) in chunk.iter().enumerate() {
                                let size = item.2;
                                for run in &item.3 {
                                    debug_assert!(run.skew < (1 << 24));
                                    let meta = (s as u32) | (run.skew << 8);
                                    for p in 0..run.pieces {
                                        out.write([run.first + p, 0, size, meta]);
                                        out = out.add(1);
                                        chunk_pieces += 1;
                                    }
                                }
                            }
                            if chunk_pieces > 0 {
                                let dispatches = card_multi_pass(list, start_slot, chunk_pieces);
                                CARD_PASSES[0].fetch_add(dispatches, Ordering::Relaxed);
                                cur_slot += chunk_pieces * 2;
                            }
                        }
                    } else {
                        let mut bound_batch: Option<bool> = None;
                        for (buf_gpu, before_gpu, size, runs, total_pieces_u64) in sync_items {
                            let batch_pieces = (runs.len() > 1)
                                .then(|| u32::try_from(total_pieces_u64).ok())
                                .flatten()
                                .and_then(|t| Some((t, take_card_jobs(t, jobs_cap, &mut out_counted)?)));
                            if let Some((total_pieces, first_job)) = batch_pieces {
                                if bound_batch != Some(true) {
                                    list.SetComputeRootSignature(&shared.batch_root);
                                    list.SetPipelineState(&shared.batch_pso);
                                    list.SetComputeRootShaderResourceView(2, jobs_gpu);
                                    list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                                    bound_batch = Some(true);
                                }
                                list.SetComputeRootShaderResourceView(1, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(3, before_gpu);
                                let mut out = (shared.jobs.1 as *mut [u32; 2]).add(first_job as usize);
                                for run in &runs {
                                    for p in 0..run.pieces {
                                        out.write([run.first + p, 0]);
                                        out = out.add(1);
                                    }
                                }
                                let dispatches = card_batch_pass(list, runs[0].skew, size, first_job, total_pieces, 0);
                                CARD_PASSES[0].fetch_add(dispatches, Ordering::Relaxed);
                            } else {
                                if bound_batch != Some(false) {
                                    list.SetComputeRootSignature(&shared.root);
                                    list.SetPipelineState(&shared.pso);
                                    list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                                    bound_batch = Some(false);
                                }
                                list.SetComputeRootShaderResourceView(1, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(2, before_gpu);
                                CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
                                for run in runs {
                                    card_pass(list, &run, size, 0, 0);
                                }
                            }
                        }
                    }
                    if let Some(list7) = &enhanced_list7
                        && !post_hash_eb.is_empty()
                    {
                        let group = D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_BUFFER,
                            NumBarriers: post_hash_eb.len() as u32,
                            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: post_hash_eb.as_ptr() },
                        };
                        list7.Barrier(&[group]);
                        crate::barstat::enhanced(0, post_hash_eb.len(), 0);
                        for b in post_hash_eb.drain(..) {
                            let _ = std::mem::ManuallyDrop::into_inner(b.pResource);
                        }
                    }
                    crate::cardmeter::end(list, timed);
                    #[cfg(feature = "diagnostics")]
                    wbi::end_standalone(list, wbi_tok, "card_sync");
                    step = "list.Close";
                    list.Close()?;
                    #[cfg(feature = "diagnostics")]
                    wbi::probe_detail(&self.device, "card_record_after_close", || {
                        let own_bytes = own.as_ref().map_or(0, send::Own::used_bytes);
                        format!("dirty={} own_bytes={own_bytes}", dirty.len())
                    });
                    #[cfg(feature = "diagnostics")]
                    let sync_exec = {
                        wbi::check_removed(&self.device, "before_card_sync");
                        wbi::note_exec(0, wbi_tok.0, "card_sync".to_owned())
                    };
                    step = "list.cast";
                    self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                    #[cfg(feature = "diagnostics")]
                    wbi::check_sync_point(&self.device, &self.queue, "card_sync", Some(sync_exec));
                    Ok(())
                })()
            };
            if let Err(e) = recorded {
                // SAFETY: querying device removal reason on error path only.
                let removed = unsafe { self.device.GetDeviceRemovedReason() };
                fail(format_args!(
                    "host copies in the card's memory could not be brought up to date at {step} (dirty={} own={} removed={removed:?}: {e})",
                    dirty.len(),
                    own.is_some()
                ));
            }
            used.push((false, sync));
        }
        drop(order);
        let mut plan = CardPlan {
            ranges: prepared.ranges,
            check: None,
            #[cfg(feature = "diagnostics")]
            check_wbi: 0,
            _synced: dirty.into_iter().map(|(shadow, _)| shadow).collect(),
            lists: used,
            sent_as,
            looks,
            sends: own.map(send::Own::memory),
            _fallback_uploads: fallback_uploads,
        };
        if let Some(flight) = prepared.flight {
            let Some(done) = flight.finish() else {
                fail(format_args!("the compare worker produced no result"));
            };
            match done.recorded {
                Ok(list) => {
                    plan.check = Some(list);
                    #[cfg(feature = "diagnostics")]
                    {
                        plan.check_wbi = done.check_wbi;
                    }
                }
                Err(e) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
            }
            plan.lists.push((true, done.check));
        }
        Some(plan)
    }

    /// Fallback when the packed upload cannot be allocated. Snapshot only the dirty
    /// bytes, so later CPU writes cannot change the source of an in-flight copy.
    ///
    /// # Safety
    /// The list is open, ranges are nonempty and within both buffers, and the
    /// caller keeps the destination and the returned upload alive through retirement.
    #[cfg(test)]
    unsafe fn snapshot_private_ranges(&self, list: &ID3D12GraphicsCommandList, destination: &ID3D12Resource,
        source: crate::shadow::CpuMapping<'_>, ranges: &[(usize, usize)]) -> ID3D12Resource {
        let bytes = ranges.iter().map(|&(a, b)| b - a).sum::<usize>();
        let (upload, mapped) = self.upload_buffer(bytes as u64).unwrap_or_else(|| {
            fail(format_args!("could not snapshot {bytes} dirty bytes from a private CPU mirror"))
        });
        let mut offset = 0;
        for &(a, b) in ranges {
            // SAFETY: the ranges are inside the mirror and the new mapping fits their sum.
            unsafe {
                std::ptr::copy_nonoverlapping(source.as_ptr().add(a), mapped.add(offset), b - a);
                list.CopyBufferRegion(destination, a as u64, &upload, offset as u64, (b - a) as u64);
            }
            offset += b - a;
        }
        upload
    }

    /// Snapshots dirty `ranges` from a shadow's CPU mirror into a fresh upload
    /// buffer using chunked sub-window mappings so large mirrors stay in cache.
    ///
    /// # Safety
    /// The list is open, ranges are nonempty and within the shadow, and the
    /// caller keeps the shadow and the returned upload alive through retirement.
    unsafe fn snapshot_shadow_ranges(&self, list: &ID3D12GraphicsCommandList,
        shadow: &crate::shadow::Shadow, ranges: &[(usize, usize)]) -> ID3D12Resource {
        let bytes = ranges.iter().map(|&(a, b)| b - a).sum::<usize>();
        let (upload, mapped) = self.upload_buffer(bytes as u64).unwrap_or_else(|| {
            fail(format_args!("could not snapshot {bytes} dirty bytes from a private CPU mirror"))
        });
        let mut mapping: Option<crate::shadow::CpuMapping<'_>> = None;
        let mut offset = 0;
        for &(a, b) in ranges {
            if !mapping.as_ref().is_some_and(|m| m.covers(a, b - a)) {
                mapping = Some(shadow.card_data_range(a, b - a));
            }
            // SAFETY: the ranges are inside the mirror and the new mapping fits their sum.
            unsafe {
                std::ptr::copy_nonoverlapping(mapping.as_ref().unwrap().ptr_at(a), mapped.add(offset), b - a);
                list.CopyBufferRegion(&shadow.buffer, a as u64, &upload, offset as u64, (b - a) as u64);
            }
            offset += b - a;
        }
        upload
    }

    /// With [`relay`]: whether the compare's result area is half taken by
    /// plans in the air. It starts from the beginning only when no plan is
    /// out, so the caller lets the flights land first.
    fn card_results_low(&self) -> bool {
        let Some(shared) = CARD_SHARED.get() else {
            return false;
        };
        CARD_WORK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|work| u64::from(work.taken) * 8 > shared.differs.2)
    }

    /// The plan's submission has run and its results were read
    /// ([`Host::card_back`]): its lists are free for the next plan. Called
    /// when nothing of ours is on the card, so the compare's results start
    /// from the beginning again.
    fn card_done(&self, plan: CardPlan) {
        if let Some(looks) = plan.looks {
            looks.read();
        }
        if let Some(memory) = plan.sends {
            send::give_back(memory);
        }
        let mut work_guard = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work_guard.as_mut() else {
            return;
        };
        for (check, list) in plan.lists {
            if check { work.check.push(list) } else { work.sync.push(list) }
        }
        work.out = work.out.saturating_sub(1);
        // With the relay other plans may be on the card, their results
        // not read yet: the area starts again only when none is out.
        if !relay() || work.out == 0 {
            work.taken = 0;
            work.jobs_taken = 0;
            work.check_jobs_taken = 0;
        }
    }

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
                        let p = piece - r.span.first;
                        let (lo, hi) = r.shadow.card_piece(&r.span, p);
                        if lo < hi && seen.insert((copy, lo, hi)) {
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
                    crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
                }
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
        let copy_queue = f.queue.clone();
        let waiting = std::time::Instant::now();
        // The flights the fetch runs behind: those in the line by now have
        // been given to the queue. On the copy queue, those landed here.
        let ahead = match copy_queue {
            Some(_) => 0,
            None => line().target,
        };
        let wait_for_fetch = || {
            let waiting = fetch_fence_time.is_some().then(Instant::now);
            // SAFETY: this thread owns the event and armed it for this fetch.
            unsafe { WaitForSingleObject(event, INFINITE) };
            if let (Some(waiting), Some(elapsed)) = (waiting, fetch_fence_time) {
                *elapsed = waiting.elapsed();
            }
        };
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
                for (shadow, lo, hi, at) in check.as_ref().map_or(&pieces, |c| &c.copies) {
                    list.CopyBufferRegion(&buffer, *at, &shadow.buffer, *lo as u64, (*hi - *lo) as u64);
                }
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
                    queue.ExecuteCommandLists(&lists);
                    queue.Signal(&fence, sent)?;
                    return_done_plans(&mut done_plans);
                    meanwhile();
                    fence.SetEventOnCompletion(sent, event)?;
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(None);
                    wait_for_fetch();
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
                self.queue.ExecuteCommandLists(&lists);
                let after = *order;
                drop(order);
                self.card_sent();
                self.queue.Signal(&fence, sent)?;
                return_done_plans(&mut done_plans);
                meanwhile();
                fence.SetEventOnCompletion(sent, event)?;
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(None);
                wait_for_fetch();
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
                stage.next("landing: copies in the card's memory");
                self.relay_card_back(
                    plans,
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
                COPY_BACK[0].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
                RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
                RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
            }
        }
        // In the order given: what tells the title the card is done.
        stage.next("landing: read-backs, telling the title");
        let mut last = 0;
        let mut landed = Vec::new();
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
                    self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                    self.card_sent();
                    *submitted += 1;
                    self.queue.Signal(&self.fence, *submitted)?;
                    self.fence.SetEventOnCompletion(*submitted, self.event)?;
                    let was_working = working(false);
                    WaitForSingleObject(self.event, INFINITE);
                    stood(waiting);
                    working(was_working);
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
        // SAFETY: a closed list on our queue; the caller keeps it and what it names alive until `value`.
        unsafe {
            self.queue.ExecuteCommandLists(&[Some(list.list.cast()?)]);
            // Execution has already been submitted. Returning an error here
            // would let the caller release resources without a completion
            // marker. Use the host's fatal GPU path; do not unwind teardown.
            if let Err(e) = self.queue.Signal(fence, value) {
                fail(format_args!("combined SR: queue Signal({value}) failed after submission: {e}"));
            }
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
            let res = match (card_steps::cut_for(&runs), cross::cut_for_intra_raw(&runs)) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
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
            *target = *submitted;
            items.push(Late::Run(Flight {
                number: sent.number,
                fence: *target,
                lists,
                order,
                card: sent.card,
                back: sent.back,
                own: sent.own,
                cross: sent.cross,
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
            publish(handoff);
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        RELAY_MOVED.notify_one();
        if sizes {
            self.settle(&mut submitted, WHY_READ);
        } else if most && relay_exact() {
            // Until there are fewer, not until there are none.
            relay_wait(WHY_MOST, |line| line.lists < late_most());
        } else if most {
            self.settle(&mut submitted, WHY_MOST);
        } else {
            LINE_MOVED.notify_one();
        }
        drop(submitted);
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

    /// Direct lightweight submission for our own present-copy command list
    /// (`present_placed` when `slot.is_some()`): the list carries no title
    /// deferred copies, descriptor heaps, shadows, or write-watch ranges, so
    /// it bypasses `Host::submit` (`begin_sync_heaps`, `ask_first`, `Batch`,
    /// `card_before`, `make_waiting`) and executes straight onto `self.queue`.
    fn execute_own_direct(&self, list: &HostList) -> u64 {
        late_threads();
        let Ok(cl) = list.list.cast::<ID3D12CommandList>() else {
            return self.execute_own(list);
        };
        let lists = [Some(cl)];
        if let Some((number, fence)) = SENDER_PRESENT_TICKET.take() {
            // Fast path on `victory-send`: `(number, fence)` and its `Late::Run`
            // entry were already reserved under `self.submitted` in exact FIFO
            // order before `SendItem::Present` was pushed onto `SENDS`.
            // SAFETY: `list` is closed and owned by the presenter's `ahead` ring;
            // `victory-send` executes all `SENDS` items in strict monotonic fence order.
            let signalled = unsafe {
                self.queue.ExecuteCommandLists(&lists);
                self.queue.Signal(&self.fence, fence)
            };
            if let Err(e) = signalled {
                fail(format_args!("a present copy sent ahead could not be followed by a signal ({e})"));
            }
            self.card_sent();
            LINE_MOVED.notify_one();
            RELAY_MOVED.notify_one();
            return number;
        }
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        wait_sent();
        *submitted += 1;
        let fence = *submitted;
        let number = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: `list` is a closed command list owned by the presenter's
        // `ahead` ring; `self.fence` is serialized under `self.submitted`.
        let signalled = unsafe {
            self.queue.ExecuteCommandLists(&lists);
            self.queue.Signal(&self.fence, fence)
        };
        if let Err(e) = signalled {
            fail(format_args!("a present copy sent ahead could not be followed by a signal ({e})"));
        }
        self.card_sent();
        {
            let mut line = line();
            let Line { line: items, lists: flying, target, .. } = &mut *line;
            *flying += 1;
            *target = fence;
            items.push(Late::Run(Flight {
                number,
                fence,
                lists: Vec::new(),
                order: Vec::new(),
                card: None,
                back: Vec::new(),
                own: None,
                cross: None,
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
        number
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a
    /// flight ([`late_free_present`]): not waited for, settled with the
    /// others. The caller keeps the list and does not reset it before the
    /// submission whose number comes back has finished ([`FINISHED`]); 0 if
    /// it ran and was waited for after all.
    #[allow(dead_code)]
    fn execute_own(&self, list: &HostList) -> u64 {
        late_threads();
        let Some((submitted, sent)) = self.submit(&[list], &[], true, false) else {
            return 0;
        };
        let number = sent.number;
        {
            let mut line = line();
            line.joined(&sent.back, &sent.texture_back_ranges, &sent.back_copy_ranges);
            let Line { line: items, lists: flying, target, .. } = &mut *line;
            *flying += 1;
            *target = *submitted;
            items.push(Late::Run(Flight {
                number,
                fence: *target,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                own: sent.own,
                cross: sent.cross,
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
        number
    }

    /// [`sender`]: the rest of [`Host::submit`] for a published submission
    /// ([`split_send`]), without the submission lock.
    fn send_published(&self, mut h: Handoff) {
        let began = std::time::Instant::now();
        let split = Split::begin_sending();
        let mut stage = crate::timeline::span("sending: copies in the card's memory");
        // Kick off parallel recording of `own_record`, `cross_copy`, and
        // `prelude_jobs` on `victory-prelude-0..3` BEFORE `send::take` and
        // `card_record` so independent D3D12 command lists record concurrently
        // with the BAR upload copy and `card_sync`.
        let prelude_jobs = std::mem::take(&mut h.prelude_jobs);
        let prelude_slot = h.prelude_slot.take();
        let own_record = h.own_record.take();
        let cross_job = h.cross_slot.take().map(|slot| PooledCrossJob {
            ops: std::mem::take(&mut h.cross_ops),
            uploads: std::mem::take(&mut h.cross_uploads),
            slot,
        });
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
        if h.flown && self.card_results_low() {
            let waiting = std::time::Instant::now();
            sender_wait(|line| !line.settling && !line.line.iter().any(|l| matches!(l, Late::Run(f) if f.fence < h.fence)));
            SEND_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        // Start post-submission `card_check` recording on `victory-check`
        // BEFORE awaiting `victory-take` (`send::take`) so check command-list
        // recording overlaps the BAR upload copy as well as `card_sync`.
        if let Some(take) = h.take.as_mut() {
            if take.prepared_check.is_none() {
                take.prepared_check =
                    self.prepare_card_check(&take.declared, &take.looked, &take.dirty, h.flown);
            }
            if let Some(pending) = take.pending_send_take.take() {
                take.own = pending.wait();
            }
        }
        let card = h.take.take().and_then(|take| self.card_record(take, None, h.flown));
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
        let mut check_cut: Option<usize> = None;
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            if !h.lists.is_empty() {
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
        stage.next("sending: waiting for the heaps' records");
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
        // SAFETY: closed lists; the fence is ours, and its value was given
        // under the submission lock, in the order of this thread's sends.
        let signalled = unsafe {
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
                        self.queue.ExecuteCommandLists(&h.lists[i..i + 1]);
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
                    self.queue.ExecuteCommandLists(&h.lists[from..to]);
                }
                #[cfg(not(feature = "diagnostics"))]
                self.queue.ExecuteCommandLists(&h.lists[from..to]);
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
        };
        #[cfg(feature = "diagnostics")]
        crate::timeline::sent(sending, h.fence, stamp, false);
        self.card_sent();
        if let Err(e) = signalled {
            fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
        }
        split.part(5);
        SEND_STATS[0].fetch_add(1, Ordering::Relaxed);
        SEND_STATS[1].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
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
                line.lists = 0;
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
                    match self.fence.SetEventOnCompletion(*submitted, self.event) {
                        Ok(()) => {
                            working(false);
                            #[cfg(feature = "diagnostics")]
                            let _card = crate::timeline::card_wait(Some(*submitted));
                            WaitForSingleObject(self.event, INFINITE);
                            stood(waiting);
                            working(true);
                        }
                        Err(e) => tracing::warn!(error = %e, "submissions sent ahead not waited for"),
                    }
                }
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
                COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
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
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        // What goes to the queue from here goes behind what was published
        // (with `VICTORY_SUBMIT_SPLIT` unset nothing ever is, and this
        // returns at once).
        if !publish {
            wait_sent();
        }
        next("submit: upscaling bookkeeping");
        // Upscalings these lists recorded, in submission order: the next
        // present tags the latest (frame generation).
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
                crate::streamline::hudless_submitted(id);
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
        // `VICTORY_ASK_FIRST`: kick off the submission's write-watch asking
        // immediately from pre-built `DeferredSummary::ask_ranges` (~0.02 ms),
        // overlapping `victory-ask` with `card_steps`, `Batch::copy_spans`, and
        // `cross::plan` instead of waiting for `copy_spans` first.
        let mut spans_built_early = false;
        let asked_first = (late && crate::watch::first() && !upcheck::on()).then(|| {
            let t_sp = crate::watch::prof_refresh().then(std::time::Instant::now);
            batch.ranges.clear();
            let mut all_summarized = true;
            for list in runs {
                let def = list.deferred();
                if let Some((_, cb)) = &def.coming_bundle {
                    batch.ranges.extend_from_slice(&cb.ask_ranges);
                }
                if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                    batch.ranges.extend_from_slice(&summary.ask_ranges);
                } else if !def.copies.is_empty() {
                    all_summarized = false;
                    break;
                }
            }
            if !all_summarized {
                batch.copy_spans(runs, parts);
                let Batch { spans, ranges, pre_front_due, .. } = &mut batch;
                ranges.clear();
                ranges.extend(spans.iter().filter(|s| s.0.asked_ahead()).map(|s| (s.1, s.2)));
                ranges.extend(pre_front_due.iter().filter(|t| t.asks_watch()).filter_map(|t| {
                    let (at, len) = t.memory();
                    (len > 0).then(|| (at, at.saturating_add(len)))
                }));
                spans_built_early = true;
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
        next("submit: steps given to the card");
        // Flights in the air ([`late`]): a submission that is waited for
        // settles them first, one sent ahead only if preparing it reads
        // what they write.
        // Or the reads are done on the card, behind the flights.
        let (mut own, card_steps_clear) = if late {
            match self.card_steps(runs, publish && off_line()) {
                card_steps::CardSteps::Clear => (None, true),
                card_steps::CardSteps::Taken(taken) => (Some(taken), false),
                card_steps::CardSteps::Fallback => (None, false),
            }
        } else {
            (None, false)
        };
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_card_steps");
        ahead.part(12);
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
        // The helpers awake from here to the end (`VICTORY_PASSES_HOT`,
        // `crate::shadow::passes_hot_us`): this submission's passes find
        // them so, the waking overlapping the asking below.
        let _hot = crate::shadow::hot();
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
        let prof_sub = crate::watch::prof_refresh();
        {
            let t_spans = prof_sub.then(std::time::Instant::now);
            let mut extra_ranges: Vec<(usize, usize)> = Vec::new();
            if asked_first.is_some() && spans_built_early {
                // `batch.spans` and `batch.ranges` already cover every list
                // submitted by the title; only merge `own.list()` if card_steps
                // prepended one, avoiding a duplicate 216-list scan.
                if let Some(own) = &own {
                    batch.add_copy_spans_of(own.list(), &mut extra_ranges);
                    batch.ranges.extend_from_slice(&extra_ranges);
                }
            } else if asked_first.is_some() {
                // `ask_first` was launched early from `summary.ask_ranges`; build
                // `batch.spans` (including prepended `own.list()`) now while
                // `victory-ask` runs concurrently, and collect any newly-watched
                // or `own.list()` ranges into `extra_ranges` for `ask_more`.
                if let Some(own) = &own {
                    let def = own.list().deferred();
                    if let Some(s) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                        extra_ranges.extend_from_slice(&s.ask_ranges);
                    } else {
                        for step in &def.copies {
                            if let Step::Refresh(shadow, address, len) = step
                                && shadow.asked_ahead()
                                && *len > 0
                            {
                                extra_ranges.push((*address, *address + *len));
                            }
                        }
                    }
                }
                batch.copy_spans(runs, &parts);
                extra_ranges.extend_from_slice(&batch.extra_ask_ranges);
                batch.ranges.extend_from_slice(&extra_ranges);
            } else {
                batch.copy_spans(runs, &parts);
                let Batch { spans, ranges, pre_front_due, .. } = &mut batch;
                ranges.clear();
                ranges.extend(spans.iter().filter(|s| s.0.asked_ahead()).map(|s| (s.1, s.2)));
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
            if behind && cross::on() {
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
                    if behind {
                        cross_plan = cross::plan(&batch, runs);
                        if cross_plan.has_waits() {
                            let settling = std::time::Instant::now();
                            self.settle(&mut submitted, WHY_STALE);
                            settled += settling.elapsed();
                            behind = false;
                            cross_plan.clear();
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
            if let Some(t) = t_xplan {
                SUBMIT_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            SPLIT[8].fetch_add(split.so_far(), Ordering::Relaxed);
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
                crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
            } else {
                batch.ahead_snap.clear();
            }
            if let Some(t) = t_s1_0 {
                SPLIT1_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            // Ensure any prior published submission's async `send::take` has
            // finished reading `Card::staging` before `stale_under_flights` /
            // `refresh_front` mutates CPU mirrors or uses `victory-wide`.
            wait_send_taken();
            let t_s1_1 = prof_sub.then(std::time::Instant::now);
            let stale = if behind {
                batch.stale_under_flights_with(&cross_plan.writers)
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
                if behind && cross::on() {
                    cross_plan = cross::plan(&batch, runs);
                    if cross_plan.has_waits() {
                        let settling = std::time::Instant::now();
                        self.settle(&mut submitted, WHY_STALE);
                        crate::watch::ask_once(&batch.ranges);
                        settled += settling.elapsed();
                        behind = false;
                        cross_plan.clear();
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
        }
        if behind && cross::on()
            && let Some(wait_val) = cross::stage_noncarded_conflicts(self, &mut batch, &cross_plan.writers, &mut cross_plan.uploads)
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
        split.part(1);
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_watch");
        // What flights in the air may write.
        let air = line().written.clone();
        next("submit: refreshes ahead of writes");
        if refresh_front() {
            batch.refresh_front(runs, &parts);
        } else if ahead_of_writes() {
            batch.refresh_ahead(runs, |list, i| own.as_ref().is_some_and(|own| own.takes(list, i)));
        }
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "submit_after_refresh_front");
        next("submit: the lists' steps");
        let mut prelude_jobs: Vec<(usize, usize, PreludePlan)> = Vec::new();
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
        // When `publish` is true (`VICTORY_SUBMIT_SPLIT=1`), hand planned
        // preludes directly to `victory-send` so `victory-prelude-0..3` record
        // them in parallel with `card_record` off `victory-submit`'s critical
        // path. On synchronous/non-published paths, record them right here.
        let mut handoff_preludes: Vec<(usize, u32, PreludePlan)> = Vec::new();
        let mut prelude_work: Option<PreludeWork> = None;
        let mut prelude_slot: Option<PreludeSlot> = None;
        if !prelude_jobs.is_empty() {
            if publish {
                let (work, slot) = prepare_preludes();
                prelude_work = Some(work);
                prelude_slot = Some(slot);
                handoff_preludes = prelude_jobs
                    .into_iter()
                    .map(|(slot, n, plan)| {
                        #[cfg(feature = "diagnostics")]
                        let wl = runs[n].wbi_list.load(Ordering::Acquire);
                        #[cfg(not(feature = "diagnostics"))]
                        let wl = {
                            let _ = n;
                            0u32
                        };
                        (slot, wl, plan)
                    })
                    .collect();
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
                wait_sent();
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
        // Published: what goes up is taken here, before the next
        // submission's steps and refreshes write the CPU sides ([`send`]);
        // the list that sends it is recorded by the thread that sends.
        let (card, take) = if publish {
            (
                None,
                self.card_take(
                    &declared,
                    &picked,
                    Some(&mut *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner())),
                    None,
                    true,
                    Some(&mut batch.placed),
                ),
            )
        } else {
            (self.card_before(&declared, &picked, flown), None)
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
        let mut check_cut: Option<usize> = None;
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            if !lists.is_empty() {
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
            cross::collect_noncarded_reads(&batch, &declared, &picked.written, &cross_plan.ops, &cross_plan.uploads)
        } else {
            cross::empty_noncarded_reads()
        };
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
        if let Some(t) = t_xprep {
            SUBMIT_PROF[7].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        split.part(4);
        if publish {
            let t_pub = prof_sub.then(std::time::Instant::now);
            // Its fence value now, under the lock: what is sent later, by
            // any thread, signals a higher one.
            *submitted += 1;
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
                lists,
                firsts,
                parts,
                prelude_jobs: handoff_preludes,
                prelude_slot,
                cross_ops: cross_plan.ops,
                cross_uploads: cross_plan.uploads,
                cross_slot,
                take,
                flown,
                heaps: heaps_synced,
                slots: own.as_mut().and_then(card_steps::Taken::slots),
                own_record: own.as_mut().and_then(card_steps::Taken::take_pending_record),
                #[cfg(feature = "diagnostics")]
                list_tags,
                #[cfg(feature = "diagnostics")]
                list_seqs,
                #[cfg(feature = "diagnostics")]
                list_ops,
            };
            let sent = Sent {
                number: this_submission,
                card: None,
                back,
                own,
                cross: cross_work,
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
            let mut cuts: Vec<usize> = parts.iter().filter_map(|&n| firsts.get(n).copied()).collect();
            if let Some(c) = check_cut
                && c > 0
                && c < lists.len()
            {
                cuts.push(c);
            }
            cuts.sort_unstable();
            cuts.dedup();
            // SAFETY: closed lists; the fence is ours.
            let signalled = unsafe {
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
                            self.queue.ExecuteCommandLists(&lists[i..i + 1]);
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
                        self.queue.ExecuteCommandLists(&lists[from..to]);
                    }
                    #[cfg(not(feature = "diagnostics"))]
                    self.queue.ExecuteCommandLists(&lists[from..to]);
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
            };
            #[cfg(feature = "diagnostics")]
            wbi::probe_detail(&self.device, "submit_after_signal", || format!("S{this_submission}"));
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp, false);
            self.card_sent();
            next("submit: noting what is in the air");
            if let Err(e) = signalled {
                fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
            }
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
                card,
                back,
                own,
                cross: cross_work,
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
        // Diagnostics: each list on its own, timed (`VICTORY_GPU_TIMING`).
        #[cfg(feature = "diagnostics")]
        let groups: Vec<&[Option<ID3D12CommandList>]> = if self::timing() {
            firsts
                .iter()
                .zip(firsts.iter().skip(1).chain([&lists.len()]))
                .map(|(&a, &b)| &lists[a..b])
                .collect()
        } else {
            vec![&lists[..]]
        };
        #[cfg(not(feature = "diagnostics"))]
        let groups = [&lists[..]];
        submitting(2, runs.len());
        #[cfg(feature = "diagnostics")]
        let mut group_base = 0usize;
        for (i, group) in groups.iter().enumerate() {
            *submitted += 1;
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
                        self.queue.ExecuteCommandLists(&group[j..j + 1]);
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
                    self.queue.ExecuteCommandLists(group);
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
                self.queue.ExecuteCommandLists(group);
                #[cfg(feature = "diagnostics")]
                {
                    group_base += group.len();
                }
                self.card_sent();
                let waited = self
                    .queue
                    .Signal(&self.fence, *submitted)
                    .and_then(|()| self.fence.SetEventOnCompletion(*submitted, self.event));
                #[cfg(feature = "diagnostics")]
                crate::timeline::sent(sending, *submitted, stamp, false);
                match waited {
                    Ok(()) => {
                        working(false);
                        #[cfg(feature = "diagnostics")]
                        let _card = crate::timeline::card_wait(Some(*submitted));
                        WaitForSingleObject(self.event, INFINITE);
                        stood(started);
                        working(true);
                    }
                    Err(e) => tracing::warn!(error = %e, "host submission not waited for"),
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
        COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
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

/// Whether `HostList::take_coming` waits at submission (`execute_parts_inner` /
/// `submit`) instead of blocking `HostList::close` on a `victory-list-*` worker
/// (`VICTORY_COMING_AT_SUBMIT`, default on; `a143b` measured up to 20.6 ms
/// blocked inside `Close` waiting on `heap_buffer_pass`).
fn coming_at_submit() -> bool {
    crate::toggled!("VICTORY_COMING_AT_SUBMIT")
}

impl HostList {
    /// The timestamp heap and its read-back buffer (diagnostics, timing on).
    #[cfg(feature = "diagnostics")]
    fn stamps(&self) -> Option<&(ID3D12QueryHeap, ID3D12Resource)> {
        if !timing() && !gpu_times() {
            return None;
        }
        self.stamps
            .get_or_init(|| {
                let device = &host()?.device;
                let mut heap: Option<ID3D12QueryHeap> = None;
                let mut back: Option<ID3D12Resource> = None;
                let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: u64::from(STAMPS) * 8,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                };
                // SAFETY: plain object creation.
                unsafe {
                    device
                        .CreateQueryHeap(
                            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS, NodeMask: 0 },
                            &mut heap,
                        )
                        .ok()?;
                    device
                        .CreateCommittedResource(
                            &readback,
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut back,
                        )
                        .ok()?;
                }
                Some((heap?, back?))
            })
            .as_ref()
    }

    /// The noted commands that took longest on the GPU, longest first, as
    /// (milliseconds, text) (diagnostics, timing on, after the list ran).
    #[cfg(feature = "diagnostics")]
    fn slowest(&self, frequency: u64, n: usize) -> Vec<(f64, String)> {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let (Some((_, back)), count) = (self.stamps(), notes.len().min(STAMPS as usize - 1)) else {
            return Vec::new();
        };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
        // SAFETY: a read-back buffer the finished list resolved into.
        let stamps: Vec<u64> = unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return Vec::new();
            }
            let s = std::slice::from_raw_parts(data.cast::<u64>(), count + 1).to_vec();
            back.Unmap(0, None);
            s
        };
        let mut times: Vec<(f64, String)> = (0..count)
            .map(|i| {
                let ticks = stamps[i + 1].saturating_sub(stamps[i]);
                (ticks as f64 * 1e3 / frequency.max(1) as f64, notes[i].0.chars().take(300).collect())
            })
            .collect();
        times.sort_by(|a, b| b.0.total_cmp(&a.0));
        times.truncate(n);
        times
    }

    /// Every noted command's time on the card to the sums by pipeline, once
    /// the list's last submission ran (`VICTORY_GPU_TIMES`). Of a list sent
    /// twice since its reset only the last run counts, and a list closed
    /// and never sent counts nothing: its first and last stamps are zeroed
    /// once read.
    #[cfg(feature = "diagnostics")]
    fn times_taken(&self) {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let count = notes.len().min(STAMPS as usize - 1);
        let (Some((_, back)), Some(host), 1..) = (self.stamps(), host(), count) else {
            return;
        };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
        // SAFETY: a read-back buffer the finished list resolved into; the
        // card writes it again only after the next close.
        let stamps: Vec<u64> = unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return;
            }
            let mapped = std::slice::from_raw_parts_mut(data.cast::<u64>(), count + 1);
            let stamps = mapped.to_vec();
            (mapped[0], mapped[count]) = (0, 0);
            back.Unmap(0, Some(&range));
            stamps
        };
        if stamps[0] == 0 || stamps[count] == 0 {
            return;
        }
        // SAFETY: a plain query.
        let frequency = unsafe { host.queue.GetTimestampFrequency() }.unwrap_or(1).max(1);
        for (i, (op, _)) in notes.iter().take(count).enumerate() {
            let ticks = stamps[i + 1].saturating_sub(stamps[i]);
            crate::copystat::command_took(op, ticks as f64 * 1e3 / frequency as f64);
        }
    }

    pub(crate) fn close(&self) {
        let _closing = crate::timeline::span("closing a host list");
        self.left_open[0].store(0, Ordering::Release);
        self.leave_mesh();
        if self.has_twins.load(Ordering::Relaxed) {
            let _ = self.twins_to_depth(false);
        }
        self.textures_back();
        if close_lean() >= 2 {
            self.deferred().indirect_readable = 0;
        } else {
            let scratch = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((scratch, _)) = scratch {
                self.indirect_common(&scratch);
            }
        }
        self.batches_common();
        self.between_common();
        self.card_budget_out();
        if !coming_at_submit() && self.has_coming.load(Ordering::Acquire) {
            self.take_coming();
        }
        self.deferred().build_summary();
        let pmeter = self.pipeline_meter.swap(u32::MAX, Ordering::Relaxed);
        if pmeter != u32::MAX {
            crate::cardmeter::end(&self.list, crate::cardmeter::Span::from_raw(pmeter));
        }
        let meter = self.meter.swap(u32::MAX, Ordering::Relaxed);
        if meter != u32::MAX {
            let span = crate::cardmeter::Span::from_raw(meter);
            if crate::cardmeter::names_on() {
                crate::cardmeter::end_named(
                    &self.list,
                    span,
                    &self.pipelines.lock().unwrap_or_else(|e| e.into_inner()),
                );
            } else {
                crate::cardmeter::end(&self.list, span);
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some((heap, back)) = self.stamps() {
            let count = (self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32).min(STAMPS - 1);
            // SAFETY: an open list, our heap and read-back buffer.
            unsafe {
                self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, count);
                self.list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count + 1, back, 0);
            }
        }
        #[cfg(feature = "diagnostics")]
        self.wbi_close();
        // SAFETY: our list.
        if let Err(e) = unsafe { self.list.Close() } {
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
    }

    /// `work` finds, on a thread of ours, refreshes that belong at this
    /// place among the list's steps; they are there when the list is closed.
    pub(crate) fn refreshes_coming(
        &self,
        work: impl FnOnce() -> std::sync::Arc<aside::ComingBundle> + Send + 'static,
    ) {
        if self.has_coming.load(Ordering::Acquire) {
            self.take_coming();
        }
        let at = self.deferred().copies.len();
        let coming = aside::begin(work);
        *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = Some((at, coming));
        self.has_coming.store(true, Ordering::Release);
    }

    /// The refreshes that were still to come are put among the steps: at the
    /// list's close, or when it is submitted with `VICTORY_COMING_AT_SUBMIT=1`.
    fn take_coming(&self) {
        if !self.has_coming.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some((at, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let prof = crate::watch::prof_refresh();
        let t_w = prof.then(std::time::Instant::now);
        let bundle = coming.wait();
        if let Some(t) = t_w {
            JOB_GAP_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if bundle.spans.is_empty() {
            return;
        }
        let t_m = prof.then(std::time::Instant::now);
        let mut deferred = self.deferred();
        let at = at.min(deferred.copies.len());
        // O(1) zero-splice attachment storing the exact insertion point `at`
        // so `victory-submit` never splices 10,725 `Step::Refresh` entries,
        // clones `Arc<Shadow>` handles, or rebuilds `DeferredSummary`.
        let can_attach = !cfg!(feature = "diagnostics") && deferred.coming_bundle.is_none();
        if can_attach {
            deferred.coming_bundle = Some((at, bundle));
            deferred.refreshed_last.clear();
            self.bump_refresh_gen();
        } else {
            let added = bundle.spans.len();
            deferred.copies.reserve(added);
            deferred.copies.splice(
                at..at,
                bundle
                    .spans
                    .iter()
                    .map(|(shadow, from, to, _)| Step::Refresh(shadow.clone(), *from, to - from)),
            );
            deferred.refreshed_last.clear();
            self.bump_refresh_gen();
            deferred.build_summary();
        }
        if let Some(t) = t_m {
            JOB_GAP_PROF[6].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }

    /// A new host list for one of the title's lists (`crate::list::detach`),
    /// open and empty as it was made or reset: left so, for the title's next
    /// call on its list, a reset, which then has nothing to undo.
    ///
    /// Each of the title's lists got a new host list at every submission,
    /// closed at once on the submitting thread (an empty list's close, some
    /// 5 us in the driver, 200 a frame) and reset again by the title's reset
    /// (allocator and list) after the reset that made it ready for reuse.
    pub(crate) fn leave_open(&self) {
        // (The marks first: a reset that sees the list left open sees them.)
        self.left_open[1].store(self.epoch() + 1, Ordering::Relaxed);
        self.left_open[0].store(self.title_calls() + 1, Ordering::Release);
        FRESH_OPEN[0].fetch_add(1, Ordering::Relaxed);
    }

    /// A host list taken from one of the title's lists to run
    /// (`crate::list::detach`): closed first if it was left open
    /// ([`HostList::leave_open`]), as it is when the title submits its list
    /// again without a reset.
    pub(crate) fn close_if_left_open(&self) {
        if self.left_open[0].load(Ordering::Acquire) != 0 {
            FRESH_OPEN[2].fetch_add(1, Ordering::Relaxed);
            self.close();
        }
    }

    /// Whether the list is as [`HostList::leave_open`] left it: nothing was
    /// recorded into it since, as far as its title calls and its epoch say.
    /// It is no longer marked so; one left open that something was recorded
    /// into is closed here, for the reset that follows.
    fn still_left_open(&self) -> bool {
        let calls = self.left_open[0].swap(0, Ordering::AcqRel);
        let epoch = self.left_open[1].swap(0, Ordering::Relaxed);
        if calls == 0 {
            return false;
        }
        if calls == self.title_calls() + 1 && epoch == self.epoch() + 1 {
            return true;
        }
        FRESH_OPEN[2].fetch_add(1, Ordering::Relaxed);
        // SAFETY: our list, open; what went into it goes with the reset.
        let _ = unsafe { self.list.Close() };
        false
    }

    /// Its submission has landed: the card read its scratch chunks for the last time, so
    /// the next lists may take them now ([`spare_what_fits`]) rather than at its reset,
    /// after the bury lag (16 or 64 submissions, [`bury_lag`]; a list held its chunks all
    /// that time, 130 MB for 42 landed lists in the memory bench at only 8 lists a frame).
    pub(crate) fn release_scratch(&self) {
        let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        (scratch.current, scratch.used) = (0, 0);
        let chunks = std::mem::take(&mut scratch.chunks);
        scratch.chunks = spare_what_fits(chunks);
    }

    /// Its prelude to [`PRELUDES`] (or gone, past [`PRELUDES_KEPT`]). Only
    /// after the list's last submission finished.
    pub(crate) fn give_prelude(&self) {
        if !self.has_prelude.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some(prelude) = self.prelude.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() < PRELUDES_KEPT {
            kept.push(prelude);
        } else {
            drop(kept);
            drop(prelude);
            PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Returns this list's read-back buffers straight to the pool. Call only
    /// after every submission of the list has finished on the card (or if the
    /// list was never submitted).
    pub(crate) fn recycle_read_backs(&self) {
        let (backs, texture_backs) = {
            let mut deferred = self.deferred();
            (
                std::mem::take(&mut deferred.backs),
                std::mem::take(&mut deferred.texture_backs),
            )
        };
        for (buffer, _, _) in backs {
            buffer.recycle();
        }
        for back in texture_backs {
            back.recycle();
        }
    }

    /// Only after the list's last submission finished (every one is waited
    /// for).
    pub(crate) fn reset(&self) {
        // Before the epoch moves on below.
        let left_open = self.still_left_open();
        self.reset_gen.store(next_epoch(), Ordering::Relaxed);
        self.bump_refresh_gen();
        self.has_pending_writes.store(false, Ordering::Relaxed);
        self.batch_write_state.store(0, Ordering::Relaxed);
        self.bump_write_epoch();
        self.changed_something();
        self.has_placed.store(false, Ordering::Relaxed);
        self.mesh_bound.store(false, Ordering::Relaxed);
        self._alive.used();
        // Fast path for lists already reset into `IDLE` and left open with zero
        // recorded commands (`recycle()` -> `fresh_list()` -> `leave_open()` ->
        // `list::reset()`): all per-list collections and D3D12 allocators are
        // already clean, so avoid locking 8 empty mutexes a second time.
        if left_open {
            FRESH_OPEN[1].fetch_add(1, Ordering::Relaxed);
            if self.meter.load(Ordering::Relaxed) == u32::MAX {
                self.meter
                    .store(crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists).raw(), Ordering::Relaxed);
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _resetting = crate::timeline::span("resetting a host list");
        self.upscale.store(0, Ordering::Relaxed);
        self.hudless.store(0, Ordering::Relaxed);
        // A list closed and never submitted: the pass may still be writing
        // its descriptors.
        if self.has_coming.swap(false, Ordering::AcqRel)
            && let Some((_, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            coming.wait();
        }
        self.recycle_read_backs();
        self.deferred().clear();
        self.states.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if self.has_twins.swap(false, Ordering::Relaxed) {
            self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.has_prelude_uploads.store(false, Ordering::Relaxed);
        self.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
        #[cfg(feature = "diagnostics")]
        self.indirects.lock().unwrap_or_else(|e| e.into_inner()).clear();
        #[cfg(feature = "diagnostics")]
        if gpu_times() && !timing() {
            self.times_taken();
        }
        #[cfg(feature = "diagnostics")]
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        for scratch in [&self.scratch, &self.shared_scratch] {
            let (chunks, shared) = {
                let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
                (s.current, s.used) = (0, 0);
                // Every submission of the list has run: nothing reads its
                // scratch memory any more, and the next list to ask takes it.
                let chunks = std::mem::take(&mut s.chunks);
                (chunks, s.shared)
            };
            if !chunks.is_empty() {
                give_chunks_to(chunks, shared);
            }
        }
        // Nor reads the scratch buffers of its batched clamps, which its
        // last recording left in the common state (`batches_common`): the
        // next list to batch takes them. A list kept its own for good, those
        // of its busiest recording: with some 1,500 lists alive that was
        // 12,719 buffers, 3.2 GB of the card by the system's count (256 KiB
        // each), in eight minutes of play on a 16 GB card (2026-11-27,
        // `VICTORY_INDIRECT_BATCH=1`), past its budget and 200 ms a frame on
        // the card from there. (Letting a list's own go after 128 recordings
        // without use still had the card 1.5 GB over its budget for a minute
        // where every list was busy in turn.)
        {
            let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
            args.1 = 0;
            let mut given = std::mem::take(&mut args.0);
            drop(args);
            if !given.is_empty() {
                let mut spares = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner());
                let room = BATCH_SPARES_KEPT.saturating_sub(spares.len());
                let gone = given.split_off(room.min(given.len()));
                spares.append(&mut given);
                drop(spares);
                if !gone.is_empty() {
                    retire_resources(gone);
                }
            }
        }
        // Nor runs its prelude: the next submission to need one takes it.
        self.give_prelude();
        // Open and empty since it was made or last reset: the allocator holds
        // nothing, the list nothing recorded (`HostList::leave_open`).
        if left_open {
            FRESH_OPEN[1].fetch_add(1, Ordering::Relaxed);
        } else {
            // (`VICTORY_ALLOCATOR_TRIM=1`: an old allocator is taken anew
            // here, where it holds nothing that runs; memory stack by
            // skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0.)
            let mut allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
            let (allocator, made) = &mut *allocator;
            let fresh = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[0]);
            // SAFETY: the list is not executing; a fresh allocator is new
            // and empty.
            if !fresh && let Err(e) = unsafe { allocator.Reset() } {
                fail(format_args!("{}", reset_error("allocator", &e)));
            }
            // SAFETY: the list is not executing and its allocator is ready.
            if let Err(e) = unsafe { self.list.Reset(&*allocator, None) } {
                fail(format_args!("{}", reset_error("list", &e)));
            }
            #[cfg(feature = "diagnostics")]
            {
                self.wbi_list.store(wbi::alloc_and_begin_list(&self.list), Ordering::Release);
                self.wbi_ops.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }
        // The list is open and empty. One left open was begun when it was reset
        // before (the commands of that reset are still in it); any other has
        // lost the timestamp it was begun with.
        if !left_open || self.meter.load(Ordering::Relaxed) == u32::MAX {
            self.meter
                .store(crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists).raw(), Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::ResetNs, started.elapsed().as_nanos() as u64);
    }

    /// Minimal D3D12-only reset for `card_steps` `own.list` recorded off-line on
    /// `victory-send` without disturbing `deferred()` (already populated on
    /// `victory-submit`).
    pub(super) fn reset_d3d12_for_card_steps(&self) {
        self.left_open[0].store(0, Ordering::Release);
        let mut allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
        let (allocator, made) = &mut *allocator;
        let fresh = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[0]);
        // SAFETY: the list is not executing; a fresh allocator is new and empty.
        if !fresh && let Err(e) = unsafe { allocator.Reset() } {
            fail(format_args!("{}", reset_error("allocator", &e)));
        }
        // SAFETY: the list is not executing and its allocator is ready.
        if let Err(e) = unsafe { self.list.Reset(&*allocator, None) } {
            fail(format_args!("{}", reset_error("list", &e)));
        }
        #[cfg(feature = "diagnostics")]
        {
            self.wbi_list.store(wbi::alloc_and_begin_list(&self.list), Ordering::Release);
            self.wbi_ops.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.meter
            .store(crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists).raw(), Ordering::Relaxed);
    }

    /// Minimal D3D12-only close for `card_steps` `own.list` recorded off-line on
    /// `victory-send`.
    pub(super) fn close_d3d12_for_card_steps(&self) {
        self.left_open[0].store(0, Ordering::Release);
        crate::cardmeter::end(
            &self.list,
            crate::cardmeter::Span::from_raw(self.meter.swap(u32::MAX, Ordering::Relaxed)),
        );
        // SAFETY: the list was reset and recorded exclusively by `victory-send`.
        if let Err(e) = unsafe { self.list.Close() } {
            fail(format_args!("card_steps command list could not be closed ({e})"));
        }
    }

    /// Something changed in this list that bringing a draw's textures and
    /// buffers up to date depends on: a texture's state, a twin, what was
    /// refreshed.
    pub(crate) fn changed_something(&self) {
        self.epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// See [`HostList::changed_something`].
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// Bumps [`HostList::write_epoch`] on list reset or any step that writes
    /// title memory (`deferred.title_written()`).
    pub(crate) fn bump_write_epoch(&self) {
        self.write_epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// Monotonic epoch bumped only on reset or title-memory writes.
    pub(crate) fn write_epoch(&self) -> u64 {
        self.write_epoch.load(Ordering::Relaxed)
    }

    /// Globally-unique token bumped only on list creation or [`HostList::reset`].
    #[inline]
    pub(crate) fn reset_gen(&self) -> u64 {
        self.reset_gen.load(Ordering::Relaxed)
    }

    /// Current monotonic token for [`HostList::defer_refresh`] and `filled_held`
    /// validity (bumped on list reset and every title-memory write).
    #[inline]
    pub(crate) fn refresh_gen(&self) -> u64 {
        self.refresh_gen.load(Ordering::Acquire)
    }

    /// Invalidates the thread-local [`HostList::defer_refresh`] fast-hit cache
    /// whenever `refreshed_last` or `in_list_writes` changes.
    #[inline]
    pub(crate) fn bump_refresh_gen(&self) {
        self.refresh_gen.store(next_epoch(), Ordering::Release);
    }

    /// A title call that may record into the list (all but indirect
    /// executions and calls that only change what the next draw or dispatch
    /// binds, `crate::list`): the indirect execution held back, if one is,
    /// is recorded first ([`crate::indirect::merge`]).
    pub(crate) fn title_call(&self) {
        self.title_call_keeping_mesh();
        self.leave_mesh();
    }

    /// As [`HostList::title_call`], for a call that records no work of its
    /// own past a bound mesh pipeline (a mesh dispatch, state that goes
    /// straight onto the list): the mesh pipeline stays bound.
    pub(crate) fn title_call_keeping_mesh(&self) {
        self.title_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// A mesh pipeline was just bound on the list.
    pub(crate) fn mesh_bound(&self) {
        crate::mesh_rest::note_mesh_bind();
        if crate::mesh_rest::mode() != crate::mesh_rest::Mode::Off {
            self.mesh_bound.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a mesh pipeline is currently bound on this list.
    #[inline]
    pub(crate) fn is_mesh_bound(&self) -> bool {
        self.mesh_bound.load(Ordering::Relaxed)
    }

    /// If a mesh pipeline is bound, the rest pipeline in its place
    /// ([`crate::mesh_rest`]): before anything else is recorded.
    pub(crate) fn leave_mesh(&self) {
        if !self.mesh_bound.load(Ordering::Relaxed) || !self.mesh_bound.swap(false, Ordering::Relaxed) {
            return;
        }
        if crate::mesh_rest::record(&self.list) {
            self.rests.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The times the rest pipeline took a mesh pipeline's place in the list.
    pub(crate) fn rests(&self) -> u64 {
        self.rests.load(Ordering::Relaxed)
    }

    /// The title calls recorded into the list so far.
    #[allow(dead_code)]
    pub(crate) fn title_calls(&self) -> u64 {
        self.title_calls.load(Ordering::Relaxed)
    }

    /// Whether any deferred steps or texture state transitions have been
    /// recorded into this list since creation or its last [`HostList::reset`].
    pub(crate) fn has_recorded_work(&self) -> bool {
        let def = self.deferred();
        !def.copies.is_empty()
            || def.coming_bundle.is_some()
            || !self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Moves a title texture's host copy to `wanted` (a host state) in this
    /// list: the host texture and the state it leaves, if that is a change.
    /// The list's first use of a texture records nothing: its prelude brings
    /// the texture there at submission.
    pub(crate) fn transition(
        &self,
        resource: crate::object::This,
        wanted: u32,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let copy = crate::resource::host_copy(resource)?;
        // SAFETY: as in `crate::resource::host_resource`; the list's states
        // hold the copy from here on.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        let wanted = legal_for(copy.flags(), wanted);
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                // First touch of this texture in this list cannot invalidate
                // any previously cached `SAME_ENTRIES` / `listed.ready` entry
                // (every cached entry already inserted its texture here).
                v.insert((wanted, wanted, copy));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                if before != wanted {
                    self.changed_something();
                }
                (before != wanted).then_some((texture, before))
            }
        }
    }

    /// Moves host texture `copy` to `wanted` (a host state) in this list,
    /// as [`HostList::transition`] does a title resource's host copy, and
    /// records the barrier: for textures that are not a title resource's
    /// host copy (colour twins) and for the copies between the two.
    fn settle(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) {
        crate::list::flush_state_barriers(self);
        let wanted = legal_for(copy.flags(), wanted);
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let before = match states.entry(std::sync::Arc::as_ptr(copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((wanted, wanted, copy.clone()));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                (before != wanted).then_some(before)
            }
        };
        drop(states);
        if let Some(before) = before {
            self.changed_something();
            let barrier = transition(
                &copy.texture,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATES(wanted as i32),
            );
            // SAFETY: an open list and a live texture.
            unsafe { crate::barstat::rb(&self.list, &[barrier]) };
        }
    }

    /// Batched version of [`HostList::settle`]: acquires `self.states` once
    /// and submits all needed texture transitions in a single `ResourceBarrier`
    /// call (flushing early if the same texture appears twice).
    fn settle_many(&self, items: &[(&std::sync::Arc<crate::resource::HostTexture>, u32)]) {
        crate::list::flush_state_barriers(self);
        if items.is_empty() {
            return;
        }
        let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(items.len());
        let mut seen: Vec<usize> = Vec::with_capacity(items.len());
        let mut any_changed = false;
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        for &(copy, raw_wanted) in items {
            let wanted = legal_for(copy.flags(), raw_wanted);
            let key = std::sync::Arc::as_ptr(copy) as usize;
            let before = match states.entry(key) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((wanted, wanted, copy.clone()));
                    None
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    let before = std::mem::replace(&mut o.get_mut().1, wanted);
                    (before != wanted).then_some(before)
                }
            };
            if let Some(before) = before {
                any_changed = true;
                if seen.contains(&key) {
                    // SAFETY: an open list and live textures kept in `states`.
                    unsafe { crate::barstat::rb(&self.list, &barriers) };
                    barriers.clear();
                    seen.clear();
                }
                seen.push(key);
                barriers.push(transition(
                    &copy.texture,
                    D3D12_RESOURCE_STATES(before as i32),
                    D3D12_RESOURCE_STATES(wanted as i32),
                ));
            }
        }
        drop(states);
        if any_changed {
            self.changed_something();
        }
        if !barriers.is_empty() {
            // SAFETY: an open list and live textures.
            unsafe { crate::barstat::rb(&self.list, &barriers) };
        }
    }

    /// Whole-resource overwrite of depth texture `resource` (e.g. `CopyResource`
    /// or full-plane `ClearDepthStencilView`): skips copying stale colour-twin
    /// data into `depth` since every texel is about to be overwritten, and
    /// marks the colour twin behind `depth`.
    pub(crate) fn twin_overwrite(&self, resource: crate::object::This) -> bool {
        if !crate::resource::has_twin(resource) {
            return false;
        }
        let Some(twin) = crate::resource::twin(resource) else {
            return false;
        };
        let Some(depth) = crate::resource::host_copy(resource) else {
            return false;
        };
        self.has_twins.store(true, Ordering::Relaxed);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(&twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        u.behind[0] = Some(false);
        u.late = false;
        u.behind[1] = Some(true);
        self.changed_something();
        true
    }

    /// A use of title texture `resource` about to be recorded, if it is a
    /// depth texture with a colour twin (false if it is not): of the twin
    /// (`colour`: unordered access) or of the depth texture (depth target,
    /// clear, shader read, copy, resolve), writing it or only reading. The
    /// side used is first brought up to date: by a copy recorded here if
    /// this list wrote the other side since, by the list's prelude if the
    /// list uses the side as it finds it. The twin is left in the
    /// unordered access state; the caller moves the depth texture to the
    /// state its use needs, as for any texture. A twin still ahead when the
    /// list closes is copied then (`twins_to_depth`).
    /// shortcut: every depth target bound for a draw counts as written
    /// (also when the draw only tests), and every unordered access view a
    /// shader names as written; views a shader picks from the heap by a
    /// computed index are not seen here at all.
    pub(crate) fn twin_use(
        &self,
        resource: crate::object::This,
        colour: bool,
        write: bool,
    ) -> bool {
        const UNORDERED_ACCESS: u32 = 0x8;
        // Asked for every texture a draw reads: most have no twin. For non-UAV
        // depth draws, skip lazy twin allocation if no UAV has ever needed one.
        if !colour && !crate::resource::has_twin(resource) {
            return false;
        }
        let Some(twin) = crate::resource::twin(resource) else {
            return false;
        };
        let Some(depth) = crate::resource::host_copy(resource) else {
            return false;
        };
        let side = usize::from(colour);
        self.has_twins.store(true, Ordering::Relaxed);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(&twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        let was = (u.needs, u.behind, u.writing);
        let copy = match u.behind[side] {
            Some(behind) => behind,
            None => {
                u.needs[side] = true;
                false
            }
        };
        u.behind[side] = Some(false);
        match (write, colour) {
            // Shaders write the twin when the draw or dispatch runs: what
            // the same one reads of the depth texture is prepared before
            // (`twins_written`).
            (true, true) => u.writing = true,
            (true, false) => u.behind[1] = Some(true),
            (false, _) => {}
        }
        if was != (u.needs, u.behind, u.writing) || copy || colour {
            self.changed_something();
        }
        // shortcut: the depth plane's twin is not drawn into the plane
        // here: the pass sets a pipeline and a target of ours, which a list
        // still recording the title's commands cannot take. This use sees
        // the plane as it was; the pass runs when the list closes
        // (`twins_to_depth`). Counted.
        if copy && !colour && twin.plane.is_some() {
            u.late = true;
            crate::resource::PLANES[2].fetch_add(1, Ordering::Relaxed);
        }
        drop(twins);
        if copy {
            self.twin_copy(&depth, &twin, colour);
            if colour && let Some(plane) = &twin.plane {
                self.settle(plane, UNORDERED_ACCESS);
            }
        } else if colour {
            if let Some(plane) = &twin.plane {
                self.settle_many(&[(&twin.colour, UNORDERED_ACCESS), (plane, UNORDERED_ACCESS)]);
            } else {
                self.settle(&twin.colour, UNORDERED_ACCESS);
            }
        }
        true
    }

    /// Updates the depth plane and returns its twin to unordered access.
    fn pass_plane(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const DEPTH_WRITE: u32 = 0x10;
        const PIXEL_SHADER_RESOURCE: u32 = 0x80;
        let Some(plane) = &twin.plane else { return };
        self.settle(depth, DEPTH_WRITE);
        self.settle(plane, PIXEL_SHADER_RESOURCE);
        record_plane_pass(&self.list, &depth.texture, &plane.texture, &twin.plane_views);
        self.settle(plane, UNORDERED_ACCESS);
    }

    /// Records the copy of a depth texture into its colour twin (`colour`)
    /// or of the twin into the depth texture, with the moves to the copy
    /// states. The twin is left in the unordered access state.
    fn twin_copy(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
        colour: bool,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let (from, to) = if colour {
            (depth, &twin.colour)
        } else {
            (&twin.colour, depth)
        };
        self.settle_many(&[(from, COPY_SOURCE), (to, COPY_DEST)]);
        record_twin_copy(&self.list, &depth.texture, twin, colour);
        self.settle(&twin.colour, UNORDERED_ACCESS);
    }

    /// Publishes dirty twins to their depth textures for same-list or later reads.
    /// Lightweight boundary reset between consecutive small Direct guest command
    /// lists coalesced into one host command list (`VICTORY_THIN_COALESCE_LISTS`).
    /// Leaves the underlying `ID3D12GraphicsCommandList` and allocator open,
    /// flushes any active mesh-rest / pending writes / dirty depth twins, and
    /// returns `true` if a depth-twin pass clobbered host pipeline/root/heap bindings.
    pub(crate) fn soft_reset_between_lists(&self) -> bool {
        self.leave_mesh();
        self.commit_in_list_writes();
        if self.has_twins.load(Ordering::Relaxed) {
            self.twins_to_depth(false)
        } else {
            false
        }
    }

    /// Closing a list also covers readers that index descriptors dynamically.
    fn twins_to_depth(&self, depth_planes_only: bool) -> bool {
        const SHADER_RESOURCE: u32 = 0x40 | 0x80;
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let written: Vec<_> = twins
            .values_mut()
            .filter(|u| (!depth_planes_only || u.twin.plane.is_some()) && (u.behind[0] == Some(true) || u.late))
            .map(|u| {
                // Not copied again if the list copied since the last write
                // and only the depth plane's pass is left.
                let copy = u.behind[0] == Some(true);
                u.behind[0] = Some(false);
                u.late = false;
                (u.depth.clone(), u.twin.clone(), copy)
            })
            .collect();
        drop(twins);
        for (depth, twin, copy) in &written {
            if *copy {
                self.twin_copy(depth, twin, false);
            }
            self.pass_plane(depth, twin);
            self.settle(depth, SHADER_RESOURCE);
        }
        !written.is_empty()
    }

    /// A draw or dispatch being prepared writes title texture `resource`
    /// through unordered access: if it is of a kind copied back
    /// ([`crate::texback`]), the list copies it when it closes.
    pub(crate) fn texture_written(&self, resource: crate::object::This) {
        if !crate::texback::wanted(resource) {
            return;
        }
        self.register_texture_back(resource);
    }

    /// A render-target draw or clear writes title texture `resource`: if it is
    /// a linear 2D render target ([`crate::texback::wanted_linear`]), the list
    /// copies it back into title memory when it closes so CPU readbacks (such
    /// as in-game phone photo capture) see the GPU's pixels instead of
    /// uninitialised zeros.
    pub(crate) fn linear_texture_written(&self, resource: crate::object::This) {
        if !crate::texback::wanted_linear(resource) {
            return;
        }
        self.register_texture_back(resource);
    }

    fn register_texture_back(&self, resource: crate::object::This) {
        let mut deferred = self.deferred();
        // A target whose ticket went stale (the title reused or remapped the
        // memory it tiles into) must be re-registered, or the read-back
        // would be dropped as one of memory the texture no longer holds.
        let existing = deferred
            .back_wanted
            .iter_mut()
            .find(|target| target.owner() == resource as usize);
        match existing {
            Some(entry) if !entry.fresh() => {
                if let Some(target) = crate::texback::Target::new(resource) {
                    *entry = target;
                }
            }
            None => deferred.back_wanted.extend(crate::texback::Target::new(resource)),
            Some(_) => {}
        }
    }

    /// Before the list closes: the textures its shaders wrote that are copied
    /// back go into read-back buffers ([`crate::texback::record`]).
    fn textures_back(&self) {
        const COPY_SOURCE: u32 = 0x800;
        let wanted = std::mem::take(&mut self.deferred().back_wanted);
        for target in wanted {
            self.settle(&target.copy, COPY_SOURCE);
            if let Some(back) = crate::texback::record(&self.list, target) {
                self.deferred().texture_backs.push(back);
            }
        }
    }

    /// Publish depth-plane changes before a later command in this list reads them.
    /// Returns true when the depth pass changed the list's bindings.
    pub(crate) fn twins_written(&self) -> bool {
        if !self.has_twins.load(Ordering::Relaxed) {
            return false;
        }
        let mut depth_planes = false;
        {
            let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
            for u in twins.values_mut().filter(|u| u.writing) {
                u.writing = false;
                u.behind[0] = Some(true);
                depth_planes |= u.twin.plane.is_some();
                self.changed_something();
            }
        }
        if depth_planes {
            let _ = self.twins_to_depth(true);
        }
        depth_planes
    }

    /// For tests: whether the list's read-back wants a *fresh* target for
    /// `resource` — one whose ticket has not gone stale. A stale target is
    /// one the title's memory reuse invalidated, which the list must
    /// re-register on the next write of `resource`.
    #[cfg(test)]
    pub(crate) fn back_wanted_fresh(&self, resource: crate::object::This) -> bool {
        self.deferred()
            .back_wanted
            .iter()
            .any(|t| t.owner() == resource as usize && t.fresh())
    }

    /// For tests: how many texture read-backs the list recorded at its close.
    #[cfg(test)]
    pub(crate) fn texture_back_count(&self) -> usize {
        self.deferred().texture_backs.len()
    }
}

/// Self-contained planned prelude work produced serially by
/// [`HostList::plan_prelude`] and recorded in parallel by
/// [`HostList::record_prelude`].
struct PreludePlan {
    syncs: Vec<(std::sync::Arc<crate::resource::HostTexture>, std::sync::Arc<crate::resource::Twin>, bool)>,
    uploads: Vec<(crate::texture::PreludeUpload, bool)>,
    aliasing: Vec<D3D12_RESOURCE_BARRIER>,
    to_copy: Vec<D3D12_RESOURCE_BARRIER>,
    barriers: Vec<D3D12_RESOURCE_BARRIER>,
    _keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
}

// SAFETY: Every borrowed `ID3D12Resource` pointer inside `aliasing`, `to_copy`,
// and `barriers` is kept alive by `syncs`, `uploads`, and `_keep` for the full
// lifetime of `PreludePlan`, and D3D12 COM objects are free-threaded.
unsafe impl Send for PreludePlan {}
// SAFETY: `record_prelude` only reads `&PreludePlan` on one worker per distinct `HostList`.
unsafe impl Sync for PreludePlan {}

/// Lightweight release-mode breakdown of `victory-relay` `READ_BACKS` when `VICTORY_PROF_REFRESH=1`:
/// 0: texback, 1: buffer backs, 2: card_done, 3: own_landed, 4: release_tables+scratch.
static RELAY_PROF: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Lightweight release-mode breakdown of `SPLIT[8]` (`finding what to ask`) and
/// `SPLIT[4]` (`card_copies_ms`) when `VICTORY_PROF_REFRESH=1`:
/// 0: copy_spans, 1: cross::plan, 2: card_take(all), 3: send::take,
/// 4: snapped(join), 5: placed_copy, 6: prelude_flight.finish, 7: cross_noncarded+prepare.
static SUBMIT_PROF: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

impl HostList {
    /// Serial prelude planning phase: updates shared atomic texture/twin state
    /// in exact submission order and produces a self-contained [`PreludePlan`]
    /// whose D3D12 command list can be recorded in parallel via [`Self::record_prelude`].
    fn plan_prelude(
        &self,
        uploads: Vec<(crate::texture::PreludeUpload, bool)>,
    ) -> Option<PreludePlan> {
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let host_state = |state: u32| D3D12_RESOURCE_STATES(state as i32);
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        if twins.is_empty() && uploads.is_empty() && states.is_empty() {
            return None;
        }
        let mut syncs = Vec::new();
        for u in twins.values() {
            let real = u.twin.behind.load(Ordering::Relaxed);
            let mut behind = [real & 1 != 0, real & 2 != 0];
            for side in [0, 1] {
                if u.needs[side] && behind[side] {
                    syncs.push((u.depth.clone(), u.twin.clone(), side == 1));
                    behind = [false; 2];
                }
            }
            let left = [0, 1].map(|side| u.behind[side].unwrap_or(behind[side]));
            let left = u32::from(left[0]) | (u32::from(left[1]) << 1);
            u.twin.behind.store(left, Ordering::Relaxed);
        }
        drop(twins);
        let mut to_copy = Vec::new();
        let mut barriers = Vec::new();
        let mut copying = std::collections::HashMap::new();
        for (depth, twin, colour) in &syncs {
            crate::texture::ahead::listed(depth);
            crate::texture::ahead::listed(&twin.colour);
            let (from, to) = if *colour {
                (depth, &twin.colour)
            } else {
                (&twin.colour, depth)
            };
            for (texture, state) in [(from, COPY_SOURCE), (to, COPY_DEST)] {
                let key = std::sync::Arc::as_ptr(texture) as usize;
                let real = texture.state.load(Ordering::Relaxed);
                copying.insert(key, state);
                if real != state {
                    to_copy.push(transition(
                        &texture.texture,
                        host_state(real),
                        host_state(state),
                    ));
                    if !states.contains_key(&key) {
                        barriers.push(transition(
                            &texture.texture,
                            host_state(state),
                            host_state(real),
                        ));
                    }
                }
            }
        }
        let mut aliasing = Vec::new();
        for (upload, first_upload) in &uploads {
            let copy = &upload.copy;
            crate::texture::ahead::listed(copy);
            let key = std::sync::Arc::as_ptr(copy) as usize;
            if *first_upload && crate::pool::is_pooled(&copy.texture) {
                aliasing.push(D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                            pResourceBefore: std::mem::ManuallyDrop::new(None),
                            // SAFETY: a borrowed pointer kept live by `plan.uploads`.
                            pResourceAfter: unsafe { std::mem::transmute_copy(&copy.texture) },
                        }),
                    },
                });
            }
            let real = copying.get(&key).copied().unwrap_or_else(|| copy.state.load(Ordering::Relaxed));
            if real != COPY_DEST {
                to_copy.push(transition(&copy.texture, host_state(real), host_state(COPY_DEST)));
                if !states.contains_key(&key) {
                    barriers.push(transition(&copy.texture, host_state(COPY_DEST), host_state(real)));
                }
            }
            copying.insert(key, COPY_DEST);
        }
        let mut keep_textures = Vec::new();
        for (key, (first, last, copy)) in states.iter() {
            crate::texture::ahead::listed(copy);
            let real = copy.state.swap(*last, Ordering::Relaxed);
            let real = if copying.is_empty() { real } else { copying.get(key).copied().unwrap_or(real) };
            if real != *first {
                barriers.push(transition(&copy.texture, host_state(real), host_state(*first)));
                keep_textures.push(copy.clone());
            }
        }
        if barriers.is_empty() && syncs.is_empty() && uploads.is_empty() && aliasing.is_empty() {
            return None;
        }
        Some(PreludePlan {
            syncs,
            uploads,
            aliasing,
            to_copy,
            barriers,
            _keep: keep_textures,
        })
    }

    /// Parallelizable prelude command-list recording phase for a planned [`PreludePlan`].
    fn record_prelude(&self, plan: &PreludePlan) -> Option<(ID3D12CommandList, u32)> {
        let mut held = self.prelude.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            let kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop();
            *held = kept.or_else(|| host().and_then(|h| h.make_prelude()).map(|p| (p, now_ms())));
        }
        if held.is_some() {
            self.has_prelude.store(true, Ordering::Release);
        }
        let Some(((allocator, list), made)) = held.as_mut() else {
            fail(format_args!("no host list for a state prelude"));
        };
        let fresh = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[1]);
        let (allocator, list) = (&*allocator, &*list);
        // SAFETY: the prelude is not executing; all textures referenced by `plan`
        // are kept alive by `plan._keep`, `plan.syncs`, `plan.uploads`.
        let recorded = unsafe {
            (if fresh { Ok(()) } else { allocator.Reset() }).and_then(|()| {
                list.Reset(allocator, None)?;
                #[cfg(feature = "diagnostics")]
                let wbi_tok = wbi::begin_standalone(list, || {
                    format!(
                        "prelude(L{}) alias={} to_copy={} syncs={} up={} bar={}",
                        self.wbi_list.load(Ordering::Relaxed),
                        plan.aliasing.len(),
                        plan.to_copy.len(),
                        plan.syncs.len(),
                        plan.uploads.len(),
                        plan.barriers.len(),
                    )
                });
                if !plan.aliasing.is_empty() {
                    crate::barstat::rb(list, &plan.aliasing);
                }
                if !plan.to_copy.is_empty() {
                    crate::barstat::rb(list, &plan.to_copy);
                }
                for (depth, twin, colour) in &plan.syncs {
                    record_twin_copy(list, &depth.texture, twin, *colour);
                }
                for (upload, _) in &plan.uploads {
                    upload.record(list);
                }
                if !plan.barriers.is_empty() {
                    crate::barstat::rb(list, &plan.barriers);
                }
                #[cfg(feature = "diagnostics")]
                wbi::end_standalone(list, wbi_tok, "prelude");
                list.Close()?;
                #[cfg(feature = "diagnostics")]
                {
                    Ok(wbi_tok.0)
                }
                #[cfg(not(feature = "diagnostics"))]
                {
                    Ok(0u32)
                }
            })
        };
        let wbi_seq = match recorded {
            Ok(seq) => seq,
            Err(e) => fail(format_args!("a host state prelude did not record ({e})")),
        };
        list.cast().ok().map(|l| (l, wbi_seq))
    }

    /// Notes what the command about to be recorded does, as a marker
    /// command whose text the list keeps (diagnostics, with device-removed
    /// data on): the report pairs the breadcrumbs' marker commands with the
    /// texts in order and names the commands a fault stopped among.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
        self.note(what, None);
    }

    /// As [`HostList::note_op`], for a copy that reads the host GPU range
    /// `(address, bytes)`: the report places the faulting address in it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
        self.note(what, Some(range));
    }

    /// Hardware RT's builds and dispatches (`hwrt.rs`). dakisback2 marked them
    /// with `WriteBufferImmediate` breadcrumbs of their own (b0cb6ef8, for
    /// vkd3d-proton without DRED); here they are the markers above, so a
    /// device removed under `VICTORY_D3D12_DRED` names them like every other
    /// command.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn gpu_breadcrumb(&self, kind: &'static str, what: &str, args: [u32; 3]) {
        self.note(|| format!("{kind} {what} ({}, {:#x}, {:#x})", args[0], args[1], args[2]), None);
    }

    #[cfg(feature = "diagnostics")]
    fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
        // A timing run stamps and keeps the texts without the markers, so
        // the sums by pipeline need no device-removed data.
        let dred = dred_on();
        if !dred && !timing() && !gpu_times() {
            crate::capture::op(std::ptr::from_ref(self) as usize, what);
            return;
        }
        {
            let started = std::time::Instant::now();
            let at = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
            if let Some((heap, _)) = self.stamps() && at < STAMPS - 1 {
                // SAFETY: an open list and our query heap.
                unsafe { self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
            }
            let what = what();
            crate::capture::op(std::ptr::from_ref(self) as usize, || what.clone());
            if dred {
                let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
                const UNICODE: u32 = 0;
                // SAFETY: an open list; the marker is copied when recorded.
                unsafe {
                    self.list.SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
                };
            }
            self.notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((what, range));
            crate::copystat::add(crate::copystat::C::NoteNs, started.elapsed().as_nanos() as u64);
        }
    }

    /// Whether nothing recorded since the list was opened does any work:
    /// no draw or dispatch (the first keeps its pipeline), no copy, clear,
    /// upload or resolve (they defer a step or move a texture's state), no
    /// bottom-of-pipe write. State set on the list does not count.
    pub(crate) fn untouched(&self) -> bool {
        {
            let deferred = self.deferred();
            if !(deferred.copies.is_empty()
                && deferred.coming_bundle.is_none()
                && deferred.uploads.is_empty()
                && deferred.kept.is_empty()
                && deferred.textures.is_empty()
                && deferred.writes.is_empty()
                && deferred.backs.is_empty()
                && deferred.texture_backs.is_empty())
            {
                return false;
            }
        }
        self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Notes an indirect execution, while device-removed data is kept
    /// ([`indirects`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn ran_indirect(&self, pipeline: usize, name: &str, kind: u32, count: u32, user: &[u32]) {
        if dred_on() || dred_light() {
            self.indirects.lock().unwrap_or_else(|e| e.into_inner()).note(pipeline, name, kind, count, user);
        }
    }

    /// Notes a pipeline the list binds.
    pub(crate) fn used_pipeline(&self, name: &str) {
        let track_names = crate::cardmeter::names_on() || {
            #[cfg(feature = "diagnostics")]
            {
                wbi_trace_on()
            }
            #[cfg(not(feature = "diagnostics"))]
            {
                false
            }
        };
        if track_names {
            let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            if !pipelines.contains(name) {
                pipelines.insert(name.to_owned());
            }
        }
        if crate::cardmeter::pipelines() {
            // The pipeline before it ends here on the card's clock.
            crate::cardmeter::end(&self.list, crate::cardmeter::Span::from_raw(self.pipeline_meter.swap(u32::MAX, Ordering::Relaxed)));
            self.pipeline_meter.store(crate::cardmeter::begin_named(&self.list, name).raw(), Ordering::Relaxed);
        }
    }

    /// The list binds a pipeline: it and its root signature are kept until
    /// the list is reset, and its name noted, the first time only (a kept
    /// object's address names no other).
    pub(crate) fn bind_pipeline(&self, name: &str, pso: &ID3D12PipelineState, root: &ID3D12RootSignature) {
        {
            let mut deferred = self.deferred();
            if !deferred.bound.insert(pso.as_raw() as usize) {
                return;
            }
            deferred.kept.push(pso.clone().into());
            if deferred.bound.insert(root.as_raw() as usize) {
                deferred.kept.push(root.clone().into());
            }
        }
        self.used_pipeline(name);
        #[cfg(feature = "diagnostics")]
        self.wbi_point(|| format!("bind {name}"));
    }

    #[cfg(feature = "diagnostics")]
    fn wbi_ensure_list(&self) -> u32 {
        if !wbi_trace_on() {
            return 0;
        }
        let cur = self.wbi_list.load(Ordering::Acquire);
        if cur != 0 {
            return cur;
        }
        let seq = wbi::alloc_and_begin_list(&self.list);
        if seq == 0 {
            return 0;
        }
        match self.wbi_list.compare_exchange(0, seq, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => seq,
            Err(existing) => existing,
        }
    }

    /// Emits a `WriteBufferImmediate` `MARKER_IN` before a tracked GPU operation
    /// and returns its sequence token (`0` when `VICTORY_WBI_TRACE` is off).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn wbi_begin(&self, label: impl FnOnce() -> String) -> u32 {
        if !wbi_trace_on() {
            return 0;
        }
        let list_seq = self.wbi_ensure_list();
        let text = label();
        if wbi_sync_on() {
            const MAX_LIST_OPS: usize = 512;
            let mut ops = self.wbi_ops.lock().unwrap_or_else(|e| e.into_inner());
            if ops.len() < MAX_LIST_OPS {
                ops.push(text.clone());
            } else if ops.len() == MAX_LIST_OPS {
                ops.push("...(truncated)".to_owned());
            }
        }
        wbi::begin_op(&self.list, list_seq, || text)
    }

    /// Emits a `WriteBufferImmediate` `MARKER_OUT` after the matching [`HostList::wbi_begin`].
    #[cfg(feature = "diagnostics")]
    pub(crate) fn wbi_end(&self, op_seq: u32) {
        if op_seq != 0 {
            wbi::end_op(&self.list, op_seq);
        }
    }

    /// Marks an instantaneous breadcrumb event (such as pipeline bind) via
    /// paired `MARKER_IN`/`MARKER_OUT` around nothing.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn wbi_point(&self, label: impl FnOnce() -> String) {
        let op_seq = self.wbi_begin(label);
        self.wbi_end(op_seq);
    }

    #[cfg(feature = "diagnostics")]
    fn wbi_close(&self) {
        if !wbi_trace_on() {
            return;
        }
        let list_seq = self.wbi_list.load(Ordering::Acquire);
        if list_seq != 0 {
            let pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            wbi::record_list_end(&self.list, list_seq, &pipelines, || {
                let d = self.deferred();
                format!(
                    "non-draw(copies={},ups={},baks={},writes={})",
                    d.copies.len(),
                    d.uploads.len(),
                    d.backs.len() + d.texture_backs.len(),
                    d.writes.len(),
                )
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_len(&self) -> usize {
        self.deferred().kept.len()
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies `len` bytes from `src` to `dst` when the list is submitted.
    pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize) {
        let mut deferred = self.deferred();
        let copy_dst = dst as usize;
        deferred.placed_written.retain(|(a, b, _)| *b <= copy_dst || *a >= copy_dst.saturating_add(len));
        COPIES_JOINED[0].fetch_add(1, Ordering::Relaxed);
        // A copy that goes on where the one recorded just before it ended,
        // source and destination both: with `join_copies` the two are one
        // step.
        if let Some(Step::Copy(d, s, n)) = deferred.copies.last_mut()
            && continues((*d, *s, *n), (dst as usize, src as usize, len))
        {
            COPIES_JOINED[1].fetch_add(1, Ordering::Relaxed);
            if join_copies() {
                *n += len;
                return;
            }
        }
        deferred
            .copies
            .push(Step::Copy(dst as usize, src as usize, len));
        deferred.title_written();
        self.bump_refresh_gen();
        self.bump_write_epoch();
        self.changed_something();
    }

    /// Copies `len` bytes of title memory at `src` into the list's upload
    /// memory at `dst` when the list is submitted.
    pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize) {
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src as usize, len, None));
    }

    /// The host address of `len` bytes of scratch memory that hold the title
    /// memory at `src` as of the list's submission: one fill for every ask
    /// until the list next writes title memory.
    pub(crate) fn fill_scratch(&self, src: *const u8, len: u64) -> Option<u64> {
        let key = (src as usize, len as usize);
        let known = {
            let deferred = self.deferred();
            deferred
                .filled_held
                .get(&key)
                .map(|&(_, gpu)| gpu)
                .or_else(|| deferred.filled.get(&key).copied())
        };
        if known.is_some() {
            return known;
        }
        if card_steps::stage() > 0
            && scratch_shared()
            && let Some(gpu) = self.fill_scratch_shared(key, src, len)
        {
            return Some(gpu);
        }
        let (gpu, to) = self.scratch(len)?;
        self.defer_fill(to, src, len as usize);
        self.deferred().filled.insert(key, gpu);
        Some(gpu)
    }

    fn fill_scratch_shared(&self, key: (usize, usize), src: *const u8, len: u64) -> Option<u64> {
        let aligned = len.max(1).next_multiple_of(256);
        if aligned <= SCRATCH_CHUNK {
            let mut deferred = self.deferred();
            let need_new = !deferred
                .active_shared
                .as_ref()
                .is_some_and(|(_, _, _, cap, used)| *used + aligned <= *cap);
            if need_new {
                let (buffer, base_gpu, base_ptr, cap) = self.scratch_take_shared_chunk(aligned)?;
                let chunk_idx = deferred.shared_chunks.len() as u32;
                deferred.shared_chunks.push(buffer);
                deferred.active_shared = Some((chunk_idx, base_gpu, base_ptr, cap, 0));
            }
            let (chunk_idx, base_gpu, base_ptr, _, used) = deferred.active_shared.as_mut().unwrap();
            let cidx = *chunk_idx;
            let at = *used;
            *used += aligned;
            let gpu = *base_gpu + at;
            let to = *base_ptr + at as usize;
            let fill = card_steps::FillTo::Buffer(deferred.shared_chunks[cidx as usize].clone(), at);
            deferred.copies.push(Step::Fill(to, src as usize, len as usize, Some(fill)));
            deferred.filled_held.insert(key, (cidx, gpu));
            return Some(gpu);
        }
        let (buffer, gpu, at, to) = self.scratch_alloc_from(&self.shared_scratch, len, true)?;
        let buffer = buffer.expect("need_buffer");
        let fill = card_steps::FillTo::Buffer(buffer.clone(), at);
        let mut deferred = self.deferred();
        let cidx = deferred.shared_chunks.len() as u32;
        deferred.shared_chunks.push(buffer);
        deferred.copies.push(Step::Fill(to as usize, src as usize, len as usize, Some(fill)));
        deferred.filled_held.insert(key, (cidx, gpu));
        Some(gpu)
    }

    /// Scratch memory that holds the `len` bytes of title memory at `src` as
    /// of the list's submission, for the constant view in `slot` (a title
    /// heap's address, and the slot): borrows the cached `ID3D12Resource`
    /// directly on `filled_held` hits and invokes `use_it` before caching on
    /// misses to eliminate redundant `deferred()` lock acquisitions and COM
    /// `AddRef`/`Release` pairs on repeated and cold table CBVs.
    /// Returns `None` on allocation failure, `Some(Some((gpu, res_raw)))` when
    /// the CBV is backed by `deferred.filled_held` (safe to cache for the
    /// lifetime of the current `refresh_gen`), or `Some(None)` on transient
    /// unshared scratch.
    pub(crate) fn with_constants_held(
        &self,
        src: *const u8,
        len: u64,
        slot: (usize, u32),
        use_it: impl FnOnce(&ID3D12Resource, u64),
    ) -> Option<Option<(u64, usize)>> {
        let key = (src as usize, len as usize);
        let shared = card_steps::stage() > 0 && scratch_shared();
        let aligned = len.max(1).next_multiple_of(256);
        if shared && aligned <= SCRATCH_CHUNK {
            let mut deferred = self.deferred();
            if let Some(&(cidx, g)) = deferred.filled_held.get(&key) {
                let buffer = &deferred.shared_chunks[cidx as usize];
                let res_raw = windows::core::Interface::as_raw(buffer) as usize;
                use_it(buffer, g);
                return Some(Some((g, res_raw)));
            }
            let need_new = !deferred
                .active_shared
                .as_ref()
                .is_some_and(|(_, _, _, cap, used)| *used + aligned <= *cap);
            if need_new {
                let (buffer, base_gpu, base_ptr, cap) = self.scratch_take_shared_chunk(aligned)?;
                let chunk_idx = deferred.shared_chunks.len() as u32;
                deferred.shared_chunks.push(buffer);
                deferred.active_shared = Some((chunk_idx, base_gpu, base_ptr, cap, 0));
            }
            let (chunk_idx, base_gpu, base_ptr, _, used) = deferred.active_shared.as_mut().unwrap();
            let cidx = *chunk_idx;
            let at = *used;
            *used += aligned;
            let gpu = *base_gpu + at;
            let to = *base_ptr + at as usize;
            let fill = {
                let buffer = &deferred.shared_chunks[cidx as usize];
                let res_raw = windows::core::Interface::as_raw(buffer) as usize;
                use_it(buffer, gpu);
                (card_steps::FillTo::Buffer(buffer.clone(), at), res_raw)
            };
            deferred
                .copies
                .push(Step::Fill(to, src as usize, len as usize, Some(fill.0)));
            deferred.filled_held.insert(key, (cidx, gpu));
            return Some(Some((gpu, fill.1)));
        }
        {
            let deferred = self.deferred();
            if let Some(&(cidx, g)) = deferred.filled_held.get(&key) {
                let buffer = &deferred.shared_chunks[cidx as usize];
                let res_raw = windows::core::Interface::as_raw(buffer) as usize;
                use_it(buffer, g);
                return Some(Some((g, res_raw)));
            }
        }
        if shared {
            let (buffer, gpu, at, to) = self.scratch_alloc_from(&self.shared_scratch, len, true)?;
            let buffer = buffer.expect("need_buffer");
            let res_raw = windows::core::Interface::as_raw(&buffer) as usize;
            use_it(&buffer, gpu);
            let fill = card_steps::FillTo::Buffer(buffer.clone(), at);
            let mut deferred = self.deferred();
            let cidx = deferred.shared_chunks.len() as u32;
            deferred.shared_chunks.push(buffer);
            deferred
                .copies
                .push(Step::Fill(to as usize, src as usize, len as usize, Some(fill)));
            deferred.filled_held.insert(key, (cidx, gpu));
            return Some(Some((gpu, res_raw)));
        }
        let (buffer, gpu, to) = self.scratch_held(len)?;
        use_it(&buffer, gpu);
        self.defer_constants(to, src, len as usize, slot);
        Some(None)
    }

    /// As [`HostList::defer_fill`], for upload memory that only `slot` (a
    /// title heap's address, and the slot) shows.
    fn defer_constants(&self, dst: *mut u8, src: *const u8, len: usize, slot: (usize, u32)) {
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src as usize, len, Some(card_steps::FillTo::Slot(slot.0, slot.1))));
    }

    /// As [`HostList::defer_fill`], for the beginning of a buffer
    /// [`HostList::upload`] made.
    pub(crate) fn defer_fill_buffer(&self, buffer: &ID3D12Resource, dst: *mut u8, src: *const u8, len: usize) {
        let to = (card_steps::stage() > 1).then(|| card_steps::FillTo::Buffer(buffer.clone(), 0));
        self.deferred().copies.push(Step::Fill(dst as usize, src as usize, len, to));
    }

    /// Brings `[address, address + len)` of a buffer's host copy up to date
    /// when the list is submitted (once per range until a title copy
    /// intervenes), keeping the copy alive until the list is reset.
    /// When an earlier command in this same open list already wrote overlapping
    /// title memory through a *different* host copy (`in_list_writes`), records
    /// an inline GPU-to-GPU copy (`writer.buffer -> shadow.buffer`) right now
    /// so the upcoming consumer sees the latest GPU output.
    pub(crate) fn defer_refresh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        #[derive(Clone, Copy, Default)]
        struct RefreshCacheEntry {
            list: usize,
            epoch: u64,
            shadow: usize,
            lo: usize,
            hi: usize,
        }
        thread_local! {
            static DEFER_REFRESH_TLS: [std::cell::Cell<RefreshCacheEntry>; 256] =
                const { [const { std::cell::Cell::new(RefreshCacheEntry { list: 0, epoch: 0, shadow: 0, lo: 0, hi: 0 }) }; 256] };
        }
        let ptr = std::sync::Arc::as_ptr(shadow) as usize;
        let end = address.saturating_add(len);
        let list_ptr = std::ptr::from_ref(self) as usize;
        let rgen = self.refresh_gen.load(Ordering::Acquire);
        let slot = ((ptr >> 6) ^ (ptr >> 14)) & 255;
        let tls_hit = DEFER_REFRESH_TLS.with(|arr| {
            let e = arr[slot].get();
            e.list == list_ptr && e.epoch == rgen && e.shadow == ptr && address >= e.lo && end <= e.hi
        });
        if tls_hit {
            return;
        }
        let cache_store = |lo: usize, hi: usize| {
            DEFER_REFRESH_TLS.with(|arr| {
                arr[slot].set(RefreshCacheEntry { list: list_ptr, epoch: rgen, shadow: ptr, lo, hi });
            });
        };
        let track_sync = len > 0 && cross::same_list_sync_on() && !shadow.in_place() && shadow.is_backed();
        let to_sync = {
            let mut deferred = self.deferred();
            let no_in_list_writes = deferred.in_list_writes.is_empty();
            let has_in_list_writes = track_sync && !no_in_list_writes;
            // Fast path: when no same-list GPU writes exist yet and `refreshed_last`
            // already covers (or abuts/overlaps) `[address, end)`, both `copies`
            // and `refreshed_bounds` are updated under a single lock acquisition.
            if !has_in_list_writes
                && let Some(&idx) = deferred.refreshed_last.get(&ptr)
                && let Some(Step::Refresh(_, prev_addr, prev_len)) = deferred.copies.get_mut(idx)
            {
                let prev_end = prev_addr.saturating_add(*prev_len);
                if address >= *prev_addr && end <= prev_end {
                    if no_in_list_writes {
                        cache_store(*prev_addr, prev_end);
                    }
                    return;
                }
                if address <= prev_end && end >= *prev_addr {
                    let new_addr = (*prev_addr).min(address);
                    let new_end = prev_end.max(end);
                    *prev_addr = new_addr;
                    *prev_len = new_end - new_addr;
                    if track_sync {
                        let (s_start, s_len) = shadow.span();
                        let r_lo = new_addr.max(s_start as usize);
                        let r_hi = new_end.min((s_start + s_len) as usize);
                        if r_lo < r_hi {
                            deferred
                                .refreshed_bounds
                                .entry(ptr)
                                .and_modify(|b| {
                                    b.0 = b.0.min(r_lo);
                                    b.1 = b.1.max(r_hi);
                                })
                                .or_insert((r_lo, r_hi));
                        }
                    }
                    if no_in_list_writes {
                        cache_store(new_addr, new_end);
                    }
                    return;
                }
            }
            if track_sync {
                let (s_start, s_len) = shadow.span();
                let r_lo = address.max(s_start as usize);
                let r_hi = end.min((s_start + s_len) as usize);
                if r_lo < r_hi {
                    deferred
                        .refreshed_bounds
                        .entry(ptr)
                        .and_modify(|b| {
                            b.0 = b.0.min(r_lo);
                            b.1 = b.1.max(r_hi);
                        })
                        .or_insert((r_lo, r_hi));
                }
                if has_in_list_writes && r_lo < r_hi {
                    let resolved = cross::resolve_same_list_writes(ptr, r_lo, r_hi, &deferred.in_list_writes);
                    let mut needed = Vec::new();
                    for (writer, lo, hi, seq) in resolved {
                        let sync_key = (ptr, lo, hi);
                        let already = deferred.in_list_synced.get(&sync_key).copied().unwrap_or(0);
                        if seq > already {
                            deferred.in_list_synced.insert(sync_key, seq);
                            deferred.kept.push(windows::core::IUnknown::from(writer.buffer.clone()));
                            needed.push((writer, lo, hi, seq));
                        }
                    }
                    if !needed.is_empty() {
                        deferred.kept.push(windows::core::IUnknown::from(shadow.buffer.clone()));
                        needed
                    } else {
                        Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
                        return;
                    }
                } else {
                    let (c_lo, c_hi) = Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
                    if no_in_list_writes {
                        cache_store(c_lo, c_hi);
                    }
                    return;
                }
            } else {
                let (c_lo, c_hi) = Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
                if no_in_list_writes {
                    cache_store(c_lo, c_hi);
                }
                return;
            }
        };
        let (ops, _) = cross::record_same_list_sync(self, shadow, &to_sync);
        if ops > 0 {
            // Force subsequent re-binds of the same UAV table/descriptor to
            // re-declare writes so a later write to the same writer shadow
            // will re-sync on the next read.
            self.changed_something();
        }
        let mut deferred = self.deferred();
        Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
    }

    #[inline]
    fn record_refresh_step(
        deferred: &mut Deferred,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        ptr: usize,
        address: usize,
        len: usize,
        end: usize,
    ) -> (usize, usize) {
        if let Some(&idx) = deferred.refreshed_last.get(&ptr)
            && let Some(Step::Refresh(_, prev_addr, prev_len)) = deferred.copies.get_mut(idx)
        {
            let prev_end = prev_addr.saturating_add(*prev_len);
            if address >= *prev_addr && end <= prev_end {
                return (*prev_addr, prev_end);
            }
            if address <= prev_end && end >= *prev_addr {
                let new_addr = (*prev_addr).min(address);
                let new_end = prev_end.max(end);
                *prev_addr = new_addr;
                *prev_len = new_end - new_addr;
                return (new_addr, new_end);
            }
        }
        let key = (ptr, address, len);
        if deferred.refreshed.insert(key) {
            let idx = deferred.copies.len();
            deferred
                .copies
                .push(Step::Refresh(shadow.clone(), address, len));
            deferred.refreshed_last.insert(ptr, idx);
        }
        (address, end)
    }

    /// Notes a shader UAV write declared while binding a Draw/Dispatch command
    /// that has not yet been recorded onto `self.list`. Call
    /// [`HostList::commit_in_list_writes`] right after the command is recorded,
    /// or [`HostList::discard_pending_writes`] if the command is dropped.
    pub(crate) fn note_pending_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        if len == 0 || !cross::same_list_sync_on() || shadow.in_place() || !shadow.is_backed() {
            return;
        }
        let (s_start, s_len) = shadow.span();
        let lo = address.max(s_start as usize);
        let hi = address.saturating_add(len).min((s_start + s_len) as usize);
        if lo >= hi {
            return;
        }
        let mut deferred = self.deferred();
        if let Some((prev, p_lo, p_hi)) = deferred.pending_list_writes.last_mut()
            && std::sync::Arc::ptr_eq(prev, shadow)
            && lo <= *p_hi
            && hi >= *p_lo
        {
            *p_lo = (*p_lo).min(lo);
            *p_hi = (*p_hi).max(hi);
            self.has_pending_writes.store(true, Ordering::Relaxed);
            return;
        }
        deferred.pending_list_writes.push((shadow.clone(), lo, hi));
        self.has_pending_writes.store(true, Ordering::Relaxed);
    }

    /// Drops shader writes collected for a command that was not recorded.
    pub(crate) fn discard_pending_writes(&self) {
        if !self.has_pending_writes.load(Ordering::Relaxed) {
            return;
        }
        self.has_pending_writes.store(false, Ordering::Relaxed);
        let mut deferred = self.deferred();
        if !deferred.pending_list_writes.is_empty() {
            deferred.pending_list_writes.clear();
        }
    }

    /// Commits a GPU write that has already been recorded onto `self.list`
    /// (such as `place_copy` or HWRT postbuild `CopyBufferRegion`).
    pub(crate) fn note_committed_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        self.note_pending_write(shadow, address, len);
        self.commit_in_list_writes();
    }

    /// Promotes `pending_list_writes` into `in_list_writes` after the GPU
    /// command that performs them has been recorded. If any *different* shadow
    /// previously refreshed in this list overlaps the newly written span, its
    /// refresh/descriptor read caches are invalidated so the next read triggers
    /// inline same-list GPU forwarding.
    pub(crate) fn commit_in_list_writes(&self) {
        if !cross::same_list_sync_on() || !self.has_pending_writes.load(Ordering::Relaxed) {
            return;
        }
        self.has_pending_writes.store(false, Ordering::Relaxed);
        let invalidated = {
            let mut deferred = self.deferred();
            if deferred.pending_list_writes.is_empty() {
                return;
            }
            let pending = std::mem::take(&mut deferred.pending_list_writes);
            deferred.in_list_write_seq = deferred.in_list_write_seq.saturating_add(1);
            let seq = deferred.in_list_write_seq;
            let mut hit_readers: Vec<usize> = Vec::new();
            for (writer, lo, hi) in pending {
                let w_ptr = std::sync::Arc::as_ptr(&writer) as usize;
                for (&r_ptr, &(r_lo, r_hi)) in &deferred.refreshed_bounds {
                    if r_ptr != w_ptr && r_lo < hi && r_hi > lo && !hit_readers.contains(&r_ptr) {
                        hit_readers.push(r_ptr);
                    }
                }
                if let Some((prev, p_lo, p_hi, p_seq)) = deferred.in_list_writes.last_mut()
                    && std::sync::Arc::ptr_eq(prev, &writer)
                    && *p_seq == seq
                    && lo <= *p_hi
                    && hi >= *p_lo
                {
                    *p_lo = (*p_lo).min(lo);
                    *p_hi = (*p_hi).max(hi);
                } else {
                    deferred.in_list_writes.push((writer, lo, hi, seq));
                }
            }
            self.bump_refresh_gen();
            if !hit_readers.is_empty() {
                for &r_ptr in &hit_readers {
                    deferred.refreshed_last.remove(&r_ptr);
                }
                deferred.refreshed.retain(|&(p, ..)| !hit_readers.contains(&p));
                true
            } else {
                false
            }
        };
        if invalidated {
            self.bump_write_epoch();
            self.changed_something();
        }
    }

    /// Shaders of the list write `[address, address + len)` of a buffer's
    /// host copy: copied back into title memory once the list has run.
    /// Declared once until the list next writes title memory (but with
    /// `VICTORY_DECLARE_ONCE=0`): the dispatches of a frame declared the
    /// same ranges thousands of times, each a step of its own.
    pub(crate) fn defer_gpu_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let mut deferred = self.deferred();
        if let Some(log) = &mut deferred.batch_writes {
            log.note(address as u64, len as u64);
            if len > 0 {
                self.batch_write_state.store(2, Ordering::Relaxed);
            }
        }
        let ptr = std::sync::Arc::as_ptr(shadow) as usize;
        if deferred.refreshed_last.remove(&ptr).is_some() {
            self.bump_refresh_gen();
        }
        let key = (ptr, address, len);
        if deferred.gpu_written.insert(key) || !declare_once() {
            deferred.copies.push(Step::GpuWrite(shadow.clone(), address, len));
        }
    }

    /// A batched clamp was recorded: what shaders are declared to write
    /// from here on is noted for [`HostList::batch_written`]
    /// (`VICTORY_INDIRECT_BATCH=3`).
    pub(crate) fn batch_opened(&self) {
        self.deferred().batch_writes = Some(crate::indirect::batch::WriteLog::default());
        self.batch_write_state.store(1, Ordering::Relaxed);
        self.changed_something();
    }

    /// Shaders of the list write `len` bytes from title `address` on, in
    /// memory no step is deferred for (title memory itself).
    pub(crate) fn note_batch_write(&self, address: u64, len: u64) {
        if len == 0 || self.batch_write_state.load(Ordering::Relaxed) == 0 {
            return;
        }
        if let Some(log) = &mut self.deferred().batch_writes {
            log.note(address, len);
            self.batch_write_state.store(2, Ordering::Relaxed);
        }
    }

    /// Whether shaders may have written any of `len` bytes from title
    /// `address` on since the last batched clamp (true if none was noted).
    pub(crate) fn batch_written(&self, address: u64, len: u64) -> bool {
        match self.batch_write_state.load(Ordering::Relaxed) {
            1 => false,
            0 => true,
            _ => self.deferred().batch_writes.as_ref().is_none_or(|log| log.touches(address, len)),
        }
    }

    /// A read back: once the list has run, `rows` rows of `row` bytes go
    /// from `buffer` (rows 256-byte pitched, see `PlacedFootprint::host_rows`)
    /// to title memory at `dst`, pitched `pitch`. The buffer lives until
    /// the list is reset.
    pub(crate) fn defer_read_back(&self, buffer: crate::texback::ReadBack, dst: *mut u8, [row, rows, pitch]: [usize; 3]) {
        self.deferred().backs.push((buffer, dst as usize, [row, rows, pitch]));
    }

    #[cfg(test)]
    pub(crate) fn defer_texture_back(&self, back: crate::texback::Back) {
        self.deferred().texture_backs.push(back);
    }

    /// Stores `what` (`bytes` of it) at `dst` once the list has run.
    pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
        self.deferred().writes.push((dst as usize, what, bytes));
    }

    /// A mapped upload buffer of at least `size` bytes, alive until the list
    /// is reset: from a pool by size class ([`UPLOAD_SPARE`]), so that it may
    /// hold what an earlier list wrote. Callers write or zero the bytes they
    /// use and copy by offset, never the whole buffer.
    pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // With [`card_steps`] the card may be the one that fills it.
        let shared = card_steps::stage() > 1;
        if upload_pool_most() > 0 {
            let class = size.max(64 << 10).next_power_of_two();
            let chunk = match take_upload(shared, class) {
                Some(chunk) => chunk,
                None => {
                    let (buffer, data) = if shared { host.shared_buffer(class)? } else { host.upload_buffer(class)? };
                    name(&buffer, || format!("list upload, pooled {class:#x}"));
                    {
                        // SAFETY: a live buffer.
                        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                        Chunk { buffer, data: data as usize, gpu, wb: false }
                    }
                }
            };
            let out = (chunk.buffer.clone(), chunk.data as *mut u8);
            self.deferred().pooled.push((chunk, class, shared));
            return Some(out);
        }
        // (Every caller writes all `size` bytes: one taken again may be.)
        let (buffer, data) = if shared {
            recycled(recycle::Kind::Shared, size, |size| host.shared_buffer(size))?
        } else {
            recycled(recycle::Kind::Upload, size, |size| host.upload_buffer(size))?
        };
        name(&buffer, || format!("list upload {size:#x}"));
        self.deferred().hold_upload(buffer.clone(), size);
        Some((buffer, data))
    }

    /// `len` bytes of scratch memory (256-byte aligned; CPU write-back `L0`
    /// when `VICTORY_SCRATCH_WB=1`, otherwise write-combined upload memory)
    /// alive until the list is reset: the host GPU address and the CPU pointer.
    pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
        let (_, gpu, _, data) = self.scratch_alloc(len, false)?;
        Some((gpu, data))
    }

    /// [`HostList::scratch`] and the buffer it lies in, for a descriptor
    /// slot to hold: the slot outlives the list's use of it.
    pub(crate) fn scratch_held(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let (buffer, gpu, _, data) = self.scratch_alloc(len, true)?;
        Some((buffer.expect("need_buffer"), gpu, data))
    }

    /// [`HostList::scratch`]: the buffer, the offset in it and the CPU
    /// pointer.
    fn scratch_at(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let (buffer, _, at, data) = self.scratch_alloc(len, true)?;
        Some((buffer.expect("need_buffer"), at, data))
    }

    /// [`HostList::scratch`]: optional cloned buffer (only when `need_buffer`),
    /// GPU virtual address, byte offset in the buffer, and CPU pointer.
    fn scratch_alloc(&self, len: u64, need_buffer: bool) -> Option<(Option<ID3D12Resource>, u64, u64, *mut u8)> {
        self.scratch_alloc_from(&self.scratch, len, need_buffer)
    }

    /// Acquires a whole pooled shared scratch chunk from `self.shared_scratch`
    /// for lock-free inline bump allocation inside `Deferred::active_shared`
    /// (called once per 64 KiB / 4 MiB chunk instead of per CBV).
    fn scratch_take_shared_chunk(&self, aligned: u64) -> Option<(ID3D12Resource, u64, usize, u64)> {
        let host = host()?;
        let mut s = self.shared_scratch.lock().unwrap_or_else(|e| e.into_inner());
        let size = if s.chunks.is_empty() && aligned <= SCRATCH_FIRST {
            SCRATCH_FIRST
        } else {
            SCRATCH_CHUNK
        };
        let (chunk, size) = take_chunk_kind(host, size, false, true)?;
        let out = (chunk.buffer.clone(), chunk.gpu, chunk.data, size);
        s.chunks.push((chunk, size));
        s.current = s.chunks.len();
        s.used = 0;
        Some(out)
    }

    /// Fast-path pooled chunk allocator for `aligned <= SCRATCH_CHUNK` that
    /// never touches `self.deferred`, so callers holding `self.deferred` can
    /// allocate without dropping and re-acquiring the deferred lock.
    #[allow(dead_code)]
    fn scratch_alloc_chunk(
        &self,
        scratch: &Mutex<Scratch>,
        aligned: u64,
    ) -> Option<(ID3D12Resource, u64, u64, *mut u8)> {
        let host = host()?;
        let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
        let shared = s.shared;
        while s.current < s.chunks.len() && s.used + aligned > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = if s.chunks.is_empty() && aligned <= SCRATCH_FIRST {
                SCRATCH_FIRST
            } else {
                SCRATCH_CHUNK
            };
            let (chunk, size) = take_chunk_kind(host, size, !shared && scratch_wb(host), shared)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let chunk = &s.chunks[s.current].0;
        let at = s.used;
        let gpu = chunk.gpu + at;
        let ptr = (chunk.data + at as usize) as *mut u8;
        let out_buf = chunk.buffer.clone();
        s.used += aligned;
        Some((out_buf, gpu, at, ptr))
    }

    fn scratch_alloc_from(
        &self,
        scratch: &Mutex<Scratch>,
        len: u64,
        need_buffer: bool,
    ) -> Option<(Option<ID3D12Resource>, u64, u64, *mut u8)> {
        let host = host()?;
        let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
        let shared = s.shared;
        let len = len.max(1).next_multiple_of(256);
        if len > SCRATCH_CHUNK {
            drop(s);
            // One-shot streaming allocation (>4 MiB): stay write-combined for upload scratch to avoid L3 eviction.
            let (buffer, data) = if shared { host.shared_buffer(len)? } else { host.upload_buffer(len)? };
            name(&buffer, || format!("list {}scratch {len:#x}", if shared { "shared " } else { "" }));
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            let out_buf = need_buffer.then(|| buffer.clone());
            self.deferred().hold_upload(buffer, len);
            return Some((out_buf, gpu, 0, data));
        }
        // The chunk in use while `len` fits in what is left of it, else the
        // next one (a list's first chunk may be a small one).
        while s.current < s.chunks.len() && s.used + len > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = if s.chunks.is_empty() && len <= SCRATCH_FIRST {
                SCRATCH_FIRST
            } else {
                SCRATCH_CHUNK
            };
            let (chunk, size) = take_chunk_kind(host, size, !shared && scratch_wb(host), shared)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let chunk = &s.chunks[s.current].0;
        let at = s.used;
        let gpu = chunk.gpu + at;
        let ptr = (chunk.data + at as usize) as *mut u8;
        let out_buf = need_buffer.then(|| chunk.buffer.clone());
        s.used += len;
        Some((out_buf, gpu, at, ptr))
    }

    /// The bytes of scratch chunks the list holds now (after a reset:
    /// none while lists share their chunks).
    pub(crate) fn scratch_kept(&self) -> u64 {
        [&self.scratch, &self.shared_scratch]
            .into_iter()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).chunks.iter().map(|c| c.1).sum::<u64>())
            .sum()
    }

    /// Returns the cached [`ID3D12GraphicsCommandList6`] for zero-QI `DispatchMesh`.
    #[inline]
    pub(crate) fn list6(&self) -> Option<&ID3D12GraphicsCommandList6> {
        self.list6.as_ref()
    }

    /// Returns the cached [`ID3D12GraphicsCommandList7`] when D3D12 Enhanced
    /// Barriers are supported on this host.
    #[inline]
    pub(crate) fn enhanced_list7(&self) -> Option<&ID3D12GraphicsCommandList7> {
        self.list7.as_ref()
    }

    /// Whether per-list indirect budget telemetry (`MESH_GROUPS`, `BUDGET_NOTES`)
    /// is written by the clamp shaders and read back at list close. Enabled by
    /// default in `diagnostics` and test builds (or `VICTORY_INDIRECT_STATS=1`);
    /// off in release builds to skip per-list `UAV -> COPY_SOURCE` drains,
    /// `CopyBufferRegion`, `Step::Host` closures, and CPU `Budget` buffers.
    #[inline]
    pub(crate) fn indirect_stats() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            if let Some(v) = std::env::var_os("VICTORY_INDIRECT_STATS") {
                v != "0"
            } else {
                cfg!(feature = "diagnostics") || cfg!(test)
            }
        })
    }

    /// The host address of the list's indirect-work budget, zeroed at each
    /// submission of the list from the first use after a reset on.
    #[allow(dead_code)]
    pub(crate) fn budget(&self) -> Option<u64> {
        let (card, gpu, _, needs_copy_barrier) = self.budget_target()?;
        if needs_copy_barrier {
            self.finish_card_budget_barrier(&card);
        }
        Some(gpu)
    }

    /// The host resource and GPU address of the list's indirect-work budget,
    /// zeroed at each submission from the first use after a reset on, together
    /// with `(already_used, needs_copy_barrier)`:
    /// - `already_used`: whether an earlier clamp in this recording already initialized it.
    /// - `needs_copy_barrier`: whether `zero_card_budget` just emitted
    ///   `WriteBufferImmediate` under Enhanced Barriers and deferred the
    ///   `COPY/COPY_DEST -> COMPUTE_SHADING/UNORDERED_ACCESS` barrier so the
    ///   caller can fuse it into its first clamp's pre-barrier group.
    pub(crate) fn budget_target(&self) -> Option<(ID3D12Resource, u64, bool, bool)> {
        self.budget_target_with_stats(Self::indirect_stats())
    }

    pub(crate) fn budget_target_with_stats(
        &self,
        stats: bool,
    ) -> Option<(ID3D12Resource, u64, bool, bool)> {
        let card = self.card_budget.get_or_init(|| self.make_card_budget()).as_ref();
        if !stats
            && let Some(card) = card
        {
            let mut deferred = self.deferred();
            let already_used = deferred.budget_zeroed;
            let needs_copy_barrier = if !already_used {
                deferred.budget_zeroed = true;
                drop(deferred);
                self.zero_card_budget(card, false)
            } else {
                drop(deferred);
                false
            };
            // SAFETY: a live buffer owned by `self`.
            let gpu = unsafe { card.GetGPUVirtualAddress() };
            return Some((card.clone(), gpu, already_used, needs_copy_barrier));
        }
        // (`VICTORY_BUDGET_PACK=1`: a slot of a shared buffer; memory stack by skornuta,
        // skornuta/victory-memory-stack 57fb136, GPL-3.0.)
        let budget = self.budget.get_or_init(Budget::new).as_ref()?;
        let (buffer, offset) = budget.place();
        let data = budget.data();
        let mut deferred = self.deferred();
        let already_used = deferred.budget_zeroed;
        let mut needs_copy_barrier = false;
        if !already_used {
            deferred.budget_zeroed = true;
            let at = data;
            // SAFETY: the list's own mapped words, written before it runs.
            // The words after the budget hold what the clamp noted about the
            // list's last run (mesh dispatches: the largest group count
            // asked for, the groups asked in all; the records refused, the
            // largest cost; with the card's copy, as
            // the list's end copied them here): taken, then zeroed.
            let notes = Box::new(move || unsafe {
                let words = at as *mut u32;
                let (largest, all) = (words.add(1).read_volatile(), words.add(2).read_volatile());
                MESH_GROUPS[0].fetch_max(u64::from(largest), Ordering::Relaxed);
                MESH_GROUPS[1].fetch_add(u64::from(all), Ordering::Relaxed);
                let (refused, biggest) = (words.add(3).read_volatile(), words.add(4).read_volatile());
                BUDGET_NOTES[0].fetch_add(u64::from(refused), Ordering::Relaxed);
                BUDGET_NOTES[1].fetch_max(u64::from(biggest), Ordering::Relaxed);
                for k in 0..5 {
                    words.add(k).write_volatile(0);
                }
            });
            deferred.copies.push(Step::Host(notes, (0, 0)));
            drop(deferred);
            if let Some(card) = card {
                needs_copy_barrier = self.zero_card_budget(card, true);
            }
        } else {
            drop(deferred);
        }
        if let Some(card) = card {
            // SAFETY: a live buffer owned by `self`.
            let gpu = unsafe { card.GetGPUVirtualAddress() };
            Some((card.clone(), gpu, already_used, needs_copy_barrier))
        } else {
            // SAFETY: a live buffer; a packed budget lies `offset` into its own.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() + offset };
            Some((buffer.clone(), gpu, already_used, false))
        }
    }

    /// The budget's words in the card's own memory, if
    /// the list can zero them itself (`WriteBufferImmediate`).
    fn make_card_budget(&self) -> Option<ID3D12Resource> {
        self.list.cast::<ID3D12GraphicsCommandList2>().ok()?;
        let buffer = uav_pool::take_uav(host()?, uav_pool::CARD_BUDGET_BYTES)?;
        name(&buffer, || "indirect budget".to_owned());
        Some(buffer)
    }

    /// Records, before the list's first clamp, the zeroing of the card's
    /// copy of the budget. Under Enhanced Barriers `card` stays in `COMMON`
    /// and this returns `true` so the caller fuses `COPY -> COMPUTE_SHADING`
    /// into its pre-barrier group; under legacy barriers it transitions
    /// `COMMON -> COPY_DEST -> UNORDERED_ACCESS` and returns `false`.
    fn zero_card_budget(&self, card: &ID3D12Resource, zero_stats: bool) -> bool {
        let Ok(list2) = self.list.cast::<ID3D12GraphicsCommandList2>() else {
            return false;
        };
        // SAFETY: a live buffer.
        let at = unsafe { card.GetGPUVirtualAddress() };
        let zeros = [0u64, 4, 8, 12, 16].map(|offset| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
            Dest: at + offset,
            Value: 0,
        });
        let count = if zero_stats { zeros.len() as u32 } else { 1 };
        if self.enhanced_list7().is_some() {
            // SAFETY: an open list; `card` stays in `COMMON` under Enhanced
            // Barriers, written via `WriteBufferImmediate` (`COPY`/`COPY_DEST`).
            // The caller fuses `COPY -> COMPUTE_SHADING` into its pre-barrier.
            unsafe {
                list2.WriteBufferImmediate(count, zeros.as_ptr(), None);
            }
            return true;
        }
        // SAFETY: an open list; the buffer is the list's own and in the
        // common state at the start of every recording.
        unsafe {
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list2.WriteBufferImmediate(count, zeros.as_ptr(), None);
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
        false
    }

    /// Emits the standalone `COPY/COPY_DEST -> COMPUTE_SHADING/UNORDERED_ACCESS`
    /// Enhanced Barrier for a freshly zeroed `card` budget buffer if a clamp
    /// caller returned early before fusing it into its pre-barrier group.
    pub(crate) fn finish_card_budget_barrier(&self, card: &ID3D12Resource) {
        let Some(list7) = self.enhanced_list7() else {
            return;
        };
        // SAFETY: an open list; `card` stays in `COMMON` under Enhanced Barriers.
        unsafe {
            let barrier = D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COPY,
                SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                pResource: std::mem::transmute_copy(card),
                Offset: 0,
                Size: u64::MAX,
            };
            list7.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: &barrier,
                },
            }]);
        }
    }

    /// Before the list closes, if this recording charged the card's copy
    /// of the budget: its notes on mesh records go to the mapped words
    /// (read at the next submission), and it goes back to common.
    /// Under Enhanced Barriers without [`Self::indirect_stats`], `card` stays
    /// in `COMMON` and needs no trailing barrier or PCIe copy.
    fn card_budget_out(&self) {
        let enhanced = self.enhanced_list7();
        if enhanced.is_some() && !Self::indirect_stats() {
            return;
        }
        if !self.deferred().budget_zeroed || close_lean() >= 1 {
            return;
        }
        let Some(Some(card)) = self.card_budget.get() else {
            return;
        };
        if !Self::indirect_stats() {
            // Return the card budget buffer cleanly to COMMON for the next recording.
            // SAFETY: an open list; `card` was left in `UNORDERED_ACCESS` by `zero_card_budget`.
            unsafe {
                crate::barstat::rb(&self.list, &[transition(
                    card,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            return;
        }
        let Some(Some(budget)) = self.budget.get() else {
            return;
        };
        let (mapped, offset) = budget.place();
        if let Some(list7) = enhanced {
            // SAFETY: an open list; both buffers are the list's own and stay in
            // `COMMON` under Enhanced Barriers.
            unsafe {
                let barrier = D3D12_BUFFER_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                    SyncAfter: D3D12_BARRIER_SYNC_COPY,
                    AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    pResource: std::mem::transmute_copy(card),
                    Offset: 0,
                    Size: u64::MAX,
                };
                list7.Barrier(&[D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_BUFFER,
                    NumBarriers: 1,
                    Anonymous: D3D12_BARRIER_GROUP_0 {
                        pBufferBarriers: &barrier,
                    },
                }]);
                self.list.CopyBufferRegion(mapped, offset + 4, card, 4, 16);
            }
            return;
        }
        // SAFETY: an open list; both buffers are the list's own. The
        // mapped one is promoted from common to the copy destination.
        unsafe {
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            self.list.CopyBufferRegion(mapped, offset + 4, card, 4, 16);
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
    }

    /// A device-local unordered-access buffer of at least `size` bytes for
    /// clamped indirect arguments, reused across executions and resets of the
    /// list. Smaller buffers replaced mid-list stay alive until
    /// [`HostList::reset`].
    pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
        let needed = size.max(crate::ahead::SIZE);
        let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((buffer, cap)) = &*slot
            && *cap >= needed
        {
            return Some(buffer.clone());
        }
        let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
        let alloc = uav_pool::uav_bucket_size(prev.saturating_mul(2).max(needed));
        let buffer = uav_pool::take_uav(host()?, alloc)?;
        name(&buffer, || format!("indirect arguments {alloc:#x}"));
        let old = slot.replace((buffer.clone(), alloc));
        drop(slot);
        if let Some((old_buf, old_cap)) = old {
            // It ends the list common, as every scratch buffer does.
            self.indirect_common(&old_buf);
            self.deferred().retired_uavs.push((old_buf, old_cap));
        }
        Some(buffer)
    }

    /// Where the next batch of clamped records goes: a device-local buffer
    /// the list keeps from recording to recording, the batch's place in it
    /// and the state the buffer is in. Round-robins across 4 scratch buffers
    /// so consecutive batches avoid `INDIRECT_ARGUMENT -> UAV` drain stalls
    /// waiting on earlier indirect executions.
    pub(crate) fn batch_place(&self) -> Option<(ID3D12Resource, u32, D3D12_RESOURCE_STATES)> {
        use crate::indirect::batch::{JOBS, SLOT};
        const RING: usize = 4;
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let n = args.1 as usize;
        let bank = n / (RING * BATCHES as usize);
        let in_bank = n % (RING * BATCHES as usize);
        let buf_idx = bank * RING + (in_bank % RING);
        let slot = (in_bank / RING) as u32;
        while args.0.len() <= buf_idx {
            // One a list that has run gave back ([`HostList::reset`]), else a
            // new one.
            let spare = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let made = match spare {
                Some(spare) => spare,
                None => {
                    let size = uav_pool::BATCH_ARGS_BYTES;
                    let made = uav_pool::take_uav(host()?, size)?;
                    name(&made, || format!("indirect batches {size:#x}"));
                    made
                }
            };
            args.0.push(made);
        }
        args.1 += 1;
        // (Its first batch finds it as the recording before left it:
        // `batches_common`.)
        let state = if slot == 0 { D3D12_RESOURCE_STATE_COMMON } else { D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT };
        Some((args.0[buf_idx].clone(), slot * JOBS * SLOT, state))
    }

    /// Before the list closes: the buffers of `HostList::between` go back to
    /// the common state, so repeated submissions and pool reuse find them so.
    fn between_common(&self) {
        let between = std::mem::take(&mut self.deferred().between_uavs);
        if between.is_empty() {
            return;
        }
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = between
            .iter()
            .map(|(b, _)| transition(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON))
            .collect();
        // SAFETY: an open list and live buffers this recording left in
        // `COPY_SOURCE`.
        unsafe { self.list.ResourceBarrier(&barriers) };
        self.deferred().retired_uavs.extend(between);
    }

    /// Before the list closes: the scratch buffers of the batched clamps go
    /// back to the common state, where the next recording expects them.
    /// Under Enhanced Barriers they stay in `COMMON` throughout the recording.
    fn batches_common(&self) {
        const RING: usize = 4;
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let n = std::mem::take(&mut args.1) as usize;
        if n == 0 || close_lean() >= 2 || self.enhanced_list7().is_some() {
            return;
        }
        let bank = (n - 1) / (RING * BATCHES as usize);
        let in_bank = (n - 1) % (RING * BATCHES as usize);
        let used = (bank * RING + (in_bank + 1).min(RING)).min(args.0.len());
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = args.0[..used]
            .iter()
            .map(|b| transition(b, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON))
            .collect();
        if !barriers.is_empty() {
            // SAFETY: an open list and live buffers this recording left in
            // `INDIRECT_ARGUMENT`.
            unsafe { crate::barstat::rb(&self.list, &barriers) };
        }
    }

    /// Moves `scratch` back to the common state if a clamp left it readable
    /// as indirect arguments ([`HostList::indirect_readable`]): where the
    /// list's first clamp expects it. Done before the list closes and before
    /// a bigger scratch buffer replaces it: one barrier per list (where
    /// there was one per indirect execution), and the list ends as it
    /// begins however it is submitted. Under Enhanced Barriers `scratch`
    /// stays in `COMMON` and needs no trailing transition.
    fn indirect_common(&self, scratch: &ID3D12Resource) {
        {
            let mut deferred = self.deferred();
            if deferred.indirect_readable != scratch.as_raw() as usize {
                return;
            }
            deferred.indirect_readable = 0;
        }
        if self.enhanced_list7().is_some() {
            return;
        }
        let barrier = transition(
            scratch,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COMMON,
        );
        // SAFETY: an open list and a live buffer this recording left in
        // `INDIRECT_ARGUMENT`.
        unsafe { crate::barstat::rb(&self.list, &[barrier]) };
    }

    /// The state the list's indirect scratch buffer `scratch` is in at this
    /// point of the recording: indirect arguments if a clamp in this
    /// recording left it so ([`HostList::indirect_readable`]), otherwise
    /// common: the state a buffer is made in, and the one a recording
    /// leaves it in when it closes or replaces it ([`HostList::indirect_common`]).
    pub(crate) fn indirect_state(&self, scratch: &ID3D12Resource) -> D3D12_RESOURCE_STATES {
        if self.deferred().indirect_readable == scratch.as_raw() as usize {
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        } else {
            D3D12_RESOURCE_STATE_COMMON
        }
    }

    /// A clamp recorded in this list left `scratch` readable as indirect
    /// arguments. It stays so for every execution that reads it, until the
    /// next clamp moves it back to unordered access.
    pub(crate) fn indirect_readable(&self, scratch: &ID3D12Resource) {
        self.deferred().indirect_readable = scratch.as_raw() as usize;
    }

    /// Keeps `object` alive until the list is reset.
    pub(crate) fn keep(&self, object: &impl Interface) {
        if let Ok(object) = object.cast::<windows::core::IUnknown>() {
            self.deferred().kept.push(object);
        }
    }

    /// Keeps `resource` alive until the list is reset, deduplicating per-list
    /// via a thread-local fast filter + `deferred.bound` so repeated barriers
    /// referencing the same shadow buffers do zero mutex locks, zero
    /// `QueryInterface` calls, and zero COM `AddRef`/`Release` churn.
    pub(crate) fn keep_resource(&self, resource: &ID3D12Resource) {
        struct KeptFilter {
            list_ptr: usize,
            reset_gen: u64,
            seen: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
        }
        thread_local! {
            static KEPT_FILTER: std::cell::RefCell<KeptFilter> = std::cell::RefCell::new(KeptFilter {
                list_ptr: 0,
                reset_gen: 0,
                seen: Default::default(),
            });
        }
        let list_ptr = std::ptr::from_ref(self) as usize;
        let reset_gen = self.reset_gen.load(Ordering::Relaxed);
        let raw = resource.as_raw() as usize;
        let fresh_here = KEPT_FILTER.with_borrow_mut(|f| {
            if f.list_ptr != list_ptr || f.reset_gen != reset_gen {
                f.list_ptr = list_ptr;
                f.reset_gen = reset_gen;
                f.seen.clear();
            }
            f.seen.insert(raw)
        });
        if !fresh_here {
            return;
        }
        let mut deferred = self.deferred();
        if deferred.bound.insert(raw) {
            deferred.kept.push(resource.clone().into());
        }
    }

    /// Whether this is the first time since the reset that the list asks
    /// about `key` (a texture to bring up to date).
    pub(crate) fn first_use(&self, key: usize) -> bool {
        self.deferred().textures.insert(key)
    }

    /// Whether `key` was asked about ([`HostList::first_use`]) since the
    /// reset.
    pub(crate) fn used(&self, key: usize) -> bool {
        self.deferred().textures.contains(&key)
    }

    /// Runs `f` against this list's `used` set under one uncontended per-list lock.
    #[cfg(not(feature = "diagnostics"))]
    pub(crate) fn all_used(
        &self,
        f: impl FnOnce(&std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>) -> bool,
    ) -> bool {
        f(&self.deferred().textures)
    }

    /// Record the velocity-pass camera in this list's command order.
    pub(crate) fn record_framegen_camera(
        &self,
        record: impl FnOnce(&mut crate::streamline::fsr::camera::Recording),
    ) {
        record(&mut self.deferred().framegen_camera);
    }

    /// The list recorded upscaling `id` (`crate::streamline`).
    pub(crate) fn mark_upscale(&self, id: u64) {
        if crate::streamline::fsr::ml_active() {
            self.record_framegen_camera(|camera| camera.mark_upscale());
        }
        self.upscale.store(id, Ordering::Relaxed);
    }

    /// The upscaling the list recorded, taken (0 for none).
    pub(crate) fn take_upscale(&self) -> u64 {
        self.upscale.swap(0, Ordering::Relaxed)
    }

    /// The list recorded copy `id` of the colour without the interface
    /// (`crate::streamline`, frame generation).
    pub(crate) fn mark_hudless(&self, id: u64) {
        self.hudless.store(id, Ordering::Relaxed);
    }

    /// The copy the list recorded (0 for none).
    pub(crate) fn hudless(&self) -> u64 {
        self.hudless.load(Ordering::Relaxed)
    }

    /// As [`HostList::hudless`], taken.
    pub(crate) fn take_hudless(&self) -> u64 {
        self.hudless.swap(0, Ordering::Relaxed)
    }

    /// Runs `work` when the list is submitted, in order with its copies.
    /// `work` may write title memory (refreshes after it copy again).
    pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Run(Box::new(work)));
        deferred.title_written();
        self.bump_refresh_gen();
        drop(deferred);
        self.bump_write_epoch();
        self.changed_something();
    }

    /// As [`HostList::defer`], for work that writes only host memory.
    pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work), (0, 0)));
    }

    /// As [`HostList::defer_host`], for work that reads `len` bytes of title
    /// memory at `from`.
    pub(crate) fn defer_host_read(&self, from: usize, len: usize, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work), (from, from + len)));
    }

    /// Brings a texture's staging buffer up to date when the list is
    /// submitted, keeping it alive until the list is reset.
    pub(crate) fn defer_texture(&self, staging: std::sync::Arc<crate::texture::Staging>) {
        self.deferred().copies.push(Step::Texture(staging));
    }

    /// [`HostList::defer_texture`] of a texture whose upload the list's
    /// prelude records if the check finds it due
    /// (`crate::texture::prelude_uploads`; [`HostList::prelude_uploads`]).
    pub(crate) fn defer_prelude_upload(&self, upload: crate::texture::PreludeUpload) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Texture(upload.staging()));
        deferred.prelude_uploads.push(upload);
        self.has_prelude_uploads.store(true, Ordering::Relaxed);
    }

    /// At submission, after the list's steps: the textures whose upload its
    /// prelude records, each with whether it is the first upload into its
    /// host copy. Their staging buffers are refreshed first (those the
    /// submission's steps left pending). Ported from
    /// Belobug/VIctory-Belobug-AMD 5d6bd84.
    fn prelude_uploads(&self, batch: &mut Batch) -> Vec<(crate::texture::PreludeUpload, bool)> {
        if !self.has_prelude_uploads.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let waiting = self.deferred().prelude_uploads.clone();
        if waiting.is_empty() {
            return Vec::new();
        }
        batch.refresh_textures();
        waiting
            .into_iter()
            .filter_map(|upload| upload.finish_refresh().map(|first| (upload, first)))
            .collect()
    }

    /// A copy source owned exclusively by this list until reset after its
    /// last execution. A different list can prepare its movie plane concurrently.
    pub(crate) fn plane_upload(
        &self,
        size: u64,
        read: (usize, usize),
        fill: impl Fn(usize) + Send + 'static,
    ) -> Option<ID3D12Resource> {
        let (chunk, size) = take_chunk(host()?, size, false)?;
        // Hold frame generation off for the presents that show this movie
        // plane; generated frames interpolate the still letterbox edges.
        // Ordinary one-byte UI textures can match Bink's exact `R8_UNORM`
        // luma shape too, so only an open Bink movie may turn this upload into
        // a movie sign; the dedicated upload buffer stays as it was.
        crate::streamline::note_plane_upload();
        let source = chunk.buffer.clone();
        let destination = chunk.data;
        let mut deferred = self.deferred();
        deferred.plane_uploads.push((chunk, size));
        deferred.copies.push(Step::Plane(read, Box::new(move || fill(destination))));
        Some(source)
    }

    /// Runs the list's submission-time steps; refreshes go into `batch`
    /// (the title's big buffers, a 174 MB one among them, are read by most
    /// lists of a submission, through many ranges). Copies and fills that
    /// `taken` names (by their place) are left out: they are done on the
    /// card ([`card_steps`]).
    fn run_deferred(&self, batch: &mut Batch, air: &[(usize, usize)], taken: impl Fn(usize) -> bool) {
        #[cfg(feature = "diagnostics")]
        use crate::copystat::{C, add};
        let def = self.deferred();
        if def.copies.is_empty() && def.coming_bundle.is_none() {
            return;
        }
        // When `refresh_front` already brought all pre-write refreshes up to date
        // and no write has occurred yet in this submission, a list containing
        // solely `Step::Refresh` steps has zero remaining CPU work.
        #[cfg(not(feature = "diagnostics"))]
        if batch.front && !batch.post_write && def.is_pure_refresh() {
            return;
        }
        // The time and the bytes of the copies and fills, some 13,000 a
        // frame between 20,000 refreshes: summed here and added once.
        let (mut us, mut bytes) = (std::time::Duration::ZERO, 0u64);
        #[cfg(feature = "diagnostics")]
        let (mut copies, mut refreshes, mut refreshed) = (0u64, 0u64, 0u64);
        let mut run_one = |i: usize, step: &Step, batch: &mut Batch| {
            if matches!(step, Step::Copy(..) | Step::Fill(..)) && taken(i) {
                if matches!(step, Step::Copy(..)) {
                    batch.post_write = true;
                }
                return;
            }
            let (started, copied) = match step {
                &Step::Copy(dst, src, len) => {
                    let started = std::time::Instant::now();
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    batch.post_write = true;
                    batch.fill();
                    batch.title_written_range(dst, len);
                    // Into a heap's records: the rounds asked for earlier
                    // did not see it (`crate::heap_marks`).
                    if crate::heap_marks::on() && crate::descriptor::in_shader_heap(dst, len) {
                        crate::heap_marks::prep_wrote();
                    }
                    crate::port::copied(dst, src, len);
                    copy_mapped(dst as *mut u8, src as *const u8, len, true);
                    // With the submission's one asking: the journal learns it.
                    crate::watch::wrote(dst, len);
                    // What the card holds there may be another value although
                    // ours did not change.
                    crate::shadow::send_copied(dst, len);
                    (started, len)
                }
                &Step::Fill(dst, src, len, _) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    crate::port::filled(src, len);
                    if wide_refresh() {
                        batch.fills.push((dst, src, len));
                        bytes += len as u64;
                        return;
                    } else {
                        let started = std::time::Instant::now();
                        copy_mapped(dst as *mut u8, src as *const u8, len, false);
                        (started, len)
                    }
                }
                Step::Placed(p) => {
                    let started = std::time::Instant::now();
                    batch.post_write = true;
                    if crate::heap_marks::on() && crate::descriptor::in_shader_heap(p.dst, p.len) {
                        crate::heap_marks::prep_wrote();
                    }
                    let free = !touches(air, p.src, p.src + p.len) && !touches(air, p.dst, p.dst + p.len);
                    if free {
                        batch.fill();
                        batch.title_written_range(p.dst, p.len);
                    }
                    if let Some(bytes) = p.prepare(free) {
                        batch.placed.push((p.shadow.clone(), p.dst, bytes));
                    }
                    (started, p.len)
                }
                Step::Refresh(shadow, address, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        refreshes += 1;
                        refreshed += *len as u64;
                    }
                    batch.add(shadow, *address, *len);
                    return;
                }
                Step::Run(work) | Step::Host(work, _) => {
                    #[cfg(feature = "diagnostics")]
                    let started = std::time::Instant::now();
                    if matches!(step, Step::Run(_)) {
                        batch.post_write = true;
                        batch.fill();
                        batch.title_written();
                        // (It may write anywhere, a heap's records too.)
                        if crate::heap_marks::on() {
                            crate::heap_marks::prep_wrote();
                        }
                    }
                    let _step = crate::timeline::span("a step of ours");
                    work();
                    // It wrote title memory, where is not known here: the
                    // submission's one asking ends, later refreshes ask anew.
                    if matches!(step, Step::Run(_)) {
                        crate::watch::ask_once_end();
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, started.elapsed().as_micros() as u64);
                    }
                    return;
                }
                Step::GpuWrite(shadow, address, len) => {
                    batch.post_write = true;
                    // The shaders start from the title's data: this copy's
                    // pending refresh first. The other copies' wait for
                    // the next flush of all (flushing all of them at every
                    // range a dispatch writes made thousands of write-watch
                    // askings a frame).
                    batch.flush_one(shadow);
                    #[cfg(feature = "diagnostics")]
                    add(C::GpuWrites, 1);
                    if batch.note_gpu_write(shadow, *address, *len) {
                        #[cfg(feature = "diagnostics")]
                        let snapshot = std::time::Instant::now();
                        shadow.writing(*address, *len);
                        #[cfg(feature = "diagnostics")]
                        add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
                    }
                    return;
                }
                Step::Texture(staging) => {
                    if batch.staging_due(staging) {
                        batch.due.push(staging.clone());
                        if !wide_refresh() {
                            batch.refresh_textures();
                        }
                    }
                    return;
                }
                Step::Plane((_, len), fill) => {
                    let started = std::time::Instant::now();
                    fill();
                    PREPARING[2].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                    PREPARING[3].fetch_add(*len as u64, Ordering::Relaxed);
                    return;
                }
            };
            us += started.elapsed();
            bytes += copied as u64;
        };
        // Use the precomputed summary built during `HostList::close`:
        // - Before any write in the submission (`batch.front && !batch.post_write`),
        //   every `hoist_spans` refresh is already covered by `batch.ahead`.
        // - Once `batch.post_write` is true (or without `refresh_front`), emit
        //   one coalesced `batch.add` per unique `hoist_spans` shadow instead of
        //   scanning thousands of individual `Step::Refresh` entries, then run
        //   only `non_refresh` (or `post_steps` when this list has refreshes
        //   blocked by a local `Copy`/`Placed`/`Run` or same-shadow `GpuWrite`).
        #[cfg(not(feature = "diagnostics"))]
        let summary = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len());
        #[cfg(feature = "diagnostics")]
        let summary: Option<&DeferredSummary> = None;
        let coming_split = def.coming_bundle.as_ref().and_then(|(at, cb)| {
            let split = (*at).min(def.copies.len());
            let has_pre_write = def.copies[..split]
                .iter()
                .any(|s| matches!(s, Step::Copy(..) | Step::Placed(_) | Step::Run(_) | Step::GpuWrite(..)));
            has_pre_write.then_some((split, cb))
        });
        if let Some((split, cb)) = coming_split {
            for (i, step) in def.copies[..split].iter().enumerate() {
                run_one(i, step, batch);
            }
            if !batch.front || batch.post_write {
                for &(ref shadow, from, to, _) in &cb.spans {
                    batch.add(shadow, from, to - from);
                }
            }
            for (i, step) in def.copies[split..].iter().enumerate() {
                run_one(split + i, step, batch);
            }
        } else {
            if (!batch.front || batch.post_write)
                && let Some((_, cb)) = &def.coming_bundle
            {
                for &(ref shadow, from, to, _) in &cb.spans {
                    batch.add(shadow, from, to - from);
                }
            }
            if let Some(s) = summary {
                if !batch.front || batch.post_write {
                    for &(span_idx, from, to) in &s.hoist_spans {
                        batch.add(&s.spans[span_idx].0, from, to - from);
                    }
                }
                let steps = if s.has_local_post_refresh {
                    s.post_steps.as_slice()
                } else {
                    s.non_refresh.as_slice()
                };
                for &idx_u32 in steps {
                    let i = idx_u32 as usize;
                    run_one(i, &def.copies[i], batch);
                }
            } else {
                for (i, step) in def.copies.iter().enumerate() {
                    run_one(i, step, batch);
                }
            }
        }
        PREPARING[0].fetch_add(us.as_micros() as u64, Ordering::Relaxed);
        PREPARING[1].fetch_add(bytes, Ordering::Relaxed);
        crate::cores::log::note(crate::cores::log::COPIES, us.as_micros() as u64);
        SPLIT[7].fetch_add(us.as_nanos() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            add(C::Copies, copies);
            add(C::CopyBytes, bytes);
            add(C::Refreshes, refreshes);
            add(C::RefreshBytes, refreshed);
        }
    }
}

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
        self.1[i].fetch_add((now - self.0.replace(now)).as_nanos() as u64, Ordering::Relaxed);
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
        tracing::info!(
            "front_detail/f: sort={:.2} tex_sum={:.2} large_sum={:.2} small_sum={:.2} tail_sum={:.2} (tex={:.2} large={:.2} peak={:.2}ms/{}KB/ww={}/card={}) copylock={:.2} ms | sub_fallback={:.1} under={:.0}/{:.0} [ask={:.2} scan={:.2} mlock={:.2} merge={:.2} fin={:.2}] | s1[snap={:.2} stale={:.2} settle={:.2} nc_scan={:.2} nc_dirty={:.2} nc_copy={:.2} (alloc={:.2} cp={:.2} cmt={:.2} miss={:.1} wb={}) nc_wait={:.2} jobs={:.0} nc_mb={:.1}] | pcov_d(blk={:.0} vp={:.0}/{:.2}ms def={:.0} fail={:.0} hot={:.0} fb={:.0})",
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

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
/// 4096-bit (512 B, L1-resident) Bloom filter over non-carded `Batch::spans`
/// shadow pointer keys, populated once inside [`Batch::copy_spans`] while each
/// `Arc<Shadow>` is already hot in L1.
struct NoncardedBloom([u64; 64]);

impl Default for NoncardedBloom {
    fn default() -> Self {
        Self([0u64; 64])
    }
}

impl NoncardedBloom {
    #[inline]
    fn clear(&mut self) {
        self.0 = [0u64; 64];
    }

    #[inline]
    fn insert(&mut self, key: usize) {
        let h = ((key >> 5) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52;
        self.0[(h >> 6) as usize] |= 1u64 << (h & 63);
    }

    #[inline]
    fn might_contain(&self, key: usize) -> bool {
        let h = ((key >> 5) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52;
        self.0[(h >> 6) as usize] & (1u64 << (h & 63)) != 0
    }
}

#[derive(Default)]
struct Batch {
    refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// or due to be, mapped to their title-memory `[from, to)` span.
    textures: ByCopy<(usize, usize)>,
    /// Those due ([`Batch::refresh_textures`]).
    due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes).
    fills: Vec<(usize, usize, usize)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_ahead`]).
    ahead: ByCopy<(usize, usize)>,
    /// Flat per-`spans` index table of `(from, to)` refreshed by `refresh_front`
    /// (`(usize::MAX, 0)` when unset or invalidated), avoiding 15K+ `ahead`
    /// HashMap insertions per frame.
    ahead_spans: Vec<(usize, usize)>,
    /// 1-entry cache of the last `(shadow_key, from, to)` hit in `ahead`.
    last_ahead: (usize, usize, usize),
    /// Reusable snapshot of `watch`'s `ahead` ranges across flushes (zero alloc).
    ahead_snap: Vec<(usize, usize)>,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    front: bool,
    /// True once `run_deferred` has executed any `GpuWrite`, `Copy`, `Placed`,
    /// or `Run` step that can invalidate `ahead`.
    post_write: bool,
    /// Per copy the submission refreshes, the span of all its refreshes, in
    /// the order the copies first come ([`Batch::copy_spans`]); where each
    /// copy (by address) is in it.
    spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    spans_at: ByCopy<usize>,
    /// Pre-filtered `(shadow_ptr_key, span_idx)` of non-carded, non-in-place
    /// shadows in `spans`, plus a 4096-bit Bloom filter over their keys so
    /// `cross::stage_noncarded_conflicts` and `cross::collect_noncarded_reads`
    /// never rescan carded shadows.
    noncarded_spans: Vec<(usize, u32)>,
    noncarded_bloom: NoncardedBloom,
    /// Room for the submission's one asking's ranges, and for
    /// [`Batch::refresh_front`]'s walk over the steps.
    ranges: Vec<(usize, usize)>,
    touches: Vec<Touch>,
    front_at: ByCopy<usize>,
    front_spans: Vec<(usize, usize, usize)>,
    front_work: Vec<(usize, usize, usize)>,
    front_given: Vec<u32>,
    /// True per `spans` entry iff any `Step::Refresh` of that shadow occurs
    /// after a write/run that blocks hoisting to `refresh_front` (so
    /// `run_deferred` may refresh it after `refresh_front`).
    front_post_refresh: Vec<bool>,
    /// Title-memory write ranges `(dst, end)` from `Step::Copy`/`Step::Placed`
    /// collected during `copy_spans` before any `Step::Run`.
    front_title_writes: Vec<(usize, usize)>,
    /// Conflicting non-carded shadows whose post-`Step::Copy` refreshes are
    /// deferred out of `run_deferred`/`batch.flush()` into a GPU-ordered
    /// `PreUpload` right after `batch.fill()`: `(shadow, from, to, fence)`.
    deferred_preupload: ByCopy<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)>,
    /// Pre-scanned single-part `refresh_front` metadata collected during
    /// [`Batch::copy_spans`], avoiding a second 220-list scan when `parts` is
    /// empty and no `GpuWrite` was prepended by `card_steps`.
    has_placed: bool,
    scanned_placed: bool,
    pre_front_ready: bool,
    front_has_run: bool,
    pre_front_written: ByCopy<u32>,
    pre_front_due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// Ranges whose `shadow.asked_ahead()` became true after `build_summary()`.
    extra_ask_ranges: Vec<(usize, usize)>,
    /// All `(shadow_ptr, lo, hi)` `Step::GpuWrite` ranges across `runs`,
    /// collected during `copy_spans` so `cross::plan` avoids re-locking lists.
    gpu_write_ranges: Vec<(usize, usize, usize)>,
    gpu_writes_seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    declared: Vec<Declared>,
    declared_at: ByCopy<usize>,
}

thread_local! {
    /// The last submission's [`Batch`] on this thread, emptied, with the
    /// room its tables and lists grew to: some 28 submissions a frame
    /// each made them anew, grown from nothing (hash tables rehashed as
    /// they grew, about 2% of the submitting thread in profile-y-prof60).
    static SPARE_BATCH: std::cell::Cell<Option<Batch>> = const { std::cell::Cell::new(None) };
}

/// Whether the copies that a submission's shaders write are brought up to
/// date together, on several threads, ahead of its steps.
///
/// 580 copies a frame, one after the other on the submitting thread, 3.4 to
/// 6.5 ms (session play-1125-0203).
fn ahead_of_writes() -> bool {
    wide_refresh()
}

/// Whether everything a submission refreshes is brought up to date in one go,
/// on several threads, ahead of its steps (`VICTORY_REFRESH_FRONT=1`, and with
/// `VICTORY_JOIN_PARTS`, which needs it; else in groups where the steps ask
/// for it). Measured on its own at nothing (run submit-1: refreshes 17.1 ms a
/// frame without, 18.3 with).
///
/// A submission's refreshes were done in up to five groups one after the other
/// (the copies its shaders write, those between its steps, what is left),
/// each ending with the threads waiting for the last copy; and the submitting
/// thread went over all the steps once for each question it has (what to ask
/// about, what flights may write too, what shaders write). A refresh may come
/// earlier than its step: the title's bytes are the same until a step writes
/// title memory, and behind such a step everything is asked for again, as it
/// was.
fn refresh_front() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    ahead_of_writes() && (joins_asked().0 > 1 || *ON.get_or_init(|| crate::switch::on("VICTORY_REFRESH_FRONT")))
}

/// Whether giant buffer refresh spans (`> 4 MiB`) in [`Batch::refresh_front`]
/// are split along 4 MiB `GUARDS[shard]` / `file_cpu::CHUNK_BYTES` boundaries
/// across `victory-wide` workers (`VICTORY_SPLIT_GIANT_SPANS=0` disables).
fn split_giant_spans_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::toggled!("VICTORY_SPLIT_GIANT_SPANS"))
}

/// Power-of-two byte stripe for [`split_giant_spans`] (`VICTORY_GIANT_STRIPE_KB`,
/// default `1024` = 1 MiB, clamped to `256 KiB ..= 16 MiB`).
fn giant_stripe() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let kb = std::env::var("VICTORY_GIANT_STRIPE_KB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1024)
            .clamp(256, 16 * 1024)
            .next_power_of_two();
        kb << 10
    })
}

/// Splits any `(span_idx, from, to)` entry wider than `stripe` (power of two,
/// 1 MiB in production) at `stripe`-aligned boundaries so giant buffer refreshes
/// fan out evenly across `victory-wide` without single-thread straggler tails.
/// Returns the number of extra sub-spans appended.
fn split_giant_spans(spans: &mut Vec<(usize, usize, usize)>, stripe: usize) -> usize {
    debug_assert!(stripe.is_power_of_two());
    let orig_len = spans.len();
    let mut extra = 0usize;
    for i in 0..orig_len {
        let (idx, from, to) = spans[i];
        if to.saturating_sub(from) <= stripe {
            continue;
        }
        let first_end = ((from / stripe) + 1).saturating_mul(stripe).min(to);
        spans[i] = (idx, from, first_end);
        let mut at = first_end;
        while at < to {
            let next = at.saturating_add(stripe).min(to);
            spans.push((idx, at, next));
            extra += 1;
            at = next;
        }
    }
    extra
}

/// Start the largest texture first in this CPU worker batch, leaving every
/// other job in its original order. The byte count is an estimate: even a
/// large texture may already be current. No GPU command list is reordered.
fn largest_first<T>(jobs: &mut [T], bytes: impl Fn(&T) -> usize) {
    let Some((first, rest)) = jobs.split_first() else { return };
    let (mut best, mut size) = (0, bytes(first));
    for (i, job) in rest.iter().enumerate() {
        let n = bytes(job);
        if n > size {
            best = i + 1;
            size = n;
        }
    }
    jobs[..=best].rotate_right(1);
}

/// Per copy what is refreshed in front of a submission's steps, as
/// [`written_spans`]'s but of all copies, up to the copy's first write by
/// shaders in each part of the submission (`Touch::Part`: another begins).
/// What a part refreshes of a copy it has given to its shaders stays where it
/// stands: around what they write. What a later part refreshes is the
/// title's bytes of before either.
#[cfg(test)]
fn front_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    front_spans_into(steps, &mut at, &mut spans, &mut given);
    spans
}

#[allow(dead_code)]
fn front_spans_into(
    steps: impl Iterator<Item = Touch>,
    at: &mut ByCopy<usize>,
    spans: &mut Vec<(usize, usize, usize)>,
    given: &mut Vec<u32>,
) {
    at.clear();
    spans.clear();
    given.clear();
    let mut last = usize::MAX;
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                // (Most come several times on end.)
                let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
                    last
                } else {
                    *at.entry(copy).or_insert_with(|| {
                        spans.push((copy, usize::MAX, 0));
                        given.push(0);
                        spans.len() - 1
                    })
                };
                last = i;
                // Never hoist a refresh ahead of an earlier GPU write to the
                // same copy in ANY part of a joined submission (`VICTORY_JOIN_PARTS`):
                // hoisting across a prior part's `GpuWrite` puts stale pre-write
                // bytes into `self.ahead` and can drop or clobber post-write data.
                if given[i] == 0 {
                    let span = &mut spans[i];
                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                }
            }
            Touch::Write(copy) => {
                let i = *at.entry(copy).or_insert_with(|| {
                    spans.push((copy, usize::MAX, 0));
                    given.push(0);
                    spans.len() - 1
                });
                given[i] = 1;
            }
            Touch::Title => break,
            Touch::Part | Touch::Nothing => {}
        }
    }
    spans.retain(|s| s.1 < s.2);
}

/// What a step is to the copies' refreshes, for [`written_spans`].
enum Touch {
    /// A refresh of a copy (by address), from, to.
    Refresh(usize, usize, usize),
    /// The copy is given to shaders.
    Write(usize),
    /// Title memory is written. The callers stop their walk there instead
    /// (`refresh_ahead`); the tests of [`written_spans`] use it.
    #[cfg_attr(not(test), allow(dead_code))]
    Title,
    Nothing,
    /// Another part of the submission begins.
    #[cfg_attr(not(test), allow(dead_code))]
    Part,
}

/// Of `steps`, up to the first that writes title memory: the copies given to
/// shaders, each with the range its refreshes before that cover.
fn written_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    // (From, to, given to shaders.)
    let mut spans: ByCopy<(usize, usize, bool)> = ByCopy::default();
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                let span = spans.entry(copy).or_insert((from, to, false));
                if !span.2 {
                    (span.0, span.1) = (span.0.min(from), span.1.max(to));
                }
            }
            // (Not refreshed before: nothing of it is due.)
            Touch::Write(copy) => {
                if let Some(span) = spans.get_mut(&copy) {
                    span.2 = true;
                }
            }
            Touch::Title => break,
            Touch::Nothing | Touch::Part => {}
        }
    }
    spans.into_iter().filter(|(_, s)| s.2).map(|(copy, (from, to, _))| (copy, from, to)).collect()
}

#[cfg(test)]
#[path = "../tests/unit/host/written_spans_tests.rs"]
mod written_spans_tests;

/// Whether the fills of a submission's upload memory are done together on
/// several threads (`VICTORY_WIDE_FILLS=0`: one after the other, where the
/// lists name them).
impl Batch {
    /// This thread's last one, emptied ([`SPARE_BATCH`]), or a new one.
    fn reused() -> Batch {
        SPARE_BATCH.take().unwrap_or_default()
    }

    /// Emptied (the room kept) for the thread's next submission.
    fn give_back(mut self) {
        self.refreshes.clear();
        self.index.clear();
        self.textures.clear();
        self.due.clear();
        self.placed.clear();
        self.fills.clear();
        self.ahead.clear();
        self.ahead_spans.clear();
        self.ahead_snap.clear();
        self.last_ahead = (0, 0, 0);
        self.front = false;
        self.post_write = false;
        self.spans.clear();
        self.spans_at.clear();
        self.noncarded_spans.clear();
        self.noncarded_bloom.clear();
        self.ranges.clear();
        self.touches.clear();
        self.front_at.clear();
        self.front_spans.clear();
        self.front_work.clear();
        self.front_given.clear();
        self.front_post_refresh.clear();
        self.front_title_writes.clear();
        self.deferred_preupload.clear();
        self.has_placed = false;
        self.scanned_placed = false;
        self.pre_front_ready = false;
        self.front_has_run = false;
        self.pre_front_written.clear();
        self.pre_front_due.clear();
        self.extra_ask_ranges.clear();
        self.gpu_write_ranges.clear();
        self.gpu_writes_seen.clear();
        self.declared.clear();
        self.declared_at.clear();
        SPARE_BATCH.set(Some(self));
    }

    fn note_gpu_write(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) -> bool {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if !self.gpu_writes_seen.insert((key, address, len)) {
            return false;
        }
        let i = *self.declared_at.entry(key).or_insert_with(|| {
            self.declared.push((shadow.clone(), Vec::new()));
            self.declared.len() - 1
        });
        self.declared[i].1.push((address, address + len));
        true
    }

    fn take_declared(&mut self) -> Vec<Declared> {
        self.declared_at.clear();
        self.gpu_writes_seen.clear();
        std::mem::take(&mut self.declared)
    }

    /// Per copy that `runs` refresh, the span of all its refreshes, into
    /// [`Batch::spans`]: the submission's one asking asks about those
    /// ([`crate::watch::ask_once`]), and behind flights those of copies
    /// shaders may be writing are looked at ([`Batch::stale_under_flights`]).
    /// Also pre-populates [`Batch::refresh_front`] spans (honouring `parts`
    /// boundaries for joined submissions), due textures, and `has_placed` in
    /// the same pass so `refresh_front` skips a redundant 220-list walk.
    fn copy_spans(&mut self, runs: &[&HostList], _parts: &[usize]) {
        self.spans.clear();
        self.spans_at.clear();
        self.ahead_spans.clear();
        self.noncarded_spans.clear();
        self.noncarded_bloom.clear();
        self.front_spans.clear();
        self.front_given.clear();
        self.front_post_refresh.clear();
        self.front_title_writes.clear();
        self.pre_front_written.clear();
        self.pre_front_due.clear();
        self.extra_ask_ranges.clear();
        self.gpu_write_ranges.clear();
        self.textures.clear();
        self.has_placed = false;
        self.scanned_placed = true;
        self.pre_front_ready = refresh_front();
        self.front_has_run = false;
        let collect_textures = self.pre_front_ready && wide_refresh();
        // (Most come several times on end.)
        let mut last = (0, 0);
        // Track title-memory writes (`Step::Copy`, `Step::Placed`, `Step::Run`)
        // so `refresh_front` never hoists a post-write refresh ahead of the
        // copy/run that populates those title bytes.
        let mut front_stop_all = false;
        let mut front_tw_min = usize::MAX;
        let mut front_tw_max = 0usize;
        for list in runs {
            let def = list.deferred();
            let coming_split = def.coming_bundle.as_ref().and_then(|(at, cb)| {
                let split = (*at).min(def.copies.len());
                let has_pre_write = def.copies[..split]
                    .iter()
                    .any(|s| matches!(s, Step::Copy(..) | Step::Placed(_) | Step::Run(_) | Step::GpuWrite(..)));
                has_pre_write.then_some((split, cb))
            });
            if let Some((split, cb)) = coming_split {
                if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                    for (shadow, all_from, all_to, _, _, flags) in &summary.spans {
                        if (*flags & 24) == 0 && shadow.asked_ahead() && *all_from < *all_to {
                            self.extra_ask_ranges.push((*all_from, *all_to));
                        }
                    }
                }
                let visit_step = |this: &mut Self,
                                  st: &mut ((usize, usize), bool, usize, usize),
                                  step: &Step| match step {
                    Step::Refresh(shadow, address, len) => {
                        let (from, to) = (*address, *address + *len);
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let at = if st.0.0 == key && key != 0 {
                            st.0.1
                        } else {
                            match this.spans_at.entry(key) {
                                std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                                std::collections::hash_map::Entry::Vacant(place) => {
                                    let idx = this.spans.len();
                                    place.insert(idx);
                                    if !shadow.carded() && !shadow.in_place() {
                                        this.noncarded_spans.push((key, idx as u32));
                                        this.noncarded_bloom.insert(key);
                                    }
                                    this.spans.push((shadow.clone(), from, to));
                                    this.front_spans.push((key, usize::MAX, 0));
                                    let given = if this.pre_front_written.is_empty() {
                                        0
                                    } else {
                                        this.pre_front_written.get(&key).copied().unwrap_or(0)
                                    };
                                    this.front_given.push(given);
                                    this.front_post_refresh.push(false);
                                    idx
                                }
                            }
                        };
                        st.0 = (key, at);
                        let span = &mut this.spans[at];
                        (span.1, span.2) = (span.1.min(from), span.2.max(to));
                        if !st.1 && this.front_given[at] == 0 {
                            if to > st.2
                                && from < st.3
                                && this.front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                            {
                                this.front_given[at] = 1;
                                this.front_post_refresh[at] = true;
                            } else {
                                let fspan = &mut this.front_spans[at];
                                (fspan.1, fspan.2) = (fspan.1.min(from), fspan.2.max(to));
                            }
                        } else {
                            this.front_post_refresh[at] = true;
                        }
                    }
                    Step::GpuWrite(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        this.pre_front_written.insert(key, 1);
                        if let Some(&span_idx) = this.spans_at.get(&key) {
                            this.front_given[span_idx] = 1;
                        }
                        if *len > 0 {
                            this.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                        }
                    }
                    &Step::Copy(dst, _, len) if len > 0 => {
                        if !st.1 {
                            let end = dst.saturating_add(len);
                            st.2 = st.2.min(dst);
                            st.3 = st.3.max(end);
                            this.front_title_writes.push((dst, end));
                        }
                    }
                    Step::Placed(p) => {
                        this.has_placed = true;
                        if !st.1 && p.len > 0 {
                            let end = p.dst.saturating_add(p.len);
                            st.2 = st.2.min(p.dst);
                            st.3 = st.3.max(end);
                            this.front_title_writes.push((p.dst, end));
                        }
                    }
                    Step::Run(_) => {
                        st.1 = true;
                        this.front_has_run = true;
                    }
                    Step::Texture(staging) if collect_textures && !st.1 => {
                        let (t_from, t_len) = staging.memory();
                        let t_to = t_from.saturating_add(t_len);
                        if !this.front_title_writes.iter().any(|&(a, b)| a < t_to && b > t_from)
                            && this.staging_due(staging)
                        {
                            this.pre_front_due.push(staging.clone());
                        }
                    }
                    _ => {}
                };
                let mut st = (last, front_stop_all, front_tw_min, front_tw_max);
                for step in &def.copies[..split] {
                    visit_step(self, &mut st, step);
                }
                let stop_now = st.1;
                let tw_min = st.2;
                let tw_max = st.3;
                let has_pfw = !self.pre_front_written.is_empty();
                let mut b_last = st.0;
                for (shadow, from, to, flags) in &cb.spans {
                    if (*flags & 8) == 0 && shadow.asked_ahead() && *from < *to {
                        self.extra_ask_ranges.push((*from, *to));
                    }
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    let at = if b_last.0 == key && key != 0 {
                        b_last.1
                    } else {
                        match self.spans_at.entry(key) {
                            std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                            std::collections::hash_map::Entry::Vacant(place) => {
                                let idx = self.spans.len();
                                place.insert(idx);
                                if (*flags & 4) != 0 {
                                    self.noncarded_spans.push((key, idx as u32));
                                    self.noncarded_bloom.insert(key);
                                }
                                self.spans.push((shadow.clone(), *from, *to));
                                self.front_spans.push((key, usize::MAX, 0));
                                let given = if has_pfw {
                                    self.pre_front_written.get(&key).copied().unwrap_or(0)
                                } else {
                                    0
                                };
                                self.front_given.push(given);
                                self.front_post_refresh.push(false);
                                idx
                            }
                        }
                    };
                    b_last = (key, at);
                    let span = &mut self.spans[at];
                    (span.1, span.2) = (span.1.min(*from), span.2.max(*to));
                    if !stop_now && self.front_given[at] == 0 {
                        if *to > tw_min
                            && *from < tw_max
                            && self.front_title_writes.iter().any(|&(a, b)| a < *to && b > *from)
                        {
                            self.front_given[at] = 1;
                            self.front_post_refresh[at] = true;
                        } else {
                            let fspan = &mut self.front_spans[at];
                            (fspan.1, fspan.2) = (fspan.1.min(*from), fspan.2.max(*to));
                        }
                    } else {
                        self.front_post_refresh[at] = true;
                    }
                }
                st.0 = b_last;
                for step in &def.copies[split..] {
                    visit_step(self, &mut st, step);
                }
                (last, front_stop_all, front_tw_min, front_tw_max) = st;
                continue;
            }
            if let Some((_, cb)) = &def.coming_bundle {
                for (shadow, from, to, flags) in &cb.spans {
                    if (*flags & 8) == 0 && shadow.asked_ahead() && *from < *to {
                        self.extra_ask_ranges.push((*from, *to));
                    }
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    let at = if last.0 == key && key != 0 {
                        last.1
                    } else {
                        match self.spans_at.entry(key) {
                            std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                            std::collections::hash_map::Entry::Vacant(place) => {
                                let idx = self.spans.len();
                                place.insert(idx);
                                if (*flags & 4) != 0 {
                                    self.noncarded_spans.push((key, idx as u32));
                                    self.noncarded_bloom.insert(key);
                                }
                                self.spans.push((shadow.clone(), *from, *to));
                                self.front_spans.push((key, usize::MAX, 0));
                                let given = if self.pre_front_written.is_empty() {
                                    0
                                } else {
                                    self.pre_front_written.get(&key).copied().unwrap_or(0)
                                };
                                self.front_given.push(given);
                                self.front_post_refresh.push(false);
                                idx
                            }
                        }
                    };
                    last = (key, at);
                    let span = &mut self.spans[at];
                    (span.1, span.2) = (span.1.min(*from), span.2.max(*to));
                    if !front_stop_all && self.front_given[at] == 0 {
                        if *to > front_tw_min
                            && *from < front_tw_max
                            && self.front_title_writes.iter().any(|&(a, b)| a < *to && b > *from)
                        {
                            self.front_given[at] = 1;
                            self.front_post_refresh[at] = true;
                        } else {
                            let fspan = &mut self.front_spans[at];
                            (fspan.1, fspan.2) = (fspan.1.min(*from), fspan.2.max(*to));
                        }
                    } else {
                        self.front_post_refresh[at] = true;
                    }
                }
            }
            if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                for (shadow, all_from, all_to, pre_from, pre_to, flags) in &summary.spans {
                    if (*flags & 24) == 0 && shadow.asked_ahead() && *all_from < *all_to {
                        self.extra_ask_ranges.push((*all_from, *all_to));
                    }
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    let at = if last.0 == key && key != 0 {
                        last.1
                    } else {
                        match self.spans_at.entry(key) {
                            std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                            std::collections::hash_map::Entry::Vacant(place) => {
                                let idx = self.spans.len();
                                place.insert(idx);
                                if (*flags & 4) != 0 {
                                    self.noncarded_spans.push((key, idx as u32));
                                    self.noncarded_bloom.insert(key);
                                }
                                self.spans.push((shadow.clone(), *all_from, *all_to));
                                self.front_spans.push((key, usize::MAX, 0));
                                let given = if self.pre_front_written.is_empty() {
                                    0
                                } else {
                                    self.pre_front_written.get(&key).copied().unwrap_or(0)
                                };
                                self.front_given.push(given);
                                self.front_post_refresh.push(false);
                                idx
                            }
                        }
                    };
                    last = (key, at);
                    let span = &mut self.spans[at];
                    (span.1, span.2) = (span.1.min(*all_from), span.2.max(*all_to));
                    if (*flags & 2) != 0 {
                        self.front_post_refresh[at] = true;
                    }
                    if !front_stop_all && self.front_given[at] == 0 {
                        if *pre_from < *pre_to {
                            if *pre_to > front_tw_min
                                && *pre_from < front_tw_max
                                && self.front_title_writes.iter().any(|&(a, b)| a < *pre_to && b > *pre_from)
                            {
                                self.front_given[at] = 1;
                                self.front_post_refresh[at] = true;
                            } else {
                                let fspan = &mut self.front_spans[at];
                                (fspan.1, fspan.2) = (fspan.1.min(*pre_from), fspan.2.max(*pre_to));
                            }
                        }
                        if (*flags & 1) != 0 {
                            self.front_given[at] = 1;
                        }
                    } else {
                        self.front_post_refresh[at] = true;
                    }
                }
                if collect_textures && !front_stop_all {
                    for (staging, t_from, t_to) in &summary.textures {
                        let tw_hit = *t_to > front_tw_min
                            && *t_from < front_tw_max
                            && self.front_title_writes.iter().any(|&(a, b)| a < *t_to && b > *t_from);
                        if !tw_hit && self.staging_due(staging) {
                            self.pre_front_due.push(staging.clone());
                        }
                    }
                }
                for &key in &summary.gpu_writes {
                    self.pre_front_written.insert(key, 1);
                    if let Some(&at) = self.spans_at.get(&key) {
                        self.front_given[at] = 1;
                    }
                }
                if !summary.gpu_write_ranges.is_empty() {
                    self.gpu_write_ranges.extend_from_slice(&summary.gpu_write_ranges);
                }
                if summary.has_placed {
                    self.has_placed = true;
                }
                if !front_stop_all && !summary.title_writes.is_empty() {
                    for &(a, b) in &summary.title_writes {
                        front_tw_min = front_tw_min.min(a);
                        front_tw_max = front_tw_max.max(b);
                    }
                    self.front_title_writes.extend_from_slice(&summary.title_writes);
                }
                if summary.has_run {
                    front_stop_all = true;
                    self.front_has_run = true;
                }
                continue;
            }
            for step in &def.copies {
                match step {
                    Step::Refresh(shadow, address, len) => {
                        let (from, to) = (*address, *address + *len);
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let at = if last.0 == key && key != 0 {
                            last.1
                        } else {
                            match self.spans_at.entry(key) {
                                std::collections::hash_map::Entry::Occupied(at) => *at.get(),
                                std::collections::hash_map::Entry::Vacant(place) => {
                                    let idx = self.spans.len();
                                    place.insert(idx);
                                    if !shadow.carded() && !shadow.in_place() {
                                        self.noncarded_spans.push((key, idx as u32));
                                        self.noncarded_bloom.insert(key);
                                    }
                                    self.spans.push((shadow.clone(), from, to));
                                    self.front_spans.push((key, usize::MAX, 0));
                                    let given = if self.pre_front_written.is_empty() {
                                        0
                                    } else {
                                        self.pre_front_written.get(&key).copied().unwrap_or(0)
                                    };
                                    self.front_given.push(given);
                                    self.front_post_refresh.push(false);
                                    idx
                                }
                            }
                        };
                        last = (key, at);
                        let span = &mut self.spans[at];
                        (span.1, span.2) = (span.1.min(from), span.2.max(to));
                        if !front_stop_all && self.front_given[at] == 0 {
                            if !self.front_title_writes.is_empty()
                                && self.front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                            {
                                self.front_given[at] = 1;
                                self.front_post_refresh[at] = true;
                            } else {
                                let fspan = &mut self.front_spans[at];
                                (fspan.1, fspan.2) = (fspan.1.min(from), fspan.2.max(to));
                            }
                        } else {
                            self.front_post_refresh[at] = true;
                        }
                    }
                    Step::GpuWrite(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        self.pre_front_written.insert(key, 1);
                        if let Some(&span_idx) = self.spans_at.get(&key) {
                            self.front_given[span_idx] = 1;
                        }
                        if *len > 0 {
                            self.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                        }
                    }
                    &Step::Copy(dst, _, len) if len > 0 => {
                        if !front_stop_all {
                            let end = dst.saturating_add(len);
                            front_tw_min = front_tw_min.min(dst);
                            front_tw_max = front_tw_max.max(end);
                            self.front_title_writes.push((dst, end));
                        }
                    }
                    Step::Placed(p) => {
                        self.has_placed = true;
                        if !front_stop_all && p.len > 0 {
                            let end = p.dst.saturating_add(p.len);
                            front_tw_min = front_tw_min.min(p.dst);
                            front_tw_max = front_tw_max.max(end);
                            self.front_title_writes.push((p.dst, end));
                        }
                    }
                    Step::Run(_) => {
                        front_stop_all = true;
                        self.front_has_run = true;
                    }
                    Step::Texture(staging) if collect_textures && !front_stop_all => {
                        let (t_from, t_len) = staging.memory();
                        let t_to = t_from.saturating_add(t_len);
                        if !self.front_title_writes.iter().any(|&(a, b)| a < t_to && b > t_from)
                            && self.staging_due(staging)
                        {
                            self.pre_front_due.push(staging.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Merges one additional list (typically `card_steps`'s prepended `own`
    /// list) into `self.spans` / `self.spans_at`, collecting any newly added
    /// or widened `asked_ahead()` ranges into `extra_ranges`. Because `own`
    /// runs at index 0 ahead of all title lists, its `Step::Refresh` steps
    /// also widen `self.front_spans` directly while keeping `pre_front_ready`
    /// valid unless `own` itself writes or uploads textures.
    fn add_copy_spans_of(&mut self, list: &HostList, extra_ranges: &mut Vec<(usize, usize)>) {
        let mut last = (0, 0);
        for step in &list.deferred().copies {
            match step {
                Step::Refresh(shadow, address, len) => {
                    let (from, to) = (*address, *address + *len);
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    let (at, added_or_widened) = if last.0 == key && key != 0 {
                        let span = &mut self.spans[last.1];
                        let old = (span.1, span.2);
                        (span.1, span.2) = (span.1.min(from), span.2.max(to));
                        (last.1, (span.1, span.2) != old)
                    } else {
                        match self.spans_at.entry(key) {
                            std::collections::hash_map::Entry::Occupied(at) => {
                                let idx = *at.get();
                                let span = &mut self.spans[idx];
                                let old = (span.1, span.2);
                                (span.1, span.2) = (span.1.min(from), span.2.max(to));
                                (idx, (span.1, span.2) != old)
                            }
                            std::collections::hash_map::Entry::Vacant(place) => {
                                let idx = self.spans.len();
                                place.insert(idx);
                                if !shadow.carded() && !shadow.in_place() {
                                    self.noncarded_spans.push((key, idx as u32));
                                    self.noncarded_bloom.insert(key);
                                }
                                self.spans.push((shadow.clone(), from, to));
                                if self.pre_front_ready {
                                    self.front_spans.push((key, usize::MAX, 0));
                                    self.front_given.push(0);
                                    self.front_post_refresh.push(false);
                                }
                                (idx, true)
                            }
                        }
                    };
                    last = (key, at);
                    if self.pre_front_ready && let Some(fspan) = self.front_spans.get_mut(at) {
                        // `own` runs at index 0 ahead of every title `GpuWrite`.
                        (fspan.1, fspan.2) = (fspan.1.min(from), fspan.2.max(to));
                    }
                    if added_or_widened && shadow.asked_ahead() {
                        extra_ranges.push((from, to));
                    }
                }
                Step::GpuWrite(shadow, at, len) => {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    if *len > 0 {
                        self.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                    }
                    if self.pre_front_ready {
                        self.pre_front_written.insert(key, 1);
                        if let Some(&span_idx) = self.spans_at.get(&key) {
                            self.front_spans[span_idx] = (key, usize::MAX, 0);
                            self.front_given[span_idx] = 1;
                            self.front_post_refresh[span_idx] = true;
                        }
                    }
                }
                Step::Texture(..) | Step::Placed(..) | Step::Copy(..) | Step::Run(..) => {
                    self.pre_front_ready = false;
                    if matches!(step, Step::Placed(_)) {
                        self.has_placed = true;
                    }
                }
                _ => {}
            }
        }
    }

    /// [`stale_under_flights`] of the submission's refreshes, from
    /// [`Batch::copy_spans`]: the copies shaders may be writing now, in the
    /// order they first come, with the span of all their refreshes, plus any
    /// concurrent title CPU writes inside pre-coalesced cross-shadow sync
    /// source ranges (`cross_writers`) before `cross_copy` reads them on the GPU.
    fn stale_under_flights_with(
        &self,
        cross_writers: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
    ) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
        let mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = self
            .spans
            .iter()
            .filter(|s| s.0.writes_pending() && !s.0.nothing_new_raw(&self.ahead_snap, s.1, s.2 - s.1))
            .cloned()
            .collect();
        for &(ref writer, lo, hi) in cross_writers {
            if !writer.writes_pending_in(lo, hi) || writer.nothing_new_raw(&self.ahead_snap, lo, hi - lo) {
                continue;
            }
            if spans.iter().any(|(s, a, b)| std::sync::Arc::ptr_eq(s, writer) && *a <= lo && hi <= *b) {
                continue;
            }
            if let Some((_, a, b)) = spans
                .iter_mut()
                .find(|(s, a, b)| std::sync::Arc::ptr_eq(s, writer) && *a <= hi && lo <= *b)
            {
                *a = (*a).min(lo);
                *b = (*b).max(hi);
            } else {
                spans.push((writer.clone(), lo, hi));
            }
        }
        stale_of_with(&self.ahead_snap, spans)
    }

    fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address + len;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if !self.deferred_preupload.is_empty()
            && let Some(entry) = self.deferred_preupload.get_mut(&key)
        {
            entry.1 = entry.1.min(address);
            entry.2 = entry.2.max(end);
            return;
        }
        if self.last_ahead.0 == key && self.last_ahead.1 <= address && end <= self.last_ahead.2 {
            return;
        }
        if !self.ahead_spans.is_empty()
            && let Some(&idx) = self.spans_at.get(&key)
            && let Some(&(from, to)) = self.ahead_spans.get(idx)
            && from <= address
            && end <= to
        {
            self.last_ahead = (key, from, to);
            return;
        }
        if !self.ahead.is_empty()
            && let Some(&(from, to)) = self.ahead.get(&key)
            && from <= address
            && end <= to
        {
            self.last_ahead = (key, from, to);
            return;
        }
        match self.index.get(&key) {
            Some(&at) => {
                let r = &mut self.refreshes[at];
                (r.1, r.2) = (r.1.min(address), r.2.max(end));
            }
            None => {
                self.index.insert(key, self.refreshes.len());
                self.refreshes.push((shadow.clone(), address, end));
            }
        }
    }

    /// Before shaders are given a range of `shadow`'s copy: its pending
    /// refresh is done, the others stay pending.
    fn flush_one(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        // From here on it is refreshed around what the shaders write. Always
        // invalidate `ahead` (even under `refresh_front`) so a subsequent
        // `Step::Refresh` after `Step::GpuWrite` is never dropped by a stale
        // pre-write `ahead` span.
        if self.last_ahead.0 == key {
            self.last_ahead = (0, 0, 0);
        }
        if !self.ahead_spans.is_empty()
            && let Some(&idx) = self.spans_at.get(&key)
            && let Some(slot) = self.ahead_spans.get_mut(idx)
        {
            *slot = (usize::MAX, 0);
        }
        if !self.ahead.is_empty() {
            self.ahead.remove(&key);
        }
        if self.refreshes.is_empty() {
            return;
        }
        let Some(at) = self.index.remove(&key) else {
            return;
        };
        let (shadow, from, to) = self.refreshes.swap_remove(at);
        // The last entry took its place.
        if let Some(moved) = self.refreshes.get(at) {
            self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, at);
        }
        let started = std::time::Instant::now();
        if !shadow.nothing_new(from, to - from) {
            Self::update(&shadow, from, to);
        }
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
        SPLIT[10].fetch_add(1, Ordering::Relaxed);
    }

    /// Brings `[from, to)` of a copy up to date, timed.
    fn update(shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        Self::update_with(&[], shadow, from, to);
    }

    /// Like [`Batch::update`], forwarding a pre-snapshotted `ahead` slice so
    /// [`Shadow::update_with_ahead`] reads `WRITTEN_EPOCHS` lock-free.
    fn update_with(ahead: &[(usize, usize)], shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        let started = std::time::Instant::now();
        let _one = crate::timeline::span("a copy's refresh");
        let copied = shadow.update_with_ahead(ahead, from, to - from);
        let us = started.elapsed().as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::range(from, to - from, us, 0);
        PREPARING[0].fetch_add(us, Ordering::Relaxed);
        PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
        crate::cores::log::note(crate::cores::log::COPIES, us);
    }

    /// Whether `staging` is still to be refreshed in this submission (and
    /// notes it refreshed).
    #[cfg_attr(not(test), allow(dead_code))]
    fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
        self.textures.insert(std::sync::Arc::as_ptr(staging) as *const () as usize, (0, usize::MAX)).is_none()
    }

    /// Like [`Self::texture_due`], recording the staging buffer's title-memory
    /// span so [`Self::title_written_range`] only invalidates overlapping textures.
    fn staging_due(&mut self, staging: &std::sync::Arc<crate::texture::Staging>) -> bool {
        let key = std::sync::Arc::as_ptr(staging) as usize;
        if self.textures.contains_key(&key) {
            return false;
        }
        let (from, len) = staging.memory();
        self.textures.insert(key, (from, from.saturating_add(len)));
        true
    }

    /// Before a step that writes unknown title memory: pending refreshes are
    /// done first, and all ahead copies and textures are checked again after it.
    fn title_written(&mut self) {
        self.flush();
        self.ahead.clear();
        self.ahead_spans.clear();
        self.ahead_snap.clear();
        self.last_ahead = (0, 0, 0);
        self.textures.clear();
    }

    /// Before a step that writes title memory `[dst, dst + len)`: pending
    /// refreshes are done first, then ONLY `ahead` and `textures` entries whose
    /// spans overlap `[dst, dst + len)` (or any aliased 64 KiB physical view)
    /// are invalidated, instead of clearing all ~3,000 entries.
    fn title_written_range(&mut self, dst: usize, len: usize) {
        self.flush();
        if len == 0 {
            return;
        }
        self.last_ahead = (0, 0, 0);
        let end = dst.saturating_add(len);
        const BLOCK: usize = 64 << 10;
        let aliases: Vec<(usize, usize)> = crate::inplace::shown_elsewhere_in(std::iter::once((dst / BLOCK * BLOCK, end)))
            .into_iter()
            .flat_map(|(_, others)| others)
            .map(|other| (other, other.saturating_add(BLOCK)))
            .collect();
        let hits = |from: usize, to: usize| {
            (from < end && to > dst) || aliases.iter().any(|&(a, b)| from < b && to > a)
        };
        if !self.ahead_spans.is_empty() {
            for slot in &mut self.ahead_spans {
                if slot.0 < slot.1 && hits(slot.0, slot.1) {
                    *slot = (usize::MAX, 0);
                }
            }
        }
        if !self.ahead.is_empty() {
            self.ahead.retain(|_, &mut (from, to)| !hits(from, to));
        }
        if !self.textures.is_empty() {
            self.textures.retain(|_, &mut (from, to)| !hits(from, to));
        }
    }

    /// Before the steps of `runs` ([`refresh_front`]), a new part of the
    /// submission beginning at each of `parts`.
    fn refresh_front(&mut self, runs: &[&HostList], parts: &[usize]) {
        // The copies refreshed, by address: as the submission's one asking
        // found them, or found here.
        if self.spans.is_empty() {
            self.copy_spans(runs, parts);
        }
        let mut due: Vec<std::sync::Arc<crate::texture::Staging>>;
        let mut spans = std::mem::take(&mut self.front_work);
        spans.clear();
        if self.pre_front_ready {
            self.pre_front_ready = false;
            due = std::mem::take(&mut self.pre_front_due);
            spans.extend(
                self.front_spans
                    .drain(..)
                    .enumerate()
                    .filter(|(_, s)| s.1 < s.2)
                    .map(|(idx, (_, from, to))| (idx, from, to)),
            );
        } else {
            self.pre_front_ready = false;
            self.pre_front_due.clear();
            self.textures.clear();
            due = Vec::new();
            self.front_at.clear();
            self.front_spans.clear();
            self.front_given.clear();
            let mut last = usize::MAX;
            let mut front_stop_all = false;
            let mut front_title_writes: Vec<(usize, usize)> = Vec::new();
            for list in runs {
                let def = list.deferred();
                enum FrontItem<'a> {
                    Step(&'a Step),
                    Refresh(&'a std::sync::Arc<crate::shadow::Shadow>, usize, usize),
                }
                let mut visit_front_item = |item: FrontItem<'_>| match item {
                    FrontItem::Refresh(shadow, from, to) => {
                        let copy = std::sync::Arc::as_ptr(shadow) as usize;
                        let i = if self.front_spans.get(last).is_some_and(|s| s.0 == copy) {
                            last
                        } else {
                            *self.front_at.entry(copy).or_insert_with(|| {
                                self.front_spans.push((copy, usize::MAX, 0));
                                self.front_given.push(0);
                                self.front_spans.len() - 1
                            })
                        };
                        last = i;
                        if !front_stop_all && self.front_given[i] == 0 {
                            if !front_title_writes.is_empty()
                                && front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                            {
                                self.front_given[i] = 1;
                            } else {
                                let span = &mut self.front_spans[i];
                                (span.1, span.2) = (span.1.min(from), span.2.max(to));
                            }
                        }
                    }
                    FrontItem::Step(step) => match step {
                        Step::Refresh(shadow, at, len) => {
                            let copy = std::sync::Arc::as_ptr(shadow) as usize;
                            let from = *at;
                            let to = from + *len;
                            let i = if self.front_spans.get(last).is_some_and(|s| s.0 == copy) {
                                last
                            } else {
                                *self.front_at.entry(copy).or_insert_with(|| {
                                    self.front_spans.push((copy, usize::MAX, 0));
                                    self.front_given.push(0);
                                    self.front_spans.len() - 1
                                })
                            };
                            last = i;
                            if !front_stop_all && self.front_given[i] == 0 {
                                if !front_title_writes.is_empty()
                                    && front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                                {
                                    self.front_given[i] = 1;
                                } else {
                                    let span = &mut self.front_spans[i];
                                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                                }
                            }
                        }
                        Step::GpuWrite(shadow, ..) => {
                            let copy = std::sync::Arc::as_ptr(shadow) as usize;
                            let i = *self.front_at.entry(copy).or_insert_with(|| {
                                self.front_spans.push((copy, usize::MAX, 0));
                                self.front_given.push(0);
                                self.front_spans.len() - 1
                            });
                            self.front_given[i] = 1;
                        }
                        &Step::Copy(dst, _, len) if len > 0 => {
                            if !front_stop_all {
                                front_title_writes.push((dst, dst.saturating_add(len)));
                            }
                        }
                        Step::Placed(p) => {
                            self.has_placed = true;
                            if !front_stop_all && p.len > 0 {
                                front_title_writes.push((p.dst, p.dst.saturating_add(p.len)));
                            }
                        }
                        Step::Run(_) => {
                            front_stop_all = true;
                        }
                        Step::Texture(staging) if wide_refresh() && !front_stop_all => {
                            let (t_from, t_len) = staging.memory();
                            let t_to = t_from.saturating_add(t_len);
                            if !front_title_writes.iter().any(|&(a, b)| a < t_to && b > t_from)
                                && self.staging_due(staging)
                            {
                                due.push(staging.clone());
                            }
                        }
                        _ => {}
                    },
                };
                if let Some((at, cb)) = &def.coming_bundle {
                    let split = (*at).min(def.copies.len());
                    for step in &def.copies[..split] {
                        visit_front_item(FrontItem::Step(step));
                    }
                    for &(ref shadow, from, to, _) in &cb.spans {
                        visit_front_item(FrontItem::Refresh(shadow, from, to));
                    }
                    for step in &def.copies[split..] {
                        visit_front_item(FrontItem::Step(step));
                    }
                } else {
                    for step in &def.copies {
                        visit_front_item(FrontItem::Step(step));
                    }
                }
            }
            spans.extend(
                self.front_spans
                    .drain(..)
                    .filter(|s| s.1 < s.2)
                    .filter_map(|(key, from, to)| Some((*self.spans_at.get(&key)?, from, to))),
            );
        }
        self.front = true;
        self.post_write = false;
        self.last_ahead = (0, 0, 0);
        self.ahead_spans.clear();
        self.ahead_spans.resize(self.spans.len(), (usize::MAX, 0));
        for &(span_idx, from, to) in &spans {
            self.ahead_spans[span_idx] = (from, to);
        }
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(spans.len() as u64, Ordering::Relaxed);
        let _flush = crate::timeline::span("refreshes of copies");
        let started = std::time::Instant::now();
        let before = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed));
        let kept = crate::watch::is_kept();
        let mut lap = std::time::Instant::now();
        const FEW: usize = 32;
        if kept && self.ahead_snap.is_empty() {
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
        } else if !kept {
            self.ahead_snap.clear();
        }
        // When `ask_once` stands (`kept`) and there are many spans, fuse the
        // lock-free `nothing_new_with` sift straight into the single parallel
        // `wide_each_scoped` wave below — eliminating BOTH the 2.4 ms single-threaded
        // sift AND any second thread-pool wake.
        let fused_sift = kept && spans.len() > FEW;
        if !fused_sift {
            let all = spans.len();
            let ahead_snap = &self.ahead_snap;
            let all_spans = &self.spans;
            spans.retain(|&(idx, from, to)| !all_spans[idx].0.nothing_new_raw(ahead_snap, from, to - from));
            let skipped = (all - spans.len()) as u64;
            if skipped != 0 {
                FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
            }
        }
        if spans.is_empty() && due.is_empty() {
            spans.clear();
            self.front_work = spans;
            SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            return;
        }
        FRONT[0].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lap = std::time::Instant::now();
        let ahead = !kept && spans.len() > 1;
        if ahead {
            let ranges: Vec<(usize, usize)> =
                spans.iter().filter(|r| self.spans[r.0].0.asked_ahead()).map(|r| (r.1, r.2)).collect();
            FRONT[3].fetch_add(ranges.len() as u64, Ordering::Relaxed);
            if !ranges.is_empty() {
                crate::watch::ask_ahead(&ranges);
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
        }
        FRONT[1].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lap = std::time::Instant::now();
        let prof = crate::watch::prof_refresh();
        let t_sort = prof.then(std::time::Instant::now);
        if due.len() > 1 {
            largest_first(&mut due, |staging| staging.memory().1);
        }
        // Split giant buffer spans (`> giant_stripe()`, default 1 MiB) along
        // aligned sub-stripe boundaries so 3–4 MiB guarded and write-watched
        // spans fan out across `victory-wide` threads (pipelining `guard_stripe`
        // with lock-free `copy_stale_lockfree` instead of straggling 5–8 ms on
        // one worker).
        if split_giant_spans_enabled() {
            let stripe = giant_stripe();
            let extra = split_giant_spans(&mut spans, stripe);
            if extra != 0 {
                FLUSHES[1].fetch_add(extra as u64, Ordering::Relaxed);
            }
        }
        // Partition large buffer spans (`>= 128 KiB`) to the front and sort
        // them largest-first so giant buffers start at t=0 across all workers
        // instead of straggling inside late small-span chunks.
        const LARGE: usize = 128 << 10;
        let mut n_large = 0usize;
        for i in 0..spans.len() {
            if spans[i].2 - spans[i].1 >= LARGE {
                spans.swap(i, n_large);
                n_large += 1;
            }
        }
        if n_large > 1 {
            spans[..n_large].sort_unstable_by_key(|s| std::cmp::Reverse(s.2 - s.1));
        }
        // Sort small spans by title start address so neighbours inside the same
        // 4 MiB guard stripe land in the same worker chunk instead of contending
        // across threads on `GUARDS[shard]` locks and VirtualProtect calls.
        if spans.len() - n_large > 1 {
            spans[n_large..].sort_unstable_by_key(|s| s.1);
        }
        if let Some(t) = t_sort {
            FRONT_DETAIL[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        FLUSHES[3].fetch_add(spans.len() as u64, Ordering::Relaxed);
        let ahead_snap = &self.ahead_snap;
        let all_spans = &self.spans;
        let max_item = std::sync::atomic::AtomicU64::new(0);
        let max_tex = std::sync::atomic::AtomicU64::new(0);
        let max_large = std::sync::atomic::AtomicU64::new(0);
        if fused_sift {
            const CHUNK: usize = 8;
            let n_due = due.len();
            let n_small = spans.len() - n_large;
            let small_chunks = n_small.div_ceil(CHUNK);
            crate::shadow::wide_each_scoped(n_large + n_due + small_chunks, 1, &|lo, hi| {
                let mut noops = 0u64;
                for idx in lo..hi {
                    if idx < n_large {
                        let (span_idx, from, to) = spans[idx];
                        let shadow = &all_spans[span_idx].0;
                        if shadow.nothing_new_raw(ahead_snap, from, to - from) {
                            noops += 1;
                            continue;
                        }
                        let ti = prof.then(std::time::Instant::now);
                        Self::update_with(ahead_snap, shadow, from, to);
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[2].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_large.fetch_max(ns, Ordering::Relaxed);
                            if ns > FRONT_LARGE_MAX[0].load(Ordering::Relaxed)
                                && FRONT_LARGE_MAX[0].fetch_max(ns, Ordering::Relaxed) < ns
                            {
                                FRONT_LARGE_MAX[1].store((to - from) as u64, Ordering::Relaxed);
                                let fl = u64::from(shadow.asked_ahead())
                                    | (u64::from(shadow.carded()) << 1);
                                FRONT_LARGE_MAX[2].store(fl, Ordering::Relaxed);
                            }
                        }
                    } else if idx < n_large + n_due {
                        let ti = prof.then(std::time::Instant::now);
                        due[idx - n_large].refresh();
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[1].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_tex.fetch_max(ns, Ordering::Relaxed);
                        }
                    } else {
                        let chunk_idx = idx - n_large - n_due;
                        let s_lo = n_large + chunk_idx * CHUNK;
                        let s_hi = (s_lo + CHUNK).min(spans.len());
                        let ti = prof.then(std::time::Instant::now);
                        for &(span_idx, from, to) in &spans[s_lo..s_hi] {
                            let shadow = &all_spans[span_idx].0;
                            if shadow.nothing_new_raw(ahead_snap, from, to - from) {
                                noops += 1;
                                continue;
                            }
                            Self::update_with(ahead_snap, shadow, from, to);
                        }
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[3].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                        }
                    }
                }
                if noops > 0 {
                    FLUSHES[2].fetch_add(noops, Ordering::Relaxed);
                }
            });
        } else {
            // Textures and large spans first (grain 1), small spans after.
            crate::shadow::wide_each_scoped(spans.len() + due.len(), 1, &|lo, hi| {
                for i in lo..hi {
                    let Some(i) = i.checked_sub(due.len()) else {
                        let ti = prof.then(std::time::Instant::now);
                        due[i].refresh();
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[1].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_tex.fetch_max(ns, Ordering::Relaxed);
                        }
                        continue;
                    };
                    let (span_idx, from, to) = spans[i];
                    let shadow = &all_spans[span_idx].0;
                    let ti = prof.then(std::time::Instant::now);
                    Self::update_with(ahead_snap, shadow, from, to);
                    if let Some(t) = ti {
                        let ns = t.elapsed().as_nanos() as u64;
                        if i < n_large {
                            FRONT_DETAIL[2].fetch_add(ns, Ordering::Relaxed);
                            max_large.fetch_max(ns, Ordering::Relaxed);
                        } else {
                            FRONT_DETAIL[3].fetch_add(ns, Ordering::Relaxed);
                        }
                        max_item.fetch_max(ns, Ordering::Relaxed);
                    }
                }
            });
        }
        if prof {
            FRONT_DETAIL[4].fetch_add(max_item.load(Ordering::Relaxed), Ordering::Relaxed);
            FRONT_DETAIL[5].fetch_add(max_tex.load(Ordering::Relaxed), Ordering::Relaxed);
            FRONT_DETAIL[6].fetch_add(max_large.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        spans.clear();
        self.front_work = spans;
        FRONT[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if ahead {
            crate::watch::ask_ahead_done();
        }
        // The time counted is the time it took, not the threads' sum.
        let took = started.elapsed().as_micros() as u64;
        let summed = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed)).iter().zip(before).map(|(now, was)| now.saturating_sub(was)).collect::<Vec<_>>();
        PREPARING[2].fetch_sub(summed[1], Ordering::Relaxed);
        PREPARING[0].fetch_sub(summed[0], Ordering::Relaxed);
        PREPARING[0].fetch_add(took, Ordering::Relaxed);
        SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Before the steps of `runs` ([`ahead_of_writes`]); copies and fills
    /// that `taken` names are not done on the CPU.
    fn refresh_ahead(&mut self, runs: &[&HostList], taken: impl Fn(&HostList, usize) -> bool) {
        let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
        let mut touches = Vec::new();
        'steps: for list in runs {
            let def = list.deferred();
            let split = def.coming_bundle.as_ref().map(|(at, _)| (*at).min(def.copies.len()));
            for (i, step) in def.copies.iter().enumerate() {
                if split == Some(i)
                    && let Some((_, cb)) = &def.coming_bundle
                {
                    for &(ref shadow, from, to, _) in &cb.spans {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        touches.push(Touch::Refresh(key, from, to));
                    }
                }
                touches.push(match step {
                    Step::Refresh(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        Touch::Refresh(key, *at, *at + *len)
                    }
                    Step::GpuWrite(shadow, ..) => Touch::Write(std::sync::Arc::as_ptr(shadow) as usize),
                    Step::Copy(..) if taken(list, i) => Touch::Nothing,
                    Step::Copy(..) | Step::Run(_) | Step::Placed(_) => break 'steps,
                    _ => Touch::Nothing,
                });
            }
            if split == Some(def.copies.len())
                && let Some((_, cb)) = &def.coming_bundle
            {
                for &(ref shadow, from, to, _) in &cb.spans {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    copies.entry(key).or_insert_with(|| shadow.clone());
                    touches.push(Touch::Refresh(key, from, to));
                }
            }
        }
        let mut due: Vec<_> = written_spans(touches.into_iter())
            .into_iter()
            .filter_map(|(key, from, to)| Some((copies.get(&key)?.clone(), from, to)))
            .collect();
        for (shadow, from, to) in &due {
            self.ahead.insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        let started = std::time::Instant::now();
        crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
        let ahead_snap = &self.ahead_snap;
        due.retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
        if due.is_empty() {
            let ns = started.elapsed().as_nanos() as u64;
            SPLIT[6].fetch_add(ns, Ordering::Relaxed);
            SPLIT[9].fetch_add(ns, Ordering::Relaxed);
            return;
        }
        let before = PREPARING[0].load(Ordering::Relaxed);
        crate::shadow::wide_each(due.len(), move |i| {
            let (shadow, from, to) = &due[i];
            Self::update(shadow, *from, *to);
        });
        // The time counted is the time it took, not the threads' sum.
        let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
    }

    /// The fills noted are done.
    fn fill(&mut self) {
        // Below this many the threads cost more than they save.
        const FEW: usize = 48;
        if self.fills.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        if self.fills.len() < FEW {
            for (dst, src, len) in self.fills.drain(..) {
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
        } else {
            let part = (self.fills.len() / 8).clamp(8, 32);
            crate::shadow::wide_each_scoped(self.fills.len(), part, &|lo, hi| {
                for &(dst, src, len) in &self.fills[lo..hi] {
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
            self.fills.clear();
        }
        let took = started.elapsed();
        PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        SPLIT[7].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }

    /// The textures due are brought up to date.
    fn refresh_textures(&mut self) {
        if self.due.len() < 2 || !wide_refresh() {
            self.due.drain(..).for_each(|staging| staging.refresh());
            return;
        }
        let _textures = crate::timeline::span("textures brought up to date");
        // The time counted is the time it took, not the threads' sum.
        let started = std::time::Instant::now();
        let before = PREPARING[2].load(Ordering::Relaxed);
        crate::shadow::wide_each_scoped(self.due.len(), 1, &|lo, hi| {
            for staging in &self.due[lo..hi] {
                staging.refresh();
            }
        });
        self.due.clear();
        let summed = PREPARING[2].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[2].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
    }

    fn flush(&mut self) {
        self.refresh_textures();
        self.index.clear();
        if self.refreshes.is_empty() {
            return;
        }
        let (began, all) = (std::time::Instant::now(), self.refreshes.len());
        let _flush = crate::timeline::span("refreshes of copies");
        self.flush_all();
        SPLIT[6].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
    }

    fn flush_all(&mut self) {
        // Most of a flush's copies are as they were: they are told so here,
        // from what the submission's asking found, before anything is asked
        // and any thread woken. (Thousands of them, the heap's buffer views
        // once a frame: on the threads, below.)
        const FEW: usize = 32;
        let kept = crate::watch::is_kept();
        crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
        if self.refreshes.len() <= FEW {
            let started = std::time::Instant::now();
            let all = self.refreshes.len();
            let ahead_snap = &self.ahead_snap;
            self.refreshes.retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
            crate::cores::log::note(crate::cores::log::COPIES, started.elapsed().as_micros() as u64);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            FLUSHES[2].fetch_add((all - self.refreshes.len()) as u64, Ordering::Relaxed);
        }
        let many = self.refreshes.len() > FEW;
        let mut lap = std::time::Instant::now();
        if many {
            AMONG[0].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
            lap = std::time::Instant::now();
        }
        // One write-watch asking for the copies that lie close together,
        // not one per copy.
        let ahead = !kept && self.refreshes.len() > 1;
        if ahead {
            let started = std::time::Instant::now();
            let ranges: Vec<(usize, usize)> = self
                .refreshes
                .iter()
                .filter(|r| r.0.asked_ahead())
                .map(|r| (r.1, r.2))
                .collect();
            if many {
                AMONG[3].fetch_add(ranges.len() as u64, Ordering::Relaxed);
            }
            crate::watch::ask_ahead(&ranges);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if many {
            AMONG[1].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
            lap = std::time::Instant::now();
        }
        if wide_refresh() && self.refreshes.len() >= 2 {
            // Each copy on its own, several at a time: a copy's refresh
            // writes that copy and reads title memory, nothing of another's.
            // The time counted is the time it took, not the threads' sum.
            let started = std::time::Instant::now();
            let before = PREPARING[0].load(Ordering::Relaxed);
            FLUSHES[3].fetch_add(self.refreshes.len() as u64, Ordering::Relaxed);
            // A number to a free thread, not a job to each copy.
            let check_noop = self.refreshes.len() > FEW;
            if ahead {
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
            let ahead_snap = &self.ahead_snap;
            crate::shadow::wide_each_scoped(self.refreshes.len(), if check_noop { 8 } else { 1 }, &|lo, hi| {
                let mut noops = 0u64;
                for (shadow, from, to) in &self.refreshes[lo..hi] {
                    if check_noop && shadow.nothing_new_with(ahead_snap, *from, *to - *from) {
                        noops += 1;
                        continue;
                    }
                    Self::update_with(ahead_snap, shadow, *from, *to);
                }
                if noops > 0 {
                    FLUSHES[2].fetch_add(noops, Ordering::Relaxed);
                }
            });
            self.refreshes.clear();
            let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
            PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        } else {
            if ahead {
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
            let ahead_snap = &self.ahead_snap;
            for (shadow, from, to) in self.refreshes.drain(..) {
                Self::update_with(ahead_snap, &shadow, from, to);
            }
        }
        if many {
            AMONG[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if ahead {
            crate::watch::ask_ahead_done();
        }
    }
}

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped is left alone.
///
/// The source is read through the kernel (`ReadProcessMemory`), which
/// reports an unmapped page instead of faulting. Asking `VirtualQuery` first
/// cost about 2 ms per copy in the title's big pools (it walks the page
/// tables to the region's end), which made copies run at 100-200 MB/s.
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return;
        }
        2 => return,
        _ => {}
    }
    if len == 0 {
        return;
    }
    if title_dst {
        // The kernel writes the destination: it must not be guarded, and it
        // must be a mapping of the host's.
        crate::watch::materialize(dst as usize, len);
        crate::watch::writing(dst as usize, len);
    }
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    // Only title destinations retry across runtime remappings; avoid a SeqCst
    // load on the ~13,000 host-destination fills/refreshes per frame.
    let whole = if title_dst {
        let since = crate::watch::changes();
        read(src, dst, len) || crate::watch::again_after_change(since, || read(src, dst, len))
    } else {
        read(src, dst, len)
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return;
    }
    // The copy failed: a source page is not there, or the destination is
    // not all mapped. Then the destination stays as it is (the kernel may
    // have written its first pages).
    if title_dst && !crate::texture::committed(dst, len) {
        crate::watch::lost("a copy of the title's", dst as usize, len);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if !title_dst && len >= 64 << 10 {
        read_sparse(src, dst, len);
    } else {
        read_pieces(src, dst, len);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
}

/// Like [`copy_mapped`] for host destinations in write-combined memory
/// (`D3D12_HEAP_TYPE_GPU_UPLOAD` Resizable BAR): streams title memory with
/// fault-safe AVX2 non-temporal stores (`vmovntdq` + `sfence`), falling back
/// to [`read_sparse`] / [`read_pieces`] on unmapped source holes.
pub(crate) fn copy_mapped_wc(dst: *mut u8, src: *const u8, len: usize) {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return;
        }
        2 => return,
        _ => {}
    }
    if len == 0 {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    let whole = read_with(src, dst, len, true);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if len >= 64 << 10 {
        read_sparse_with(src, dst, len, true);
    } else {
        read_pieces(src, dst, len);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
}

/// After a failed bulk read into host memory, skip contiguous holes. Never
/// cache the query across copies: the title may remap the same address.
fn read_sparse(src: *const u8, dst: *mut u8, len: usize) {
    read_sparse_with(src, dst, len, false);
}

fn read_sparse_with(src: *const u8, dst: *mut u8, len: usize, wc: bool) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
    };
    let mut offset = 0;
    while offset < len {
        let at = src.wrapping_add(offset);
        let to = dst.wrapping_add(offset);
        let remaining = len - offset;
        // A view in the runtime's books alone (`VICTORY_SOFT_VIEWS`) is a
        // placeholder to the host, which would have it read as zeros: its
        // bytes come from the pages, and the host is asked only about what
        // lies before the next such view.
        let mut plain = remaining;
        if let Some(soft) = crate::watch::soft() {
            let read_soft = if wc { soft.read_wc } else { soft.read };
            let (from_pages, n) = read_soft(at as usize, to, remaining);
            if from_pages && n != 0 {
                offset += n;
                continue;
            }
            if n != 0 {
                plain = n;
            }
        }
        // SAFETY: the query inspects an address and fills a local structure.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = unsafe { VirtualQuery(at.cast(), &mut info, size_of_val(&info)) };
        let n = (info.BaseAddress as usize).saturating_add(info.RegionSize)
            .saturating_sub(at as usize).min(plain);
        if size != size_of_val(&info) || n == 0 {
            read_pieces(at, to, remaining);
            break;
        }
        if info.State != MEM_COMMIT || info.Protect == PAGE_NOACCESS {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
            // SAFETY: this path is only used with a writable host destination.
            unsafe { to.write_bytes(0, n) };
        } else if !read_with(at, to, n, wc && n >= 4096) {
            // A mapping may change between query and read.
            read_pieces(at, to, n);
        }
        offset += n;
    }
}

fn read_pieces(src: *const u8, dst: *mut u8, len: usize) {
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read.
    for_pieces(src as usize, len, 64 << 10, |at, n| {
        let to = dst.wrapping_add(at - src as usize);
        if !read(at as *const u8, to, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                let to = dst.wrapping_add(at - src as usize);
                if !read(at as *const u8, to, n) {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    zero(to, n);
                }
            });
        }
    });
}

/// Zeros at `to`, in one 4 KiB page or two. It may be title memory (the
/// destination of a title's copy), which can go between the question whether
/// it is there and this.
fn zero(to: *mut u8, n: usize) {
    static ZEROS: [u8; 4096] = [0; 4096];
    if n <= ZEROS.len() && crate::safecopy::on() {
        // SAFETY: a destination that is not there fails the copy.
        if !unsafe { crate::safecopy::copy(to, ZEROS.as_ptr(), n) } {
            crate::watch::lost("zeros", to as usize, n);
        }
        return;
    }
    // SAFETY: inside the destination, which is mapped.
    unsafe { to.write_bytes(0, n) };
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    read(src, dst.as_mut_ptr(), dst.len())
}

/// Reads what is there of the `dst.len()` bytes of title memory at `src`,
/// zeros for the rest; returns how many bytes were there. Safe while the
/// runtime remaps title memory (the kernel, or a copy that takes the fault,
/// reads). What the runtime's record says is mapped is read in one go each,
/// and by pieces where that fails; memory it has no record of by pieces.
pub(crate) fn read_there(src: *const u8, dst: &mut [u8]) -> usize {
    dst.fill(0);
    let (start, len) = (src as usize, dst.len());
    let mut got = 0;
    let mut runs = crate::inplace::shown_runs(start, len);
    if runs.is_empty() {
        runs.push((start, len));
    }
    for (at, n) in runs {
        let piece = &mut dst[at - start..at - start + n];
        if read_into(at as *const u8, piece) {
            got += n;
            continue;
        }
        // (What failed may have written its first pages.)
        piece.fill(0);
        for_pieces(at, n, 64 << 10, |from, n| {
            let piece = &mut dst[from - start..from - start + n];
            if read_into(from as *const u8, piece) {
                got += n;
                return;
            }
            piece.fill(0);
            for_pieces(from, n, 4 << 10, |from, n| {
                let piece = &mut dst[from - start..from - start + n];
                if read_into(from as *const u8, piece) {
                    got += n;
                } else {
                    piece.fill(0);
                }
            });
        });
    }
    got
}

/// Copies `len` bytes from `src` to `dst` unless a source page is not
/// readable.
pub(crate) fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    read_with(src, dst, len, false)
}

fn read_with(src: *const u8, dst: *mut u8, len: usize, wc: bool) -> bool {
    // Views the runtime keeps in its books alone (`VICTORY_SOFT_VIEWS`) are
    // read from their pages, and stay as they are: no view of the host's is
    // made for our reading. What lies between them is read as before.
    if let Some(soft) = crate::watch::soft() {
        let read_soft = if wc { soft.read_wc } else { soft.read };
        let mut done = 0;
        while done < len {
            let (at, to) = (src.wrapping_add(done), dst.wrapping_add(done));
            let (mut from_pages, mut n) = read_soft(at as usize, to, len - done);
            if !from_pages && n != 0 && !(if wc { read_plain_wc(at, to, n) } else { read_plain(at, to, n) }) {
                // (Mapped so between the question and the read: once more.)
                (from_pages, n) = read_soft(at as usize, to, len - done);
                if !from_pages {
                    return false;
                }
            }
            if n == 0 {
                return false;
            }
            done += n;
        }
        return true;
    }
    // (The kernel's read does not fault into the handler that makes lazily
    // mapped title memory real.)
    crate::watch::materialize(src as usize, len);
    if wc { read_plain_wc(src, dst, len) } else { read_plain(src, dst, len) }
}

/// [`read`] of memory the host has mapped, or has not.
pub(crate) fn read_plain(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let _ = crate::safecopy::on();
    // SAFETY: the destination is mapped writable memory of `len` bytes;
    // a source page that is not there fails the copy.
    unsafe { crate::safecopy::copy(dst, src, len) }
}

/// [`read_plain`] using fault-safe AVX2 streaming stores into write-combined BAR.
fn read_plain_wc(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let _ = crate::safecopy::on();
    // SAFETY: the destination is mapped writable memory of `len` bytes;
    // a source page that is not there fails the copy.
    unsafe { crate::safecopy::copy_wc(dst, src, len) }
}

/// Copies host memory into title memory after a submission (what shaders
/// wrote), leaving pages that are not mapped alone.
pub(crate) fn write_mapped(dst: *mut u8, src: *const u8, len: usize) {
    crate::watch::materialize(dst as usize, len);
    let _ = crate::safecopy::on();
    let since = crate::watch::changes();
    let write = |at: usize, n: usize| {
        let from = src.wrapping_add(at - dst as usize);
        // SAFETY: the source is ours; a destination page that is not
        // there, or not writable, fails the copy.
        unsafe { crate::safecopy::copy(at as *mut u8, from, n) }
    };
    if len == 0 || write(dst as usize, len) {
        return;
    }
    for_pieces(dst as usize, len, 64 << 10, |at, n| {
        if !write(at, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                if write(at, n) {
                    return;
                }
                // A destination block may have been re-guarded or remapped concurrently.
                crate::watch::writing(at, n);
                if !write(at, n) && !crate::watch::again_after_change(since, || write(at, n)) {
                    crate::watch::lost("a host copy's bytes", at, n);
                }
            });
        }
    });
}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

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

/// The number of back buffers in the swap chain.
///
/// 8 buffers prevent buffer starvation in DXGI flip-discard mode when
/// multi-frame generation (up to 6X) presents multiple synthesized frames per
/// engine frame.
pub const BUFFERS: u32 = 8;

/// The swap chain and whether making or resizing it may be tried now: a
/// desktop can become presentable again, and DXGI calls during an outage
/// are throttled to one a second.
#[derive(Default)]
struct Presentation {
    presenter: Option<Presenter>,
    retry: SwapChainRetry,
}

#[derive(Default)]
struct SwapChainRetry {
    next_attempt: Option<Instant>,
}

impl SwapChainRetry {
    /// `Some(result)` when the call may be made now (a failed call waits a
    /// second before the next), `None` while it may not.
    fn attempt<T, E>(
        &mut self,
        now: Instant,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        if self.next_attempt.is_some_and(|next| now < next) {
            return None;
        }
        let result = operation();
        self.next_attempt = result.is_err().then(|| now + Duration::from_secs(1));
        Some(result)
    }
}

struct Presenter {
    swap_chain: IDXGISwapChain3,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    copy: HostList,
    /// With presents sent ahead ([`late_free_present`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    ahead: Vec<(HostList, u64)>,
    hwnd: HWND,
    meter: Meter,
    composer: Option<crate::compose::Composer>,
    /// Draws a single packed-float plane into the FP16 swap chain
    /// (R11G11B10_FLOAT, R9G9B9E5); made at the first such present.
    single: Option<crate::compose::Composer>,
    /// Launcher-controlled performance HUD overlay (Scheme A compact card).
    hud: hud::Hud,
    /// Optional direct GPU back-buffer video recorder (`VICTORY_GPU_RECORD`).
    recorder: recorder::GpuRecorder,
    /// The swap chain lets a frame be shown at once ([`tearing`]): its flags, kept for
    /// ResizeBuffers, which may not change them.
    tearing: bool,
    /// Presents ask for that; off for the rest of the run once one such present is refused.
    presents_tearing: bool,
    /// A refused present was logged.
    present_refused: bool,
}

/// Whether the swap chain lets a frame be shown as soon as it is presented, not at the screen's
/// next refresh (`DXGI_FEATURE_PRESENT_ALLOW_TEARING`; `VICTORY_TEARING=0`: not). Without it a
/// window in front, which Windows then shows without its compositor ("independent flip"), had
/// each frame wait for a refresh with two buffers: frame times rounded up to whole refreshes,
/// about 2 fps fewer than the same window behind another (2026-11-28). On a G-SYNC or FreeSync
/// screen nothing tears; on others a frame may.
fn tearing(factory: &IDXGIFactory2) -> bool {
    if std::env::var("VICTORY_TEARING").is_ok_and(|v| v.trim() == "0") {
        return false;
    }
    let Ok(factory) = factory.cast::<IDXGIFactory5>() else { return false };
    let mut allowed = windows::core::BOOL(0);
    // SAFETY: a BOOL-sized answer for this feature.
    let asked = unsafe {
        factory.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            (&raw mut allowed).cast(),
            size_of_val(&allowed) as u32,
        )
    };
    asked.is_ok() && allowed.as_bool()
}

/// The swap chain's flags for [`tearing`].
fn chain_flags(tearing: bool) -> DXGI_SWAP_CHAIN_FLAG {
    if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) }
}

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
/// The frame rate the meter last counted, in tenths of a frame a second (0: none yet): for the
/// line at the top of the picture (`menu.rs`).
pub(crate) static METER_FPS_TENTHS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Logs how even the frames since the last line were: the median, the 95th
/// and 99th percentile and the longest interval between presents, and how
/// many took over 50 and over 100 ms (a frame rate of 30 with every frame
/// at 33 ms plays smoothly; one with frames of 20 and 80 ms stutters).
fn frame_times_line(intervals: &mut Vec<f32>) -> Option<(usize, f32, f32, f32, f32)> {
    if intervals.is_empty() {
        return None;
    }
    intervals.sort_unstable_by(f32::total_cmp);
    let at = |q: f32| intervals[((intervals.len() - 1) as f32 * q).round() as usize];
    let over = |ms: f32| intervals.iter().filter(|&&t| t > ms).count();
    let count = intervals.len();
    let (p50, p95, p99, max) = (at(0.5), at(0.95), at(0.99), intervals[count - 1]);
    tracing::info!(
        target: "victory_gpu::frame_times",
        "frame times: {} frames, median {:.1} ms, p95 {:.1}, p99 {:.1}, longest {:.1}; {} over 50 ms, {} over 100 ms",
        count,
        p50,
        p95,
        p99,
        max,
        over(50.0),
        over(100.0)
    );
    intervals.clear();
    Some((count, p50, p95, p99, max))
}

struct Meter {
    frame_log: Option<frame_log::FrameLog>,
    since: std::time::Instant,
    frames: u32,
    #[cfg(feature = "diagnostics")]
    copy_stats_frames: u64,
    /// Every presented frame's length since the last long `frame times` line (diagnostics: for
    /// the percentiles of `scripts\bench.ps1`), taken from [`Meter::intervals`].
    #[cfg(feature = "diagnostics")]
    each: FrameTimes,
    drawn: u64,
    logged: std::time::Instant,
    /// Presents counted over the same reporting window as failed table binds.
    table_slot_frames: u64,
    /// The last present counted, and the intervals between presents since
    /// the last frame-rate line, in ms: what the average hides (stutter).
    last: std::time::Instant,
    seen_present: bool,
    window: u64,
    budget: pacing::Window,
    samples: Option<Vec<u128>>,
    intervals: Vec<f32>,
    /// The caption the window had, once read.
    caption: Option<Vec<u16>>,
}

/// The length of each presented frame, in tenths of a millisecond (diagnostics builds):
/// the 5-second line has one second's average, the percentiles need every frame. Frames
/// the title presents, so with frame generation these are the rendered ones. Filled from the
/// intervals the meter measures for [`frame_times_line`], not by a clock of its own.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct FrameTimes {
    since: Option<std::time::Instant>,
    each: Vec<u32>,
    /// Frames past [`FrameTimes::MAX`], not kept.
    lost: u64,
}

#[cfg(feature = "diagnostics")]
impl FrameTimes {
    const MAX: usize = 50_000;

    /// The intervals between presents the meter measured (milliseconds), taken before it
    /// sorts and clears them.
    fn add(&mut self, intervals: &[f32]) {
        self.since.get_or_insert_with(std::time::Instant::now);
        for ms in intervals {
            if self.each.len() < Self::MAX {
                // (rounded up to a tenth, as the line says)
                let tenths = (ms * 10.0).ceil().max(0.0);
                self.each.push(tenths as u32);
            } else {
                self.lost += 1;
            }
        }
    }

    /// The `frame times` line of the frames since the last one, and starts again. Read by
    /// `scripts\bench.ps1`: `each (0.1 ms): <lengths in tenths of a millisecond>`.
    fn line(&mut self) {
        let each = std::mem::take(&mut self.each);
        let started = self.since.replace(std::time::Instant::now());
        let seconds = started.map_or(0.0, |s| s.elapsed().as_secs_f64());
        let lost = std::mem::take(&mut self.lost);
        if each.is_empty() {
            return;
        }
        let mut sorted = each.clone();
        sorted.sort_unstable();
        let tenth = |i: usize| f64::from(sorted[i]) / 10.0;
        let list: Vec<String> = each.iter().map(u32::to_string).collect();
        tracing::info!(
            target: "victory_gpu::framelog",
            "frame times: {} frames in {seconds:.1} s ({lost} not kept): shortest {:.1} ms, median {:.1}, longest {:.1}; each (0.1 ms): {}",
            each.len(),
            tenth(0),
            tenth(sorted.len() / 2),
            tenth(sorted.len() - 1),
            list.join(" ")
        );
    }
}

impl Drop for Meter {
    fn drop(&mut self) { self.report_budget(); }
}

impl Meter {
    fn new() -> Self {
        let now = std::time::Instant::now();
        let drawn = crate::draw::drawn();
        Meter {
            frame_log: frame_log::FrameLog::open(now, drawn),
            since: now,
            frames: 0,
            #[cfg(feature = "diagnostics")]
            copy_stats_frames: 0,
            #[cfg(feature = "diagnostics")]
            each: FrameTimes::default(),
            drawn: crate::draw::drawn(),
            logged: now,
            table_slot_frames: 0,
            last: now,
            seen_present: false,
            window: 0,
            budget: pacing::Window::default(),
            samples: std::env::var_os("VICTORY_FRAME_SAMPLES").filter(|v| v == "1").map(|_| Vec::new()),
            intervals: Vec::with_capacity(512),
            caption: None,
        }
    }

    fn report_budget(&mut self) {
        let w = std::mem::take(&mut self.budget);
        if w.attempts == 0 { return; }
        self.window += 1;
        let window = self.window;
        tracing::info!("present budget: window={window} intervals={} elapsed_ns={} over_60hz={} over_30hz={} attempts={} refused_attempts={} retried={} accepted={} status={} failed={}",
            w.intervals, w.elapsed_ns, w.over_60hz, w.over_30hz, w.attempts, w.refused_attempts,
            w.retried, w.accepted, w.status, w.failed);
        if let Some(samples) = &mut self.samples {
            tracing::info!("present intervals ns: window={window} {samples:?}");
            samples.clear();
        }
    }

    /// Whether the next frame counted makes the frame-rate line.
    fn line_due(&self) -> bool {
        self.since.elapsed() >= std::time::Duration::from_secs(1)
    }

    /// Counts a presented frame.
    fn frame(&mut self, hwnd: HWND, first: i32, retry: Option<i32>) {
        crate::pipeline::presented();
        #[cfg(feature = "diagnostics")]
        tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
        #[cfg(feature = "diagnostics")]
        crate::copystat::presented();
        // Launch time as the player sees it: from the process's creation,
        // which is before anything of ours runs.
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| {
            use windows_sys::Win32::Foundation::FILETIME;
            use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
            // SAFETY: our own process and valid out pointers.
            let ok = unsafe {
                GetSystemTimeAsFileTime(&mut now);
                GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user)
            } != 0;
            let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
            if ok {
                let ms = ticks(now).saturating_sub(ticks(created)) / 10_000;
                tracing::info!(ms, "first frame presented");
            }
        });
        self.frames += 1;
        crate::cardmeter::collect();
        self.table_slot_frames += 1;
        #[cfg(feature = "diagnostics")]
        {
            self.copy_stats_frames += 1;
        }
        let now = std::time::Instant::now();
        if let Some(log) = &mut self.frame_log
            && let Err(error) = log.present(now, crate::draw::drawn())
        {
            tracing::warn!(%error, "stopped writing frame CSV");
            self.frame_log = None;
        }
        let elapsed_frame = now - self.last;
        let interval = self.seen_present.then_some(elapsed_frame);
        self.seen_present = true;
        self.budget.observe(interval, first, retry);
        if let (Some(dt), Some(samples)) = (interval, &mut self.samples) {
            samples.push(dt.as_nanos());
        }
        self.intervals.push(elapsed_frame.as_secs_f32() * 1000.0);
        self.last = now;
        let elapsed = self.since.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.each.add(&self.intervals);
        let ft = frame_times_line(&mut self.intervals);
        self.report_budget();
        static TRACE_MEMORY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var_os("VICTORY_MEMORY_TRACE").is_some_and(|v| v == "1")
        });
        if *TRACE_MEMORY {
            let (resident, committed) = hud::process_memory();
            tracing::info!(
                process_resident_mib = resident >> 20,
                process_commit_mib = committed >> 20,
                physical_free_mib = crate::residency::physical_free() >> 20,
                "frame memory sample"
            );
            if let Some(host) = host() {
                host.log_video_memory("with the frame memory sample");
            }
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        METER_FPS_TENTHS.store((fps * 10.0).round() as u32, Ordering::Relaxed);
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
        // Of a frame, ms preparing submissions and ms waiting for the GPU.
        let [cpu, gpu] = [0, 1].map(|i| {
            SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames
        });
        let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
            let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
            PREPARING[i].swap(0, Ordering::Relaxed) as f64 / scale / frames
        });
        let [back_ms, back_mb] = [0, 1].map(|i| {
            COPY_BACK[i].swap(0, Ordering::Relaxed) as f64 / [1e3, 1e6][i] / frames
        });
        let dropped = crate::draw::take_dropped() as f64 / frames;
        let indirect = crate::list::take_indirect() as f64 / frames;
        let left_out = crate::pipeline::take_left_out() as f64 / frames;
        let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
        let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
        let refused = BUDGET_NOTES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        let biggest = BUDGET_NOTES[1].swap(0, Ordering::Relaxed);
        tracing::info!(
            "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame; {refused:.2} indirect records a frame ran empty for want of their list's budget (2^27), the largest cost of one {biggest} (0: under 2^22)"
        );
        crate::shadow::exact_line(frames);
        crate::descriptor::sync_line(frames);
        late_line(frames);
        crate::queue::behind_line(frames);
        crate::streamline::line(frames);
        crate::resource::slot_evict_line();
        card_clock_line(frames, ms);
        let card_gpu_ms = crate::cardmeter::line(frames);
        crate::shadow::back_line(frames);
        let (cpu_submit_ms, refreshes_ms, card_copies_ms) = submit_split_line(frames);
        if let Some((n, p50, p95, p99, max)) = ft {
            let eff_gpu_ms = card_gpu_ms.unwrap_or(gpu);
            let gpu_util_pct = if p50 > 0.0 {
                ((eff_gpu_ms / f64::from(p50)) * 100.0).min(100.0)
            } else {
                0.0
            };
            let bottleneck = if cpu_submit_ms >= eff_gpu_ms * 1.15 {
                "cpu_submit"
            } else if eff_gpu_ms >= cpu_submit_ms * 1.15 {
                "gpu"
            } else {
                "balanced"
            };
            tracing::info!(
                target: "victory_gpu::perf",
                frames = n,
                fps = format_args!("{fps:.1}"),
                ft_p50_ms = format_args!("{p50:.1}"),
                ft_p95_ms = format_args!("{p95:.1}"),
                ft_p99_ms = format_args!("{p99:.1}"),
                ft_max_ms = format_args!("{max:.1}"),
                cpu_submit_ms = format_args!("{cpu_submit_ms:.1}"),
                refreshes_ms = format_args!("{refreshes_ms:.1}"),
                card_copies_ms = format_args!("{card_copies_ms:.1}"),
                cpu_back_ms = format_args!("{back_ms:.1}"),
                gpu_busy_ms = format_args!("{eff_gpu_ms:.1}"),
                gpu_wait_ms = format_args!("{gpu:.1}"),
                gpu_util_pct = format_args!("{gpu_util_pct:.0}"),
                bottleneck,
                "perf summary"
            );
        }
        fresh_open_line(frames);
        crate::mesh_rest::line(frames);
        crate::heap_marks::line(frames);
        #[cfg(feature = "diagnostics")]
        split_line(frames);
        {
            let [passes, pieces, compares] = [0, 1, 2].map(|i| CARD_PASSES[i].swap(0, Ordering::Relaxed) as f64 / frames);
            let wc_left = crate::shadow::WC_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            let gpu_ro_left = crate::shadow::GPU_RO_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            if passes + compares + wc_left + gpu_ro_left > 0.0 {
                tracing::info!(
                    "our passes over copies in the card's memory per frame: {passes:.0} hash passes over {pieces:.0} pieces after \
                     ranges were sent up (VICTORY_CARD_REHASH_RUNS=1 joins them: now {}), {compares:.0} compare passes; \
                     {wc_left:.1} MB declared written in write-combined memory left on the card (VICTORY_WC_NO_BACK); \
                     {gpu_ro_left:.1} MB declared written in GPU-read-only memory clipped",
                    if rehash_runs() { "on" } else { "off" }
                );
            }
        }
        {
            let [own, asking, still, all] =
                [0, 1, 2, 3].map(|i| crate::texture::REFRESH_WAITS[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
            if all >= 1.0 {
                tracing::info!(
                    "texture refreshes per frame, all threads: {all:.1} ms, of them {own:.1} ms waiting for a texture another thread \
                     is refreshing, {asking:.1} ms asking the write watch and the guards, {still:.1} ms waiting for title memory to \
                     hold still (the runtime remapping it); the rest is reading, hashing and detiling"
                );
            }
            let [cpu_us, cpu_bytes, cpu_textures] =
                [0, 1, 2].map(|i| crate::texture::DETILED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            let modes: Vec<String> = crate::texture::BY_MODE
                .iter()
                .enumerate()
                .filter_map(|(mode, bytes)| {
                    let mb = bytes.swap(0, Ordering::Relaxed) as f64 / frames / 1e6;
                    (mb >= 0.05).then(|| format!("{} {mb:.1}", victory_formats::texture::Swizzle(mode as u32).name()))
                })
                .collect();
            if cpu_bytes > 0.0 {
                tracing::info!(
                    "texture detiling per frame: on the PC {:.2} ms for {:.1} MB ({cpu_textures:.1} textures); \
                     MB by swizzle mode: {}",
                    cpu_us / 1e3,
                    cpu_bytes / 1e6,
                    modes.join(", ")
                );
            }
            let [through, left, filled, short] =
                [0, 1, 2, 3].map(|i| crate::texture::UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if through + left + filled > 0.0 {
                tracing::info!(
                    "texture refreshes that did not wait for title memory to hold still, per frame (VICTORY_TEXTURE_NO_WAIT=1): \
                     {through:.1} read through the kernel, {left:.1} left for the next refresh (a page was not there), \
                     {filled:.1} first fillings from the pages there, {short:.1} of them \
                     with less than was mapped (looked at again)"
                );
            }
            let [read, waited] =
                [0, 1].map(|i| crate::texture::EXACT_UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if read + waited > 0.0 {
                tracing::info!(
                    "exact texture refreshes (uploads before a bake) that found title memory being remapped, per frame: \
                     {read:.1} read whole through the kernel without waiting, {waited:.1} waited (a page was not there)"
                );
            }
        }
        {
            let [copies, joined] = [0, 1].map(|i| COPIES_JOINED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if copies > 0.0 {
                tracing::info!(
                    "title buffer copies recorded per frame: {copies:.0}, of them {joined:.0} continue the one before \
                     (VICTORY_JOIN_COPIES=1 makes those one copy with it: now {})",
                    if join_copies() { "on" } else { "off" }
                );
            }
        }
        // Passes over the heap's buffer views for shaders that pick them by index.
        let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
        let picked_ms =
            crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
        // Copies between depth textures and their colour twins, each way.
        let [twin_to_depth, twin_to_colour] =
            [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Depth planes drawn from their twins.
        let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        // Copies in the card's memory (`crate::shadow::cards`).
        let card = crate::shadow::card_stats();
        #[cfg(feature = "diagnostics")]
        let slow = crate::watch::slow_asks();
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
            self.logged = std::time::Instant::now();
            #[cfg(feature = "diagnostics")]
            self.each.line();
            crate::procmem::line();
            crate::hostmem::second();
            let table_slot_drops = crate::draw::take_table_slot_drops();
            let table_slot_frames = std::mem::take(&mut self.table_slot_frames);
            let table_slot_drops_per_frame = table_slot_drops as f64 / table_slot_frames as f64;
            tracing::info!(
                "placed texture views: {} writes of another view of the texture a slot showed (it kept the old view until the new was made)",
                crate::descriptor::host::KEPT_VIEWS.load(Ordering::Relaxed)
            );
            crate::tiles::status();
            {
                let [queued, due, away, partly, oldest, again] =
                    [0, 1, 2, 3, 4, 5].map(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Ordering::Relaxed));
                let [same, parts, tails] =
                    [0, 1, 2].map(|i| crate::draw::HEAP_TEXTURES_PARTLY[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures picked by index, the queue: {queued} slots, {due} of them due (the oldest not uploaded yet written \
                     {oldest} frames ago), {away} waiting for their memory, {partly} uploaded in part, {again} uploaded whole and \
                     waiting to be looked at again; since the start: {} slots found uploaded already by \
                     the draws that read them through tables, {} writes of tables' slots (due some frames later), {} slots taken out \
                     as read through a table, {parts} uploads of textures not all mapped ({tails} of them without their first page), \
                     {same} looks that found no more mapped; {} slots made stale by a newer view of other memory there, \
                     {} ranges of memory mapped, unmapped or written under texture views ({} evicted from history), {} slots made due by them, \
                     {} made slots found unmapped and made null",
                    crate::draw::HEAP_TEXTURES_TABLED.load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[0].load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[0].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[2].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[3].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[4].load(Ordering::Relaxed)
                );
                // What the queue's room test (`crate::resource::room`) weighs.
                if let Some([budget, used, blocks, buffers, targets, line, effective, filled]) =
                    crate::resource::room_terms(host().and_then(|h| h.video_memory()))
                {
                    let weighed = used.saturating_sub(blocks) + buffers + targets;
                    tracing::info!(
                        "the texture queue's room: {used} MB in use - {blocks} MB free in texture blocks + {buffers} MB kept for \
                         card copies of title buffers + {targets} MB kept for render targets = {weighed} MB against a line of \
                         {line} MB ({:.1} % of a budget of {budget} MB; {effective} MB after face headroom, {filled} MB in texture \
                         copies): {}",
                        line as f64 * 100.0 / budget.max(1) as f64,
                        if weighed < effective { "room" } else { "no room, new textures wait" }
                    );
                }
                let first_full = crate::draw::HEAP_TEXTURES_FIRST_FULL.swap(0, Ordering::Relaxed);
                let [allow, explicit, no_memory, allowance_off, filled, whole] =
                    crate::resource::first_upload_reasons();
                tracing::info!(
                    "first host textures admitted just over the room line in the last 5 seconds: {first_full}; \
                     first-upload room decisions: {allow} allowed, {explicit} refused by an explicit byte limit, {no_memory} without memory info, \
                     {allowance_off} with the allowance off, {filled} at the texture-copy ceiling, {whole} at the whole-card budget"
                );
                let [looks, mapped, same, staged, all, made, views] =
                    [0, 1, 2, 3, 4, 5, 6].map(|i| crate::draw::HEAP_TEXTURE_NANOS[i].swap(0, Ordering::Relaxed) / 1_000_000);
                let rest = all.saturating_sub(looks + mapped + same + staged + made + views);
                let parts = crate::draw::HEAP_TEXTURE_REST.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
                let waits = crate::descriptor::LOCK_WAITS.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
                let passes = crate::draw::HEAP_TEXTURE_PASSES.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                let slots = crate::draw::HEAP_TEXTURE_SLOTS.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                if all > 0 {
                    tracing::info!(
                        "the pass over textures picked by index, in the last 5 seconds: {all} ms in all, of them {looks} ms looking \
                         again at slots uploaded whole, {mapped} ms asking what of a texture's memory is mapped, {same} ms asking \
                         whether a host copy holds what memory holds, {made} ms making host copies (creation and residency), \
                         {views} ms making the slots' views, {staged} ms staging uploads, {} ms the rest; uploaded since the start: \
                         {} textures, {} MB",
                        all.saturating_sub(looks + mapped + same + staged + made + views),
                        crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                        crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20
                    );
                }
                let served = crate::descriptor::host::SERVED.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                if served[0] + served[3] > 0 {
                    tracing::info!(
                        "textures picked by index served for the first time in the last 5 seconds: {} at their first look, \
                         {:.1} frames after they were due ({} at most: the pass's own lateness), {} after their memory was \
                         found not there, {:.1} frames after their write ({} at most)",
                        served[0],
                        served[1] as f64 / served[0].max(1) as f64,
                        served[2],
                        served[3],
                        served[4] as f64 / served[3].max(1) as f64,
                        served[5]
                    );
                }
                if all > 0 || parts[7] > 0 {
                    let [queue, records, prints, ahead, shown, whole, checks, before] = parts;
                    let [n_frame, n_early, n_bake, t_frame, t_early, t_bake, at_time, at_bytes] = passes;
                    tracing::info!(
                        "the pass over textures picked by index, its rest in the last 5 seconds: {queue} ms telling the queue \
                         what came of each slot, {records} ms reading the slots' records, {prints} ms fingerprints after uploads \
                         and looks that found the host copy the same, {ahead} ms handing first uploads to the copy queue ahead, \
                         {shown} ms slots shown after their upload, flipped or made at once, {whole} ms asking whether a staged \
                         texture's memory is all there, {checks} ms other checks, {} ms not told apart; waited for locks: the \
                         queue's {} ms by the pass ({} ms by other threads), the views' {} ms by the pass ({} ms by other threads); \
                         {before} ms before the passes' loops (not in the line above); passes: {n_frame} the frame's ({} ms), \
                         {n_early} early ({} ms), {n_bake} before bakes ({} ms), {at_time} stopped at their time, {at_bytes} at their \
                         bytes; slots taken {}: {} looked at again and unchanged, {} memory not there, {} no more of it there, \
                         {} nothing to bring up to date, {} held back for room, {} the same as their host copy, {} uploaded \
                         ahead, {} uploaded in the pass's list, {} read through tables",
                        rest.saturating_sub(queue + records + prints + ahead + shown + whole + checks),
                        waits[0],
                        waits[1],
                        waits[2],
                        waits[3],
                        t_frame / 1_000_000,
                        t_early / 1_000_000,
                        t_bake / 1_000_000,
                        slots[0],
                        slots[1],
                        slots[2],
                        slots[3],
                        slots[4],
                        slots[5],
                        slots[6],
                        slots[7],
                        slots[8],
                        slots[9],
                    );
                }
                let shown = crate::draw::HEAP_TEXTURE_SHOWN.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                let nothing = crate::draw::HEAP_TEXTURE_NOTHING.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                let ahead_of = crate::draw::HEAP_TEXTURE_BEFORE.each_ref().map(|n| n.swap(0, Ordering::Relaxed) / 1_000_000);
                if all > 0 || parts[7] > 0 {
                    let [made_ns, after_ns, flipped_ns, made, after, flipped] = shown;
                    let [due_by_memory, remade, due_list] = ahead_of;
                    tracing::info!(
                        "the pass over textures picked by index, its parts in the last 5 seconds: slots shown: {} ms made at \
                         once ({made}), {} ms shown after their upload ({after}), {} ms flipped ({flipped}); nothing to bring \
                         up to date: {} views of textures the host writes, {} without a texture, {} the host's own texture, {} of \
                         them made at once; before the loops: {due_by_memory} ms making slots due, {remade} ms views made again \
                         and slots flipped, {due_list} ms taking the slots due, {} ms the rest",
                        made_ns / 1_000_000,
                        after_ns / 1_000_000,
                        flipped_ns / 1_000_000,
                        nothing[0],
                        nothing[1],
                        nothing[2],
                        nothing[3],
                        parts[7].saturating_sub(due_by_memory + remade + due_list),
                    );
                }
                if crate::descriptor::host::show_new_later() {
                    tracing::info!(
                        "slots of textures made while lists sent before them ran, shown once those had run \
                         (VICTORY_SHOW_NEW_LATER=1), since the start: {}",
                        crate::descriptor::host::NEW_LATER.load(Ordering::Relaxed)
                    );
                }
                // The queue's lock by place (`crate::descriptor::queue_site`).
                let lock = crate::descriptor::QUEUE_LOCK.each_ref().map(|row| row.each_ref().map(|n| n.swap(0, Ordering::Relaxed)));
                let [taken, waited, held, skipped] = lock;
                if taken.iter().sum::<u64>() + skipped.iter().sum::<u64>() > 0 {
                    let ms = |ns: u64| ns / 1_000_000;
                    tracing::info!(
                        "the texture queue's lock in the last 5 seconds: taken {} times ({} by the pass asking of or telling of a \
                         slot, {} taking the slots due, {} making slots due, {} noting a slot's record, {} by table reads, {} for \
                         stale views, {} else); waited for {} ms ({}, {}, {}, {}, {}, {}, {} ms by the same places); held {} ms \
                         taking the slots due, {} ms making slots due, {} ms for stale views; not taken {} times, as nothing would \
                         have changed ({} noting a slot's record, {} by table reads, {} for stale views); since the start, {} slots \
                         taken out by a table read after the first of their frame (VICTORY_TABLED_REREAD=1), {} records of textures \
                         the host writes left out of the queue (VICTORY_QUEUE_HOST_TEXTURES=0)",
                        taken.iter().sum::<u64>(),
                        taken[0],
                        taken[1],
                        taken[2],
                        taken[3],
                        taken[4],
                        taken[5],
                        taken[6],
                        ms(waited.iter().sum::<u64>()),
                        ms(waited[0]),
                        ms(waited[1]),
                        ms(waited[2]),
                        ms(waited[3]),
                        ms(waited[4]),
                        ms(waited[5]),
                        ms(waited[6]),
                        ms(held[1]),
                        ms(held[2]),
                        ms(held[5]),
                        skipped.iter().sum::<u64>(),
                        skipped[3],
                        skipped[4],
                        skipped[5],
                        crate::descriptor::host::TABLED_WRITES[2].load(Ordering::Relaxed),
                        crate::descriptor::host::HOST_TEXTURES_LEFT_OUT.load(Ordering::Relaxed),
                    );
                }
            }
            if crate::resource::held_only() {
                let [copies, bytes, grown, whole] = [0, 1, 2, 3].map(|i| crate::resource::HELD[i].load(Ordering::Relaxed));
                let [flipped, missed] = [0, 1].map(|i| crate::descriptor::host::FLIPPED[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures from the first level viewed, since the start: {copies} host copies of the \
                     levels viewed alone ({} MB on the card, {} MB of title memory whole), {grown} replaced by one with more levels, \
                     {flipped} slots made from their new view after its upload had run ({missed} written again first); {} uploads left \
                     out as the host copy held those bytes; {} MB of texture blocks free; \
                     {} looks for textures to let go, {:.2} ms each, the longest {:.1}",
                    bytes >> 20,
                    whole >> 20,
                    crate::draw::HEAP_TEXTURES_SAME.load(Ordering::Relaxed),
                    crate::pool::texture_room() >> 20,
                    crate::resource::SWEPT_US[0].load(Ordering::Relaxed),
                    crate::resource::SWEPT_US[1].load(Ordering::Relaxed) as f64
                        / 1e3
                        / crate::resource::SWEPT_US[0].load(Ordering::Relaxed).max(1) as f64,
                    crate::resource::SWEPT_US[2].load(Ordering::Relaxed) as f64 / 1e3
                );
            }
            // `SLOT_EVICT` and `SLOT_STATE` were counted but never said: whether
            // the memory stack's eviction frees anything on a small card was not
            // to be seen.
            if crate::resource::slot_evict_on() {
                let e = crate::resource::SLOT_EVICT.each_ref().map(|a| a.load(Ordering::Relaxed));
                let s = crate::resource::SLOT_STATE.each_ref().map(|a| a.load(Ordering::Relaxed));
                tracing::info!(
                    "textures let go with their slots under pressure (VICTORY_SLOT_EVICT), since the start: {} textures ({} MB), \
                     {} slots put back to waiting, {} made again ({} of them within 2 s, away {:.1} s on average), {} given up \
                     as a draw used them meanwhile; the last look: {}, of {} idle-looking textures {} kept as a table showed \
                     them lately and {} not to be taken (a slot shaders pick by index shows them)",
                    e[0],
                    e[1] >> 20,
                    e[2],
                    e[3],
                    e[4],
                    e[5] as f64 / 10.0 / e[3].max(1) as f64,
                    e[6],
                    if s[0] != 0 { "evicting" } else { "not evicting" },
                    s[3],
                    s[1],
                    s[2]
                );
            }
            {
                let mode = crate::watch::page_writes();
                let [writes, bytes, guarded, plain] = [0, 1, 2, 3].map(|i| crate::watch::WRITTEN[i].load(Ordering::Relaxed));
                let [kept, dropped, slots, uploaded] =
                    [0, 1, 2, 3].map(|i| crate::descriptor::host::PAGE_WRITES[i].load(Ordering::Relaxed));
                tracing::info!(
                    "writes behind the guards, since the start: {writes} DirectStorage writes into physical pages at addresses the                      title had mapped ({} MB); {guarded} guarded 64 KiB blocks of host copies lay under them ({}); {plain} reads to                      plain addresses finished ({}); {kept} ranges under texture views kept for the texture pass ({dropped} dropped);                      {slots} slots of placed textures held their bytes, {uploaded} of them uploaded before the write ({})                      (VICTORY_PAGE_WRITES: unset or guards opens the guarded blocks, 0 counts only, 1, slots, all)",
                    bytes >> 20,
                    if mode & 1 != 0 { "opened, taken again" } else { "left as they were" },
                    if mode & 4 != 0 { "told as well" } else { "counted only" },
                    if mode & 2 != 0 { "made due again" } else { "left as they were" }
                );
            }
            #[cfg(feature = "diagnostics")]
            tracing::info!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            if crate::shadow::cards() {
                let per_frame = |i: usize| card[i] as f64 / frames;
                tracing::info!(
                    "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                     {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                     ({:.1} MB) with {:.1} more waits for the card ({:.1} ms)",
                    card[7],
                    card[8] >> 20,
                    card[9] >> 20,
                    per_frame(0) / 1e6,
                    per_frame(1),
                    per_frame(2),
                    per_frame(3),
                    per_frame(4) / 1e6,
                    per_frame(5),
                    per_frame(6) / 1e3
                );
            }
            let [raw_srv, raw_uav] = crate::descriptor::host::raw_view_counts();
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies {copy_ms:.1} ms \
                 {copy_mb:.1} MB, textures {texture_ms:.1} ms {texture_mb:.1} MB; {gpu:.1} on the \
                 GPU; {back_ms:.1} copying back {back_mb:.1} MB), {draws:.0} draws/frame, \
                 dropped {dropped:.0} draws or dispatches ({making} being made) and \
                 {indirect:.0} indirect ({left_out:.0} of all these left out on purpose: \
                 ray-tracing passes without the structure builder); heap buffers {picked:.1} passes {picked_ms:.1} ms;                  texture slots written so far: {placed} placed, {objects} of objects; \
                 textures picked by index: {picked_textures} uploaded so far ({picked_mb} MB), \
                 {picked_waiting} waiting, {picked_away} passed over unmapped; depth textures with                  unordered access: {du0} made, bound as depth {du1}x, cleared as depth {du2}x,                  unordered views refused {du3}x; buffer views left null as the host would refuse them: {refused}; \
                 raw view clamp (past end, shortened, sub-dword, unaligned) since start: SRV {raw_srv:?}, UAV {raw_uav:?}; \
                 binds dropped for lack of contiguous slots for fresh descriptor tables: {table_slot_drops_per_frame:.2}/frame \
                 ({table_slot_drops} direct and indirect in this interval)",
                picked_textures = crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                picked_mb = crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20,
                picked_waiting = crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
                picked_away = crate::draw::HEAP_TEXTURES_AWAY.load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
                refused = format!(
                    "{} ({} copies made of views off their buffer's elements); depth twins: {} alive, {} depth textures left without one; twin copies per frame: {twin_to_depth:.1} into depth textures, {twin_to_colour:.1} into twins; depth planes: {planes:.1} drawn from their twins per frame, {} times not given back to a twin, {} times used before the pass",
                    crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
                    crate::shadow::OWN_MADE.load(Ordering::Relaxed),
                    crate::resource::TWINS[0].load(Ordering::Relaxed),
                    crate::resource::TWINS[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[2].load(Ordering::Relaxed)
                ),
                making = crate::pipeline::making(),
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed)
            );
            let (defrag_dispatches, defrag_groups, defrag_indirect) = crate::draw::defrag_counts();
            if defrag_dispatches > 0 || defrag_indirect > 0 {
                tracing::info!(
                    dispatches = defrag_dispatches,
                    groups = defrag_groups,
                    indirect = defrag_indirect,
                    sites = victory_shader::emit::defrag_meet_sites(),
                    lds_reads = victory_shader::emit::defrag_lds_sites().0,
                    lds_writes = victory_shader::emit::defrag_lds_sites().1,
                    "CS_DefragHeap_ComputeRelocations since start"
                );
            }
            #[cfg(feature = "diagnostics")]
            {
                let put = [0, 1, 2, 3].map(|i| crate::shadow::PUT[i].swap(0, Ordering::Relaxed) as f64 / frames);
                tracing::info!(
                    "what shaders wrote put into title memory per frame: {:.0} pieces in {:.0} writes, {:.1} MB; {:.0} pieces joined over gaps",
                    put[0],
                    put[1],
                    put[2] / 1e6,
                    put[3]
                );
                traffic::line(self.copy_stats_frames as f64);
                crate::copystat::log(std::mem::take(&mut self.copy_stats_frames) as f64);
                for (why, n) in drops.iter().take(40) {
                    tracing::info!(
                        "dropped {:.1}/frame without a host pipeline: {why}",
                        *n as f64 / frames
                    );
                }
            }
        }
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let Some(caption) = &self.caption else { return };
        // With frame generation showing more frames than are rendered, both rates.
        let text = match crate::streamline::shown_per_frame() {
            1 => format!(" | VIctory-NVIDIA {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame"),
            per => format!(" | VIctory-NVIDIA {fps:.0} fps (frame gen {:.0} fps) {ms:.1} ms/frame {draws:.0} draws/frame", fps * f64::from(per)),
        };
        let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

impl Host {
    /// Shows `texture`, which is in `state` (a host state) and stays in it,
    /// as frame `frame` (saved if captures are on). `None` if nothing was
    /// shown; else, in diagnostics builds, whether the frame was black.
    #[allow(dead_code)]
    pub(crate) fn present(&self, texture: &ID3D12Resource, state: u32, frame: u64) -> Option<bool> {
        self.present_planes(texture, state, None, frame, false)
    }

    /// Shows `texture`, optionally alpha-compositing a second `overlay` plane
    /// over it (Series S two-plane presentation), and returns them to their
    /// states. Each is shown whole over the whole screen. `video` is the movie
    /// class decided at the title's Present; it travels through composer
    /// fallbacks and frame generation unchanged.
    pub(crate) fn present_planes(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        frame: u64,
        video: bool,
    ) -> Option<bool> {
        self.present_placed(texture, state, overlay, [crate::compose::Placement::WHOLE; 2], frame, video)
    }

    /// [`Host::present_planes`] with each plane's source rectangle and place
    /// on the screen (`placement`: the base plane's, the overlay's). A base
    /// plane shown whole with no overlay is copied as it is; anything else
    /// is drawn by the composer.
    pub(crate) fn present_placed(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        placement: [crate::compose::Placement; 2],
        frame: u64,
        video: bool,
    ) -> Option<bool> {
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let base_view = crate::compose::view(&desc);
        let over = overlay.and_then(|(over, over_state)| {
            // SAFETY: a live overlay resource.
            let over_desc = unsafe { over.GetDesc() };
            Some((over, D3D12_RESOURCE_STATES(over_state as i32), crate::compose::view(&over_desc)?))
        });
        // The composer's work: the base plane's view format, and the overlay
        // if there is one (both must be views a shader can read).
        let planes = match (base_view, over) {
            (Some(base_fmt), Some(over)) => Some((base_fmt, Some(over))),
            (Some(base_fmt), None) if !placement[0].is_whole(desc.Width, desc.Height) => Some((base_fmt, None)),
            _ => None,
        };
        // A single plane the swap chain cannot take as it is (a sampleable
        // R11G11B10_FLOAT or R9G9B9E5) is drawn by the compositor, alone, in
        // its view format.
        let single = (planes.is_none() && swap_format(desc.Format).is_none())
            .then(|| crate::compose::view(&desc))
            .flatten();
        // The scene's own format, with or without the interface over it: an
        // 8-bit back buffer under a 10-bit or float scene bands its gradients.
        // A scene the swap chain cannot take as it is (R9G9B9E5) still composes,
        // into half floats.
        let format = swap_format(desc.Format)
            .or((planes.is_some() || single.is_some()).then_some(DXGI_FORMAT_R16G16B16A16_FLOAT));
        let Some(format) = format else {
            tracing::warn!(format = desc.Format.0, "cannot present this format");
            return None;
        };
        let (width, height) = (desc.Width as u32, desc.Height);
        let mut presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let Presentation { presenter, retry } = &mut *presentation;
        if presenter.is_none() {
            *presenter = match retry.attempt(Instant::now(), || self.presenter(width, height, format))? {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, width, height, format = format.0, "no swap chain");
                    return None;
                }
            };
        }
        let state_u32 = state;
        let p = presenter.as_mut()?;
        if planes.is_some() && p.composer.as_ref().is_none_or(|c| c.format() != format) {
            match crate::compose::Composer::new(self, format).map_err(|e| e.to_string()) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made; showing base plane only");
                    // The mutex goes back first: the fallback present locks it again.
                    drop(presentation);
                    return self.present_planes(texture, state_u32, None, frame, video);
                }
            }
        }
        if (p.width, p.height, p.format) != (width, height, format) {
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::streamline::resizing();
            crate::streamline::fsr::resizing();
            let resized = retry.attempt(Instant::now(), || {
                // SAFETY: no back buffer is held; every submission was waited for.
                unsafe {
                    p.swap_chain
                        .ResizeBuffers(BUFFERS, width, height, format, chain_flags(p.tearing))
                }
            })?;
            match resized {
                Ok(()) => {
                    if p.format != format {
                        p.composer = None;
                    }
                    (p.width, p.height, p.format) = (width, height, format);
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        frame,
                        "the swap chain's buffers were made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain not resized");
                    return None;
                }
            }
        }
        if planes.is_some() && p.composer.is_none() {
            match crate::compose::Composer::new(self, format) {
                Ok(c) => p.composer = Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "two-plane composer not made after resize; showing base plane only");
                    // The mutex goes back first: the fallback present locks it again.
                    drop(presentation);
                    return self.present_planes(texture, state_u32, None, frame, video);
                }
            }
        }
        if single.is_some() && p.single.is_none() {
            match crate::compose::Composer::single(self, format) {
                Ok(c) => p.single = Some(c),
                // The plane cannot be copied into this swap chain.
                Err(e) => {
                    tracing::warn!(error = %e, format = desc.Format.0, "cannot present this format without the compositor");
                    return None;
                }
            }
        }
        READY_PRESENT[0].store(p.width, Ordering::Release);
        READY_PRESENT[1].store(p.height, Ordering::Release);
        READY_PRESENT[2].store(p.format.0 as u32, Ordering::Release);
        let composer_bits = u32::from(p.composer.is_some()) | (u32::from(p.single.is_some()) << 1);
        READY_PRESENT[3].store(composer_bits, Ordering::Release);
        let state = D3D12_RESOURCE_STATES(state_u32 as i32);
        // SAFETY: our swap chain, list and live source texture(s).
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`late_free_present`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            #[cfg(feature = "diagnostics")]
            let read_now = (crate::capture::wanted(frame) && !crate::capture::ahead()) || crate::capture::listed(frame);
            #[cfg(not(feature = "diagnostics"))]
            let read_now = false;
            #[cfg(test)]
            let read_now = read_now || present_seen::wanted();
            // A screenshot the title asked for (`crate::screenshot`) is read
            // back at once too.
            let shot = crate::screenshot::take();
            let read_now = read_now || shot.is_some();
            let slot = if late_free_present() && !read_now {
                let finished = FINISHED.load(Ordering::Acquire);
                p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0));
                    Some(p.ahead.len() - 1)
                })
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            copy.keep(texture);
            #[cfg(feature = "diagnostics")]
            let wbi_tok = copy.wbi_begin(|| {
                format!("present_copy frame={frame} planes={}", planes.is_some())
            });
            let list = &copy.list;
            let composed = if let Some((base_fmt, over)) = planes {
                if let Some((over, ..)) = over {
                    copy.keep(over);
                }
                if let Some(composer) = p.composer.as_mut() {
                    let mut pre = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    if let Some((over, over_state, _)) = over
                        && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    {
                        pre.push(transition(over, over_state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                    crate::barstat::rb(list, &pre);
                    let compose_slot = slot.map_or(0, |i| i + 1);
                    if let Err(err) = composer.record(
                        self,
                        compose_slot,
                        list,
                        (texture, base_fmt, placement[0]),
                        over.map(|(over, _, over_fmt)| (over, over_fmt, placement[1])),
                        &back,
                        (width, height),
                    ) {
                        #[cfg(feature = "diagnostics")]
                        copy.wbi_end(wbi_tok);
                        copy.close();
                        drop(back);
                        // The mutex goes back first: the fallback present locks it again.
                        drop(presentation);
                        tracing::warn!(%err, "could not record display composite; presenting the base plane");
                        return self.present_planes(texture, state_u32, None, frame, video);
                    }
                    // Once for two planes, once for one plane placed.
                    static ONCE: [std::sync::atomic::AtomicBool; 2] = [const { std::sync::atomic::AtomicBool::new(false) }; 2];
                    if !ONCE[usize::from(over.is_none())].swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            frame,
                            width,
                            height,
                            base_format = base_fmt.0,
                            overlay_format = over.map(|(_, _, f)| f.0),
                            ?placement,
                            "display output: compositing the planes (an overlay, or part of a plane or a place on the screen)"
                        );
                    }
                    let mut post = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                    }
                    if let Some((over, over_state, _)) = over
                        && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    {
                        post.push(transition(over, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, over_state));
                    }
                    post.push(transition(
                        &back,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ));
                    crate::barstat::rb(list, &post);
                    true
                } else {
                    false
                }
            } else if let (Some(view), Some(composer)) = (single, p.single.as_mut()) {
                let mut pre = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                }
                pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                list.ResourceBarrier(&pre);
                if let Err(err) = composer.record(
                    self,
                    slot.map_or(0, |i| i + 1),
                    list,
                    (texture, view, crate::compose::Placement::WHOLE),
                    None,
                    &back,
                    (width, height),
                ) {
                    #[cfg(feature = "diagnostics")]
                    copy.wbi_end(wbi_tok);
                    copy.close();
                    tracing::warn!(%err, format = desc.Format.0, "could not record the single-plane draw; frame not shown");
                    return None;
                }
                let mut post = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                }
                post.push(transition(&back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST));
                list.ResourceBarrier(&post);
                true
            } else {
                false
            };
            if !composed {
                let mut pre = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
                }
                pre.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                crate::barstat::rb(list, &pre);
                list.CopyResource(&back, texture);
            }
            // (`read_now`: asked once per frame; a `now` file landing between two asks
            // must not send a read-back of a list that was sent ahead.)
            #[cfg(feature = "diagnostics")]
            let capture = read_now
                .then(|| {
                    if composed {
                        crate::barstat::rb(list, &[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        let res = crate::capture::read_back(&self.device, list, &back);
                        crate::barstat::rb(list, &[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        )]);
                        res
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            // What is shown: the composed back buffer, or the texture just
            // copied into it whole.
            let shot = shot.and_then(|path| {
                let read = if composed {
                    list.ResourceBarrier(&[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    let read = crate::screenshot::read_back(&self.device, list, &back, 0);
                    list.ResourceBarrier(&[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    read
                } else {
                    crate::screenshot::read_back(&self.device, list, texture, 0)
                };
                if read.is_none() {
                    tracing::warn!("screenshot not taken: no read-back buffer");
                }
                read.map(|(buffer, footprint)| (path, buffer, footprint))
            });
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() || composed {
                None
            } else {
                crate::capture::probe(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            let watched = if composed {
                if crate::popwatch::on() {
                    crate::barstat::rb(list, &[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    let taken = crate::popwatch::take(&self.device, list, &back);
                    crate::barstat::rb(list, &[transition(
                        &back,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )]);
                    taken
                } else {
                    None
                }
            } else {
                crate::popwatch::take(&self.device, list, texture)
            };
            #[cfg(test)]
            present_seen::read(&self.device, list, &back);
            p.hud.draw(self, copy, &back, (width, height), format);
            let gpu_rec = p.recorder.record_frame(&self.device, list, &back, (width, height), format);
            #[cfg(not(feature = "diagnostics"))]
            let _ = frame;
            if composed {
                crate::barstat::rb(list, &[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            } else {
                let mut post = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                ));
                crate::barstat::rb(list, &post);
            }
            // Sampled-slot bitmask readback + GPU clear (once every SWEEP_EVERY frames).
            let sampled_copied = crate::sampled::on_present(self, list, frame);
            // FSR 3 frame generation: this frame's prepare dispatch, last in
            // the list before the Present (its own descriptor heaps). `video`
            // is the class decided at this title present, not one sampled
            // again here or by the async present worker.
            crate::streamline::fsr::before_present(
                &self.device,
                &p.swap_chain,
                list,
                [width, height],
                format,
                (texture, state_u32),
                composed && overlay.is_some(),
                video,
            );
            #[cfg(feature = "diagnostics")]
            copy.wbi_end(wbi_tok);
            copy.close();
            let flown = match slot {
                Some(i) => {
                    let flown = self.execute_own_direct(copy);
                    p.ahead[i].1 = flown;
                    flown
                }
                None => {
                    self.execute(&[copy]);
                    0
                }
            };
            if let Some(pending) = gpu_rec {
                p.recorder.submitted(pending, flown);
            }
            if sampled_copied {
                crate::sampled::sent(flown, frame);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(taken) = watched {
                crate::popwatch::sent(taken, flown, frame);
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = flown;
            // The list was run and waited for (`read_now`): the rows are there.
            if let Some((path, buffer, footprint)) = shot {
                crate::screenshot::save(path, &buffer, &footprint);
            }
            #[cfg(feature = "diagnostics")]
            if let Some((buffer, footprint)) = capture {
                if slot.is_some() {
                    crate::capture::save_after(frame, buffer, footprint, flown);
                } else {
                    crate::capture::save_read_back(frame, &buffer, &footprint);
                }
            }
            #[cfg(feature = "diagnostics")]
            crate::replay::record::present(texture, state);
            let mut showing = crate::timeline::span("the host's Present");
            // Frame generation: the frame's markers, constants and tags.
            let presenting = crate::streamline::present_begins(
                frame,
                crate::streamline::Planes {
                    base: (texture, state_u32),
                    overlay: overlay.filter(|_| composed),
                    size: [width, height],
                },
                video,
            );
            let called = crate::streamline::present_called(&presenting);
            #[cfg(feature = "diagnostics")]
            wbi::check_sync_point(&self.device, &self.queue, "before_present", None);
            let shown = p.swap_chain.Present(0, if p.presents_tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) });
            #[cfg(feature = "diagnostics")]
            wbi::check_sync_point(&self.device, &self.queue, "after_present", None);
            let mut retry = None;
            if shown.is_err() && p.presents_tearing {
                // A white window on an RTX 5070 at 1440p (2026-11-28): presents that may tear
                // were not shown. The rest of the run presents at the next refresh.
                tracing::warn!(code = %shown, frame, "a present shown at once was refused; presenting at the next refresh for the rest of the run");
                p.presents_tearing = false;
                retry = Some(p.swap_chain.Present(0, DXGI_PRESENT(0)).0);
            } else if shown.is_err() && !p.present_refused {
                p.present_refused = true;
                tracing::warn!(code = %shown, frame, "a present was refused (logged once)");
            }
            crate::streamline::present_returned(called);
            crate::streamline::present_ends(presenting);
            crate::streamline::fsr::presented(&p.swap_chain, frame);
            showing.next("the frame meter");
            p.hud.frame(p.meter.line_due());
            p.meter.frame(p.hwnd, shown.0, retry);
            showing.end();
            #[cfg(feature = "diagnostics")]
            let black = probe.is_some_and(|b| crate::capture::black(&b));
            crate::sampled::wake_pending();
            #[cfg(feature = "diagnostics")]
            return Some(black);
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    /// Lets the swap chain and what presents with it go, once everything
    /// sent has run (`victory upscaler-check`: before Streamline is shut
    /// down; nothing presents afterwards).
    pub(crate) fn drop_presenter(&self) {
        settle_now(WHY_SYNC);
        *self.presenter.lock().unwrap_or_else(|e| e.into_inner()) = Presentation::default();
    }

    /// DXGI's own present counters for the live swap chain (`victory
    /// upscaler-check --validate-framegen`): `GetLastPresentCount`, and
    /// `GetFrameStatistics`' present and refresh counts when DXGI has them.
    /// Through Streamline's proxy these are the native swap chain's, so they
    /// include presents frame generation made, unlike the SDK's own count.
    pub(crate) fn present_counts(&self) -> Option<(u32, Option<(u32, u32)>)> {
        let presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let p = presentation.presenter.as_ref()?;
        // SAFETY: plain queries on our live swap chain.
        unsafe {
            let last = p.swap_chain.GetLastPresentCount().ok()?;
            let mut stats = DXGI_FRAME_STATISTICS::default();
            let frame = p.swap_chain.GetFrameStatistics(&mut stats).ok().map(|()| (stats.PresentCount, stats.PresentRefreshCount));
            Some((last, frame))
        }
    }

    /// Whether the window we present to is the foreground window. DLSS
    /// Frame Generation makes no frames while it is not ("DLSS-G disabled:
    /// window not focused" in Streamline's log), with status 0.
    pub(crate) fn present_window_focused(&self) -> Option<bool> {
        let presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let hwnd = presentation.presenter.as_ref()?.hwnd;
        // SAFETY: a plain query.
        Some(unsafe { GetForegroundWindow() } == hwnd)
    }

    /// The foreground window's process id and class, and ours, for the FG
    /// probe's report of where focus went.
    pub(crate) fn foreground_owner(&self) -> String {
        let ours = self.presenter.lock().unwrap_or_else(|e| e.into_inner()).presenter.as_ref().map(|p| p.hwnd);
        // SAFETY: plain queries; the buffer outlives the call.
        unsafe {
            let front = GetForegroundWindow();
            let mut pid = 0;
            GetWindowThreadProcessId(front, Some(&mut pid));
            let mut class = [0u16; 128];
            let n = GetClassNameW(front, &mut class).max(0) as usize;
            format!(
                "foreground={front:?} pid={pid} class={} ours={ours:?} our_pid={}",
                String::from_utf16_lossy(&class[..n]),
                std::process::id()
            )
        }
    }

    /// Brings the window we present to to the foreground (`victory
    /// upscaler-check --validate-framegen` only). Windows grants this only
    /// to a process allowed the foreground (started from the foreground
    /// window, or after the user's input); otherwise the taskbar button
    /// flashes and the user clicks the window. Says whether it is in front.
    pub(crate) fn focus_present_window(&self) -> Option<bool> {
        let hwnd = self.presenter.lock().unwrap_or_else(|e| e.into_inner()).presenter.as_ref()?.hwnd;
        // SAFETY: plain calls on our own live window.
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
            Some(GetForegroundWindow() == hwnd)
        }
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let tearing = tearing(&factory);
            tracing::info!(tearing, "swap chain: frames shown as soon as presented (VICTORY_TEARING=0: at the next refresh)");
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: BUFFERS,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: chain_flags(tearing).0 as u32,
                ..Default::default()
            };
            // FSR 3 frame generation (where DLSS Frame Generation does not
            // run): FidelityFX's frame interpolation swap chain.
            let fsr = crate::streamline::fsr::swap_chain(&factory, &self.device, &self.queue, hwnd, &desc);
            // With frame generation, through Streamline's factory proxy and
            // on its queue proxy: the swap chain is its proxy.
            let proxied = if fsr.is_some() { None } else { crate::streamline::swap_chain_factory(&factory) }.map(|(proxy, queue)| {
                proxy
                    .CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)
                    .and_then(|s| s.cast::<IDXGISwapChain3>())
            });
            let swap_chain = if let Some(swap_chain) = fsr { swap_chain } else { match proxied {
                Some(Ok(swap_chain)) => {
                    crate::streamline::swap_chain_made(true, None);
                    swap_chain
                }
                Some(Err(e)) => {
                    crate::streamline::swap_chain_made(false, Some(&e));
                    factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?
                }
                // (`VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame
                // generation: Streamline's proxy of it, for its present hook.)
                None => crate::streamline::present_hooked(
                    factory.CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?.cast::<IDXGISwapChain3>()?,
                ),
            } };
            no_alt_enter(&swap_chain, hwnd);
            let copy = self.new_list()?;
            copy.close();
            tracing::info!(width, height, format = format.0, "presenting to a window");
            self.log_video_memory("right after the swap chain is made");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                format,
                copy,
                ahead: Vec::new(),
                hwnd,
                meter: Meter::new(),
                composer: None,
                single: None,
                hud: hud::Hud::new(),
                recorder: recorder::GpuRecorder::new(&self.fence),
                tearing,
                presents_tearing: tearing,
                present_refused: false,
            })
        }
    }
}

/// The system's own Alt+Enter (a switch to exclusive full screen) is not
/// taken for `hwnd`, whichever way its swap chain was made: it hangs the
/// FidelityFX frame interpolation swap chain, and Streamline wants frame
/// generation off across a windowed/full-screen change (guide, 12.0). Our
/// window procedure turns Alt+Enter into borderless full screen instead.
/// `MakeWindowAssociation` goes to the factory that made the swap chain
/// (its parent), after the swap chain exists.
fn no_alt_enter(swap_chain: &IDXGISwapChain3, hwnd: HWND) {
    // SAFETY: the live swap chain's own parent factory.
    unsafe {
        match swap_chain.GetParent::<IDXGIFactory1>() {
            Ok(parent) => {
                if let Err(e) = parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) {
                    tracing::warn!(error = %e, "MakeWindowAssociation(NO_ALT_ENTER) failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "swap chain has no parent factory; Alt+Enter not taken from DXGI"),
        }
    }
}

/// The property our hook of the title's window procedure puts on the
/// windows the title makes (`TITLE_PROC` in `victory_hle::modules::lifecycle`).
const TITLE_HOOK: PCWSTR = w!("victory.wndproc");

/// A visible top-level window of this process, as [`title_window`] finds it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Candidate {
    hwnd: usize,
    /// Carries [`TITLE_HOOK`]: a window the title made.
    hooked: bool,
    /// Its client area is not empty.
    sized: bool,
}

/// Which of `candidates` (in z-order, topmost first) is the title's: the
/// one our hook marked, else the first with a client area. Pure, for testing.
fn pick_title_window(candidates: &[Candidate]) -> Option<usize> {
    candidates
        .iter()
        .find(|c| c.hooked)
        .or_else(|| candidates.iter().find(|c| c.sized))
        .map(|c| c.hwnd)
}

/// A visible top-level window of this process: the one the title made, if
/// it made one. Not simply the first visible one: started under a
/// pseudoconsole (from Windows Terminal, or by a process that has one), this
/// process also owns a visible `PseudoConsoleWindow` of 0x0 pixels. When
/// that one was above the title's window in z-order, the swap chain was made
/// for it, and the title's window stayed white with no frame ever shown.
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                let mut area = RECT::default();
                let sized = GetClientRect(hwnd, &mut area).is_ok() && area.right > area.left && area.bottom > area.top;
                let hooked = !GetPropW(hwnd, TITLE_HOOK).0.is_null();
                (*(found.0 as *mut Vec<Candidate>)).push(Candidate { hwnd: hwnd.0 as usize, hooked, sized });
            }
        }
        true.into()
    }
    let mut found: Vec<Candidate> = Vec::new();
    // SAFETY: the callback only adds to `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    let picked = pick_title_window(&found);
    if !found.iter().any(|c| c.hooked) {
        tracing::info!(
            windows = found.len(),
            "no window of the title's among ours: presenting to the first with a client area, if any"
        );
    }
    picked.map(|hwnd| HWND(hwnd as *mut _))
}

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

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card).
    /// How long between sweeps made behind flights ([`late_free_present`]).
    /// Each settles everything in the air first, and that frame took 36 to
    /// 82 ms instead of ~31 on an RTX 5070 Ti: at every 1.5 s, the 0.7
    /// frames a second over 50 ms that made the prison stutter; without
    /// sweeps, none. So while memory is not pressed they come every
    /// `VICTORY_SWEEP_EVERY_MS` (15,000 by default; 1,500 as before), and
    /// every 1.5 s while it is: the PC's memory under the residency
    /// thresholds ([`crate::residency::pressured`]) or the card's use (less
    /// the texture pool's free part) at the line textures are made up to
    /// ([`crate::resource::room_line`]): textures are held back for room
    /// then, and the sweep is what lets idle ones go (at 97% of the budget
    /// instead, ~150,000 slots were held back a 5 s line for a minute of the
    /// cutscene). Looked at twice a second.
    fn sweep_every_ms(&self) -> u64 {
        const PRESSED_MS: u64 = 1500;
        static EVERY: OnceLock<u64> = OnceLock::new();
        let every = *EVERY.get_or_init(|| {
            std::env::var("VICTORY_SWEEP_EVERY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(15_000)
        });
        if every <= PRESSED_MS {
            return every;
        }
        static LOOKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static PRESSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
        let now = now_ms();
        if now >= LOOKED.load(Ordering::Relaxed) + 500 {
            LOOKED.store(now, Ordering::Relaxed);
            crate::residency::refresh();
            // The card past the line textures are made up to: textures are
            // held back for room, and it is the sweep that lets idle ones go.
            // Asked as the texture pass asks it (`crate::resource::room`,
            // with what is kept for render targets and buffer copies).
            let card = !crate::resource::room(self.video_memory());
            let pressed = crate::residency::pressured() || card;
            if PRESSED.swap(pressed, Ordering::Relaxed) != pressed {
                tracing::info!(pressed, every_ms = if pressed { PRESSED_MS } else { every }, "sweeps behind flights");
            }
        }
        if PRESSED.load(Ordering::Relaxed) { PRESSED_MS } else { every }
    }

    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        // The card's budget moved by 256 MB or more since the last look:
        // said at once, with what was in use at the last look, so the log
        // has the moment. (It fell from 11,242 MB to some 10,300 MB with
        // the first world frame in runs 179 to 185, and the memory line,
        // seconds later, was the first to show it. We reserve nothing
        // and make the swap chain once, at the start.)
        static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
        if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
            tracing::info!(
                "the system changed the budget of the card's memory from {} MB to {} MB (frame {}); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
                last[0] >> 20,
                own.Budget >> 20,
                crate::frame::current(),
                last[1] >> 20,
                last[2] >> 20
            );
            self.log_video_memory("right after that change");
        }
        // (`VICTORY_VRAM_BUDGET_MB`: no more than that is taken as the budget)
        let budget = vram_budget_cap().map_or(own.Budget, |cap| own.Budget.min(cap));
        Some([budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage])
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
            [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
        };
        Some([all(&own), all(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        tracing::info!(
            "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved (the layer reserves none)",
            when,
            own[0] >> 20,
            own[1] >> 20,
            own[2] >> 20,
            own[3] >> 20,
            shared[0] >> 20,
            shared[1] >> 20,
            shared[2] >> 20,
            shared[3] >> 20
        );
    }

    /// A buffer to fetch `total` bytes into: the usual size (16 MiB steps)
    /// while the PC has room, smaller ones when host memory pressure
    /// is on or the system turns it down, and one more try of the
    /// least after a moment (the card retires what it holds meanwhile).
    /// `None` only when not even the least fits: the caller skips the fetch
    /// (`crate::fetchmem::skipped`). The buffer, its mapping and its size.
    fn fetch_buffer(&self, total: u64) -> Option<(ID3D12Resource, usize, u64)> {
        crate::fetchmem::buffer(
            total,
            crate::residency::pressured(),
            |size| self.shared_buffer(size),
            || std::thread::sleep(std::time::Duration::from_millis(5)),
        )
        .map(|((buffer, data), size)| (buffer, data as usize, size))
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // (one made ahead, if it is of that size and one is in store: `crate::ahead`)
        if size == crate::ahead::SIZE
            && let Some(made) = crate::ahead::shared()
        {
            return Some(made);
        }
        self.shared_buffer_now(size)
    }

    /// [`Host::shared_buffer`], made now.
    pub(crate) fn shared_buffer_now(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // (cut from a block, if it is small enough: `crate::pool::cpu_buffer`)
        if let Some(cut) = crate::pool::cpu_buffer(&self.device, crate::pool::CpuBuffer::Shared, size) {
            return Some(cut);
        }
        self.shared_buffer_own(size)
    }

    /// [`Host::shared_buffer_now`] as an allocation of its own.
    pub(crate) fn shared_buffer_own(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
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
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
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
                    buffer_mapped(&self.device)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a shared buffer".into());
        }
        match made {
            Ok(()) => {
                let b = buffer?;
                crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, &b);
                Some((b, data.cast()))
            }
            Err(e) => {
                #[cfg(feature = "diagnostics")]
                wbi::probe_detail(&self.device, "create_shared_err", || format!("size={size} err={e}"));
                tracing::warn!(error = %e, size, "no shared buffer");
                None
            }
        }
    }

    /// Whether buffers can lie in the card's memory and be mapped by the CPU
    /// (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, and a system and driver
    /// that offer it); logged once.
    pub(crate) fn mapped_card_memory(&self) -> bool {
        static THERE: OnceLock<bool> = OnceLock::new();
        *THERE.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS16,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.GPUUploadHeapSupported.as_bool();
            tracing::info!(supported, "card memory the CPU maps");
            supported
        })
    }

    /// A buffer in the card's own memory that the CPU maps, shaders read and
    /// (with `written`) may write. The CPU should only write it: a read of the
    /// mapping crosses the bus a few bytes at a time.
    pub(crate) fn mapped_card_buffer(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
        if !self.mapped_card_memory() {
            return None;
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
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
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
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
                    buffer_mapped(&self.device)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a mapped card buffer".into());
        }
        match made {
            Ok(()) => {
                let b = buffer?;
                crate::residency::set_resource(&self.device, &b, crate::residency::Priority::Elevated);
                crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, &b);
                Some((b, data.cast()))
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// Like [`Self::mapped_card_buffer`], using `D3D12_HEAP_FLAG_NONE` directly
    /// without `CREATE_NOT_RESIDENT` + `MakeResident` + Copy-queue `mapped()`
    /// round-trips — for pooled `VICTORY_SEND_BAR=1` submission send buffers
    /// that are immediately populated and consumed on the Direct queue.
    pub(crate) fn mapped_card_buffer_local(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
        if !self.mapped_card_memory() {
            return None;
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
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
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and persistent mapping of a GPU_UPLOAD buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a mapped card buffer (local)".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, size, "no local buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// A `D3D12_HEAP_TYPE_GPU_UPLOAD` buffer heap in CPU-visible VRAM for
    /// suballocating loose window buffers via [`Self::placed_mapped_card_buffer`],
    /// avoiding per-window `CreateCommittedResource` WDDM stalls on `victory-list`
    /// workers.
    pub(crate) fn mapped_card_heap(&self, size: u64) -> Option<ID3D12Heap> {
        if !self.mapped_card_memory() {
            return None;
        }
        let align = u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: size.max(align).next_multiple_of(align),
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
                ..Default::default()
            },
            Alignment: align,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | buffer_not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain heap creation in CPU-visible VRAM (`D3D12_HEAP_TYPE_GPU_UPLOAD`).
        let made = unsafe {
            self.device.CreateHeap(&desc, &mut heap).and_then(|()| {
                let h = heap.as_ref().ok_or_else(windows::core::Error::empty)?;
                buffer_resident(&self.device, h)?;
                buffer_mapped(&self.device)
            })
        };
        match made {
            Ok(()) => {
                if let Some(h) = &heap {
                    crate::residency::set_heap(&self.device, h, crate::residency::Priority::Critical);
                    crate::hostmem::heap(crate::hostmem::Pool::Copies, h);
                }
                heap
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no GPU_UPLOAD heap in card memory");
                None
            }
        }
    }

    /// Places a persistently mapped buffer at `offset` (64 KiB aligned) inside
    /// an already-resident `D3D12_HEAP_TYPE_GPU_UPLOAD` heap from
    /// [`Self::mapped_card_heap`].
    pub(crate) fn placed_mapped_card_buffer(
        &self,
        heap: &ID3D12Heap,
        offset: u64,
        size: u64,
        written: bool,
    ) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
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
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: `heap` is a live resident `GPU_UPLOAD` buffer heap, `offset` is
        // 64 KiB aligned, `[offset, offset + size)` fits in `heap`, and the
        // persistent mapping stays valid while `buffer` and `heap` live.
        let made = unsafe {
            self.device
                .CreatePlacedResource(
                    heap,
                    offset,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a placed mapped card buffer".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, offset, size, "no placed buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// Non-blocking check whether the main direct-queue fence has reached `value`.
    pub(crate) fn fence_reached(&self, value: u64) -> bool {
        if value == 0 {
            return true;
        }
        // SAFETY: `self.fence` lives as long as `Host`.
        let completed = unsafe { self.fence.GetCompletedValue() };
        completed != u64::MAX && completed >= value
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state.
    pub(crate) fn uav_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        // (one made ahead, if title buffers already want card copies and one is in store)
        if size == crate::ahead::SIZE
            && let Some(made) = crate::ahead::card_if_ready()
        {
            return Some(made);
        }
        self.uav_buffer_now(size)
    }

    /// [`Host::uav_buffer`], made now.
    pub(crate) fn uav_buffer_now(&self, size: u64) -> Option<ID3D12Resource> {
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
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
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "an unordered access buffer".into());
        }
        let made = made.and_then(|()| match &buffer {
            Some(b) if wait_resident_buffers() => resident_soon(&self.device, b, true),
            _ => buffer_mapped(&self.device),
        });
        match made {
            Ok(()) => {
                if let Some(b) = &buffer {
                    crate::residency::set_resource(&self.device, b, crate::residency::Priority::Elevated);
                    crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, b);
                }
                buffer
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no unordered-access buffer");
                None
            }
        }
    }

    /// Device-local unordered-access buffer for scratch/hash use that does NOT
    /// need CPU-zeroed semantics and skips [`buffer_mapped`] copy-queue stalls.
    /// Sub-allocates from [`crate::pool::local_uav_buffer`] for buffers `<= 4 MiB`
    /// so small scratch/hash allocations pack densely into 16 MiB default heaps.
    pub(crate) fn uav_buffer_local(&self, size: u64) -> Option<ID3D12Resource> {
        if let Some(placed) = crate::pool::local_uav_buffer(&self.device, size) {
            return Some(placed);
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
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
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "a local unordered access buffer".into());
        }
        let made = made.and_then(|()| match &buffer {
            Some(b) if wait_resident_buffers() => resident_soon(&self.device, b, true),
            _ => Ok(()),
        });
        match made {
            Ok(()) => {
                if let Some(b) = &buffer {
                    crate::residency::set_resource(&self.device, b, crate::residency::Priority::Elevated);
                    crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, b);
                }
                buffer
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no local unordered-access buffer");
                None
            }
        }
    }

    /// Whether the D3D12 runtime and driver support Enhanced Barriers
    /// (`VICTORY_ENHANCED_BARRIERS=0` disables for A/B testing).
    pub(crate) fn enhanced_barriers(&self) -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            if std::env::var_os("VICTORY_ENHANCED_BARRIERS").is_some_and(|v| v == "0") {
                return false;
            }
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: a feature structure of its size.
            let known = unsafe {
                self.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut o).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
                )
            };
            let ok = known.is_ok() && o.EnhancedBarriersSupported.as_bool();
            tracing::info!(enhanced_barriers = ok, "D3D12 enhanced barriers");
            ok
        })
    }
}

/// Trims cached spare local scratch UAV buffers (`UAV_SPARE`) down to `cap`
/// bytes so `pool::LOCAL_UAVS` can reclaim whole 16 MiB default heaps under
/// memory pressure.
pub(crate) fn trim_spare_local_uavs_to(cap: u64) {
    uav_pool::trim_uav_spare_to(cap);
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (diagnostics, with
/// `VICTORY_D3D12_DRED`).
fn last_notes(runs: &[&HostList]) -> String {
    #[cfg(feature = "diagnostics")]
    {
        let mut text = String::new();
        for (i, r) in runs.iter().enumerate() {
            let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
            for (n, _) in notes.iter().rev().take(6).rev() {
                text.push_str(&format!("; list {i} of {}, of its {}: {n}", runs.len(), notes.len()));
            }
        }
        text
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
        String::new()
    }
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads (diagnostics).
#[cfg(feature = "diagnostics")]
fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`: diagnostics builds with
/// device-removed data on).
/// For a list that stopped at command `done`: what the indirect executions
/// there ran, from the one before it to the next barrier (four at most), and
/// what the heap slots their user data names hold now.
#[cfg(feature = "diagnostics")]
fn indirects_around(history: &[D3D12_AUTO_BREADCRUMB_OP], done: usize, all: &indirects::Shared) -> String {
    let indirect = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT;
    let all = all.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut shown = 0;
    let mesh = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_DISPATCHMESH;
    for (at, op) in history.iter().enumerate().skip(done.saturating_sub(1)) {
        if shown == 4 || (at > done && *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER) {
            break;
        }
        if !indirect(op) && !mesh(op) {
            continue;
        }
        shown += 1;
        let direct = mesh(op);
        let nth = if direct { indirects::before(history, at, mesh) } else { indirects::before(history, at, indirect) };
        let Some((what, words)) = all.nth(nth, direct) else {
            continue;
        };
        text.push_str(&format!("; command {at} ran {what}"));
        for (word, slot, what) in crate::descriptor::host::describe_slots(words) {
            text.push_str(&format!(", word {word} slot {slot}: {what}"));
        }
    }
    text
}

fn in_flight(history: &[D3D12_AUTO_BREADCRUMB_OP], markers: &[(u32, String)], done: usize) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done].iter().rposition(barrier).map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th (run 41).
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

struct DefragCounter {
    gpu: ID3D12Resource,
    upload: ID3D12Resource,
    readback: ID3D12Resource,
    va: u64,
    /// The zeroing copy has been recorded on some list.
    armed: bool,
}

static DEFRAG_COUNTER: Mutex<Option<DefragCounter>> = Mutex::new(None);

fn defrag_buffer(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a 16-byte buffer. The caller keeps it.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 16,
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
            &mut made,
        )?;
    }
    made.ok_or_else(windows::core::Error::empty)
}

/// 人脸重定位会合计数的 GPU 缓冲区；第一次绑定前先在当前列表里清零。
/// The face-relocation counter buffer. The first list to bind it copies zeros
/// in before the dispatch, on that same list.
pub(crate) fn bind_defrag_counter(list: &ID3D12GraphicsCommandList) -> Option<u64> {
    let host = host()?;
    let mut slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let gpu = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .ok()?;
        let upload = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )
        .ok()?;
        let readback = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .ok()?;
        // SAFETY: the upload mapping covers the 16 bytes just created.
        unsafe {
            let mut data = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut data)).ok()?;
            std::ptr::write_bytes(data, 0, 16);
            upload.Unmap(0, None);
        }
        let va = unsafe { gpu.GetGPUVirtualAddress() };
        *slot = Some(DefragCounter { gpu, upload, readback, va, armed: false });
    }
    let counter = slot.as_mut()?;
    if !counter.armed {
        // SAFETY: the list is open and records this before the dispatch that adds.
        unsafe {
            list.CopyBufferRegion(&counter.gpu, 0, &counter.upload, 0, 16);
            crate::barstat::rb(list, &[transition(
                &counter.gpu,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
        counter.armed = true;
    }
    Some(counter.va)
}

/// Reads the face-relocation counters after the queue has finished what it
/// already submitted, and logs them with the host's dispatch counts.
pub fn log_defrag_counters() {
    let (dispatches, groups, indirect) = crate::draw::defrag_counts();
    let sites = victory_shader::emit::defrag_meet_sites();
    let (lds_reads, lds_writes) = victory_shader::emit::defrag_lds_sites();
    let Some(host) = host() else {
        tracing::info!(
            dispatches,
            groups,
            indirect,
            sites,
            lds_reads,
            lds_writes,
            "CS_DefragHeap_ComputeRelocations counters, no device to read the waits"
        );
        return;
    };
    let read = host.read_defrag_counters();
    let (meetings, polls, atomics) = read.unwrap_or((0, 0, 0));
    let per_group = if groups == 0 { 0.0 } else { meetings as f64 / groups as f64 };
    let per_meet = if meetings == 0 { 0.0 } else { polls as f64 / meetings as f64 };
    tracing::info!(
        dispatches,
        groups,
        indirect,
        sites,
        lds_reads,
        lds_writes,
        meetings,
        wait_iterations = polls,
        wait_atomics = atomics,
        meetings_per_group = format!("{per_group:.2}"),
        iterations_per_meeting = format!("{per_meet:.2}"),
        "CS_DefragHeap_ComputeRelocations counters"
    );
}

impl Host {
    fn read_defrag_counters(&self) -> Option<(u64, u64, u64)> {
        let slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        let counter = slot.as_ref()?;
        if !counter.armed {
            return Some((0, 0, 0));
        }
        // SAFETY: objects this process owns. The fence waits for the copy.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .ok()?;
            let list: ID3D12GraphicsCommandList = self
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .ok()?;
            crate::barstat::rb(&list, &[transition(
                &counter.gpu,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&counter.readback, 0, &counter.gpu, 0, 16);
            list.Close().ok()?;
            self.queue.ExecuteCommandLists(&[Some(list.cast().ok()?)]);
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            self.queue.Signal(&fence, 1).ok()?;
            if fence.GetCompletedValue() < 1 {
                let event = CreateEventW(None, false, false, None).ok()?;
                fence.SetEventOnCompletion(1, event).ok()?;
                WaitForSingleObject(event, INFINITE);
            }
            let mut data = std::ptr::null_mut();
            counter.readback.Map(0, None, Some(&mut data)).ok()?;
            let words = std::slice::from_raw_parts(data as *const u32, 4);
            let out = (u64::from(words[0]), u64::from(words[1]), u64::from(words[2]));
            counter.readback.Unmap(0, None);
            Some(out)
        }
    }
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Every translated shader indexes the descriptor heaps directly (Shader
/// Model 6.6). Windows 10's own Direct3D 12 refuses those root signature
/// flags ("Unsupported bit-flag set (root signature flags c00)"): no pipeline
/// could be made, and the title failed a few seconds later with nothing said
/// of why (RTX 2080 Ti and RTX 2070 reports, Windows 10, 2026-11-27). Said
/// plainly here, and the process ends.
fn require_direct_heaps(device: &ID3D12Device) {
    let mut model = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL_6_6 };
    // SAFETY: the feature query writes the structure of the given size.
    let asked = unsafe {
        device.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, (&raw mut model).cast(), size_of_val(&model) as u32)
    };
    let model_ok = asked.is_ok() && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
    let root_ok = root_with_direct_heaps(device);
    if model_ok && root_ok {
        return;
    }
    let text = format!(
        "Error: this PC's Direct3D 12 cannot run the translated shaders: they need Shader Model 6.6 with directly indexed descriptor heaps (highest shader model here {:#x}; such a root signature was {}). Windows 10's built-in Direct3D 12 does not have it, Windows 11 does; a current graphics driver is needed too.",
        model.HighestShaderModel.0,
        if root_ok { "made" } else { "refused" }
    );
    tracing::error!("{text}");
    println!("{text}");
    std::process::exit(3);
}

fn root_with_direct_heaps(device: &ID3D12Device) -> bool {
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                ..Default::default()
            },
        },
    };
    // SAFETY: the description lives through the calls; the blob is read in
    // full before it is released.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        if D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).is_err() {
            return false;
        }
        let Some(blob) = blob else { return false };
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature::<ID3D12RootSignature>(0, bytes).is_ok()
    }
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    const WM_KEYDOWN: u32 = 0x0100;
    const VK_F3: usize = 0x72;
    if message == WM_KEYDOWN && wparam.0 == VK_F3 && (lparam.0 & (1 << 30)) == 0 {
        let visible = hud::toggle_visible();
        tracing::info!(visible, "HUD visibility toggled via F3");
        return LRESULT(0);
    }
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        // `VICTORY_WINDOW_OFFSCREEN=1` (background test runs): off every
        // screen, no taskbar button, never activated, as the title's window
        // (`victory_hle`'s lifecycle module).
        let off = std::env::var_os("VICTORY_WINDOW_OFFSCREEN").is_some_and(|v| v == "1");
        let (ex, at) = if off {
            (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -32000)
        } else {
            (WINDOW_EX_STYLE(0), CW_USEDEFAULT)
        };
        CreateWindowExW(
            ex,
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            at,
            at,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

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

