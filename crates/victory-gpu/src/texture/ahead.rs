//! First uploads of textures picked by index on a copy queue of their own
//! (`VICTORY_UPLOAD_AHEAD`): read, detiled and copied by threads of ours as
//! soon as the texture pass has made them, and the slots that wait for them
//! shown when the copy has run. Recorded into the pass's list, as every other
//! upload is, the copy ran with the frame that needs it, so a slot that shows
//! its texture only after its upload ([`crate::descriptor::host::show_after`])
//! was black or grey in that frame, and in the next.
//!
//! Only a texture that no list has used is taken: made in the last second,
//! in the common state, and never asked for an upload before
//! ([`crate::resource::HostTexture::ahead`]). It stays in the common state
//! (a copy queue's copies leave it there), from which the card's shaders read
//! it as any texture.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use Ordering::Relaxed;
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Staging;
use crate::object::This;
use crate::resource::HostTexture;

mod detile_gpu;

/// [`HostTexture::ahead`]: no upload was asked for yet; one is on its way
/// here; it has run; one was recorded into a list.
pub(crate) const NONE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
pub(crate) const LISTED: u8 = 3;
/// Terminal failed/uncertain post-submit state (`P0-B11`): CopyQueue submitted
/// work whose completion could not be confirmed; neither `pending()` nor
/// `claim()` nor `listed()` will touch or overwrite this copy again.
pub(crate) const FAILED: u8 = 4;

/// Bytes of title memory on their way at most: past it uploads go into the
/// lists, as before. 192 MiB keeps 4 copy-queue workers saturated during heavy
/// marina/world-entry texture bursts without starving staging headroom.
const MOST: u64 = 192 << 20;
/// Bytes and textures of one submission at most (128 small textures pack
/// ~4.5 MiB per copy list, halving copy-queue submissions/fences during load).
const BATCH: (u64, usize) = (16 << 20, 128);

fn most_bytes() -> u64 {
    if crate::residency::small_host_ram() {
        return 32 << 20;
    }
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_AHEAD_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mb| mb >= 16)
            .map_or(MOST, |mb| mb << 20)
    })
}

fn worker_count() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_AHEAD_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(4, |n| n.clamp(1, 8))
    })
}

/// Whether it is on (`VICTORY_UPLOAD_AHEAD`; off).
pub(crate) fn on() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_UPLOAD_AHEAD") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_UPLOAD_AHEAD").is_some_and(|v| v != "0")
        } else {
            std::env::var_os("VICTORY_UPLOAD_AHEAD").is_none_or(|v| v != "0")
        }
    })
}

/// Explicit 3-state completion machine for [`Job::then`] (`P0-5`):
/// - `Pending`: copy not yet settled; callbacks queued.
/// - `Completed`: copy confirmed complete on GPU; late callbacks run immediately.
/// - `Failed`: copy failed/uncertain; late callbacks are dropped and NEVER flip
///   descriptors.
enum ThenState {
    Pending(Vec<Box<dyn FnOnce() + Send>>),
    Completed,
    Failed,
}

/// An upload on its way.
pub(crate) struct Job {
    staging: Arc<Staging>,
    copy: Arc<HostTexture>,
    asked: std::time::Instant,
    /// What to do when it has run (`ThenState::Completed` / `Failed`).
    then: Mutex<ThenState>,
}

impl Job {
    /// Calls `f` when the copy has run: now if it completed, dropped if failed.
    pub(crate) fn then(&self, f: impl FnOnce() + Send + 'static) {
        let mut then = self.then.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *then {
            ThenState::Pending(list) => list.push(Box::new(f)),
            ThenState::Completed => {
                drop(then);
                f();
            }
            ThenState::Failed => {
                // Drop `f` without calling: failed/uncertain copies must never
                // flip descriptors.
            }
        }
    }

    /// Bytes of title memory staged by this job (for parallel catch-up accounting
    /// without racing `STAGING` removal).
    pub(crate) fn staged_bytes(&self) -> u64 {
        self.staging.read as u64
    }

    /// Title memory `(address, bytes)` covered by this job's staging buffer.
    pub(crate) fn staged_memory(&self) -> (u64, u64) {
        let (at, len) = self.staging.memory();
        (at as u64, len as u64)
    }
}

/// What a texture asked for here gets.
pub(crate) enum Taken {
    /// A job of its own, to be [`send`] once what follows it is added.
    New(Arc<Job>),
    /// One already on its way, or that has run.
    Known(Arc<Job>),
}

static QUEUE: (Mutex<VecDeque<Arc<Job>>>, Condvar) = (Mutex::new(VecDeque::new()), Condvar::new());
/// Those on their way, keyed by host copy serial ([`HostTexture::serial`]) for `O(1)` lookup/removal.
static ON_THEIR_WAY: LazyLock<Mutex<HashMap<u64, Arc<Job>>>> = LazyLock::new(Default::default);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static DRAINING: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);
static WORKERS_CLOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LANDED: Condvar = Condvar::new();
static BYTES: AtomicU64 = AtomicU64::new(0);
/// Since the start: uploads, bytes, microseconds from the asking until the
/// copy had run, the longest; askings turned down; waits of lists.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Takes the first upload of `resource`'s levels from `first` on, `there` of
/// whose bytes are mapped (`u64::MAX`: not known). `None`: the list's.
pub(crate) fn take(resource: This, first: u32, there: u64) -> Option<Taken> {
    if on() { claim(resource, first, there) } else { None }
}

/// Whether `copy`'s background copy-queue upload is still in flight
/// (`ahead == PENDING`). Used by `draw/promoted.rs` (`PromotedStageCache`) to
/// prevent caching a placeholder/neutral descriptor before the real texture
/// finishes uploading (`b3fd7221`).
#[inline]
pub(crate) fn is_pending(copy: &HostTexture) -> bool {
    copy.ahead.load(Ordering::Acquire) == PENDING
}

fn claim(resource: This, first: u32, there: u64) -> Option<Taken> {
    if WORKERS_CLOSED.load(Ordering::Acquire) {
        return None;
    }
    workers()?;
    let turned_down = || {
        STATS[4].fetch_add(1, Relaxed);
        None
    };
    let copy = crate::resource::host_copy(resource)?;
    if copy.ahead.load(Ordering::Acquire) == PENDING {
        let way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        return way.get(&copy.serial).map(|job| Taken::Known(job.clone()));
    }
    let most = most_bytes();
    if !crate::residency::allow_staging_growth(false)
        || BYTES.load(Relaxed) >= most
        || copy.flags() & 0x7 != 0
        || copy.state.load(Relaxed) != 0
        || (copy.is_enhanced() && !copy.is_uniform_common())
        || copy.tiled.is_some()
        || copy.holds.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        || !crate::pool::fresh(&copy.texture)
        || super::host_wrote(resource as usize)
        || crate::resource::is_aliased(resource)
    {
        return turned_down();
    }
    if copy.ahead.compare_exchange(NONE, PENDING, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return turned_down();
    }
    super::PICKING.set(Some(there));
    let staging = super::staging(resource, &copy, first);
    super::PICKING.set(None);
    let Some(staging) = staging.filter(|s| {
        !s.on_demand && s.first == s.level0 && !s.uploaded.load(Relaxed) && s.once.load(Relaxed)
    }) else {
        copy.ahead.store(LISTED, Ordering::Release);
        return turned_down();
    };
    if super::no_wait() {
        staging.expected.store(if there == u64::MAX { super::mapped_bytes(staging.memory, staging.read) } else { there }, Relaxed);
    }
    let job = Arc::new(Job {
        staging,
        copy,
        asked: std::time::Instant::now(),
        then: Mutex::new(ThenState::Pending(Vec::new())),
    });
    BYTES.fetch_add(job.staging.read as u64, Relaxed);
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.insert(job.copy.serial, job.clone());
        IN_FLIGHT.store(way.len(), std::sync::atomic::Ordering::Release);
    }
    Some(Taken::New(job))
}

/// Sends a job of [`take`] on its way, routing eligible large BC1–BC7 2D
/// textures to the dedicated `COMPUTE` GPU-detile queue when `VICTORY_GPU_DETILE`
/// is active and falling back non-blockingly to the CPU `CopyQueue` workers.
pub(crate) fn send(job: &Arc<Job>) {
    if detile_gpu::try_send(job) {
        return;
    }
    enqueue_cpu(job.clone());
}

/// Enqueues `job` onto the CPU + `CopyQueue` workers. Checks `WORKERS_CLOSED`
/// under the same `QUEUE.0` mutex that the last exiting worker acquires before
/// closing and draining, so a racing `send()` can never strand a `PENDING` job
/// (`P1-B11`).
pub(super) fn enqueue_cpu(job: Arc<Job>) {
    let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
    if WORKERS_CLOSED.load(Ordering::Acquire) {
        drop(queue);
        rollback_failed(vec![job], false);
        return;
    }
    queue.push_back(job);
    drop(queue);
    QUEUE.1.notify_one();
}

/// Waits until every upload currently on its way here has finished copying
/// and run its completion callbacks (queuing slot flips into `FLIPS`).
/// Returns how many jobs were waited for.
pub(crate) fn drain() -> usize {
    if IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return 0;
    }
    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            DRAINING.fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
    DRAINING.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let _guard = DrainGuard;
    QUEUE.1.notify_all();
    detile_gpu::notify_all();
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = way.len();
    let started = std::time::Instant::now();
    while !way.is_empty() && started.elapsed().as_millis() < 2000 {
        way = LANDED
            .wait_timeout(way, std::time::Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    waiting
}

/// A list is about to record an upload into `copy`: one on its way here runs
/// first, and no other is taken after it.
///
/// Returns `true` ONLY when it is confirmed safe for the caller to overwrite
/// `copy` (`NONE -> LISTED`, `DONE`, or `LISTED`). Returns `false` if `copy`
/// entered `FAILED` (post-submit uncertain quarantine) or if waiting for an
/// in-flight copy timed out (`P0-6`), so the caller MUST skip overwriting it.
pub(crate) fn listed(copy: &HostTexture) -> bool {
    match copy.ahead.compare_exchange(NONE, LISTED, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) | Err(DONE) | Err(LISTED) => return true,
        Err(FAILED) => return false,
        Err(_) => {}
    }
    STATS[5].fetch_add(1, Relaxed);
    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            DRAINING.fetch_sub(1, std::sync::atomic::Ordering::Release);
        }
    }
    DRAINING.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let _guard = DrainGuard;
    QUEUE.1.notify_all();
    detile_gpu::notify_all();
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let started = std::time::Instant::now();
    while way.contains_key(&copy.serial) && started.elapsed().as_millis() < 1000 {
        way = LANDED.wait_timeout(way, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
    if way.contains_key(&copy.serial) {
        return false;
    }
    drop(way);
    match copy.ahead.compare_exchange(NONE, LISTED, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) | Err(DONE) | Err(LISTED) => true,
        Err(_) => false,
    }
}

/// Retires a worker on exit and closes the ahead path once the last active
/// worker exits so new requests fall back to synchronous list uploads and any
/// queued jobs are rolled back immediately (`P1-B11`).
struct ActiveWorkerGuard;

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        if ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel) == 1 {
            let stranded: Vec<Arc<Job>> = {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                WORKERS_CLOSED.store(true, Ordering::Release);
                queue.drain(..).collect()
            };
            if !stranded.is_empty() {
                rollback_failed(stranded, false);
            }
        }
    }
}

/// The copy queue and its threads, made on first use.
fn workers() -> Option<&'static ID3D12CommandQueue> {
    if WORKERS_CLOSED.load(Ordering::Acquire) {
        return None;
    }
    /// Free-threaded.
    struct Queue(ID3D12CommandQueue);
    // SAFETY: a command queue is free-threaded.
    unsafe impl Send for Queue {}
    // SAFETY: as above.
    unsafe impl Sync for Queue {}
    static WORKERS: OnceLock<Option<Queue>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            let host = crate::host::host()?;
            // SAFETY: plain object creation.
            let queue: ID3D12CommandQueue = unsafe {
                host.device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })
                    .ok()?
            };
            let mut spawned = 0usize;
            for n in 0..worker_count() {
                let Ok(worker) = Worker::new(n, &host.device, queue.clone()) else {
                    break;
                };
                ACTIVE_WORKERS.fetch_add(1, Ordering::AcqRel);
                let ok = std::thread::Builder::new()
                    .name(format!("uploads ahead {n}"))
                    .spawn(move || {
                        let _active = ActiveWorkerGuard;
                        crate::cores::keep_streaming_worker(
                            "uploads ahead",
                            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                        );
                        worker.work()
                    })
                    .is_ok();
                if ok {
                    spawned += 1;
                } else {
                    ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
            }
            if spawned == 0 {
                WORKERS_CLOSED.store(true, Ordering::Release);
                return None;
            }
            Some(Queue(queue))
        })
        .as_ref()
        .map(|q| &q.0)
}

struct Worker {
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    id: usize,
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
}

// SAFETY: a worker's objects are its thread's own; the device and queue are free-threaded.
unsafe impl Send for Worker {}

impl Worker {
    fn new(id: usize, device: &ID3D12Device, queue: ID3D12CommandQueue) -> windows::core::Result<Worker> {
        let (allocator, list, fence) = Self::make_recording(device)?;
        Ok(Worker { id, device: device.clone(), queue, allocator, list, fence, value: 0 })
    }

    fn make_recording(
        device: &ID3D12Device,
    ) -> windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList, ID3D12Fence)> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok((allocator, list, fence))
        }
    }

    /// Rebuilds `(allocator, list, fence)` cleanly after a failed `Close()` or
    /// uncertain post-submit failure (`P0-6`). Returns `Err` if the device is
    /// gone so the worker stops safely instead of reusing corrupt D3D12 objects.
    fn replace_recording(&mut self) -> windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList, ID3D12Fence)> {
        let (new_alloc, new_list, new_fence) = Self::make_recording(&self.device)?;
        let old_alloc = std::mem::replace(&mut self.allocator, new_alloc);
        let old_list = std::mem::replace(&mut self.list, new_list);
        let old_fence = std::mem::replace(&mut self.fence, new_fence);
        self.value = 0;
        Ok((old_alloc, old_list, old_fence))
    }

    fn work(mut self) {
        loop {
            let mut jobs = Vec::new();
            {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() {
                    queue = QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                let mut bytes = 0;
                while bytes < BATCH.0 && jobs.len() < BATCH.1
                    && let Some(job) = queue.pop_front()
                {
                    bytes += job.staging.read as u64;
                    jobs.push(job);
                }
                // During steady gameplay, coalesce trickling single-texture
                // arrivals over a 2 ms window so the 4 copy workers do not
                // fire ~21 tiny ExecuteCommandLists/frame (`nsys03-cross64`
                // measured 2.66 ms/f CPU, 13.69 ms WDDM spikes). Skip whenever
                // loading (`now_ms < 45_000`), a waiter (`drain`/`listed`) is
                // active, or a driving/streaming burst already has >= 16 jobs
                // in flight.
                if !should_skip_coalesce(
                    jobs.len(),
                    bytes,
                    IN_FLIGHT.load(Ordering::Acquire),
                    DRAINING.load(Ordering::Acquire),
                    crate::host::now_ms(),
                ) {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2);
                    while jobs.len() < BATCH.1
                        && bytes < BATCH.0
                        && DRAINING.load(std::sync::atomic::Ordering::Acquire) == 0
                    {
                        while bytes < BATCH.0 && jobs.len() < BATCH.1
                            && let Some(job) = queue.pop_front()
                        {
                            bytes += job.staging.read as u64;
                            jobs.push(job);
                        }
                        if jobs.len() >= BATCH.1 || bytes >= BATCH.0 {
                            break;
                        }
                        let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                            break;
                        };
                        let (q, timed_out) = QUEUE.1.wait_timeout(queue, rem).unwrap_or_else(|e| e.into_inner());
                        queue = q;
                        if timed_out.timed_out() {
                            break;
                        }
                    }
                }
            }
            self.value += 1;
            let outcome = self.copy(&jobs, self.value);
            match outcome {
                CopyOutcome::Completed => settle_copy_outcome(self.id, jobs, CopyOutcome::Completed),
                CopyOutcome::PreSubmitFailed { err, close_failed } => {
                    settle_copy_outcome(self.id, jobs, CopyOutcome::PreSubmitFailed { err, close_failed });
                    if close_failed && let Err(e) = self.replace_recording() {
                        tracing::warn!(worker = self.id, error = %e, "uploads ahead could not rebuild list after Close() failure; retiring worker");
                        return;
                    }
                }
                CopyOutcome::PostSubmitUncertain(e) => {
                    // Fail-closed (`P0-6`): never reuse the in-flight allocator/list/fence
                    // and never reset target `ahead` back to `NONE`. Quarantine the entire
                    // recording set + jobs alive and rebuild fresh objects (or retire worker).
                    settle_copy_outcome(self.id, jobs, CopyOutcome::PostSubmitUncertain(e));
                    match self.replace_recording() {
                        Ok(old_rec) => {
                            QUARANTINED_RECORDINGS
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(QuarantinedRecording(old_rec));
                        }
                        Err(e2) => {
                            tracing::warn!(worker = self.id, error = %e2, "uploads ahead could not rebuild recording after post-submit failure; quarantining worker");
                            QUARANTINED_RECORDINGS
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(QuarantinedRecording((self.allocator, self.list, self.fence)));
                            return;
                        }
                    }
                }
            }
        }
    }

    fn copy(&self, jobs: &[Arc<Job>], value: u64) -> CopyOutcome {
        for job in jobs {
            job.staging.refresh();
        }
        #[cfg(feature = "diagnostics")]
        let (total_bytes, first_tex) = (
            jobs.iter().map(|j| j.staging.read as u64).sum::<u64>(),
            jobs.first().map_or(0usize, |j| j.copy.texture.as_raw() as usize),
        );
        // SAFETY: this worker's allocator and list, whose last submission has
        // run; the jobs hold what the list names until after the wait.
        let cmd_list: ID3D12CommandList = unsafe {
            if let Err(err) = self.allocator.Reset() {
                return CopyOutcome::PreSubmitFailed { err, close_failed: false };
            }
            if let Err(err) = self.list.Reset(&self.allocator, None) {
                return CopyOutcome::PreSubmitFailed { err, close_failed: false };
            }
            #[cfg(feature = "diagnostics")]
            let wbi_tok = crate::host::wbi_copy_begin(1 + self.id, &self.list, || {
                format!("tex_ahead_{} jobs={}", self.id, jobs.len())
            });
            for job in jobs {
                job.record(&self.list);
            }
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_copy_end(1 + self.id, &self.list, wbi_tok);
            if let Err(err) = self.list.Close() {
                return CopyOutcome::PreSubmitFailed { err, close_failed: true };
            }
            match self.list.cast() {
                Ok(cl) => cl,
                Err(err) => return CopyOutcome::PreSubmitFailed { err, close_failed: false },
            }
        };
        #[cfg(feature = "diagnostics")]
        crate::host::wbi_probe_host_detail("tex_ahead_before", || {
            format!("w={} jobs={} bytes={total_bytes} first_tex={first_tex:#x}", self.id, jobs.len())
        });
        // SAFETY: closed copy command list with live resources; from here on
        // the GPU may have started reading the staging buffers.
        unsafe {
            crate::residency::execute_command_lists(&self.queue, &[Some(cmd_list)]);
            if let Err(e) = self.queue.Signal(&self.fence, value) {
                return CopyOutcome::PostSubmitUncertain(e);
            }
            // (Without an event: this waits.)
            if let Err(e) = self.fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default()) {
                return CopyOutcome::PostSubmitUncertain(e);
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::host::wbi_probe_host_detail("tex_ahead_after", || {
            format!("w={} jobs={} bytes={total_bytes}", self.id, jobs.len())
        });
        CopyOutcome::Completed
    }
}

impl Job {
    /// # Safety
    /// `list` is an open copy list, and the job lives until it has run.
    unsafe fn record(&self, list: &ID3D12GraphicsCommandList) {
        let (s, texture) = (&self.staging, &self.copy.texture);
        for (i, footprint) in s.footprints.iter().enumerate() {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: s.first - s.level0 + i as u32 },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&s.buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: s.base + footprint.Offset, ..*footprint },
                },
            };
            // SAFETY: the caller's.
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

/// Outcome of [`Worker::copy`], distinguishing recoverable pre-submit errors
/// (before `ExecuteCommandLists`, safe to roll back so callers can retry) from
/// uncertain post-submit errors (after `ExecuteCommandLists`, where allocator,
/// list, fence, staging buffers, and destination textures must be quarantined
/// alive without flipping descriptors).
#[derive(Debug)]
enum CopyOutcome {
    Completed,
    PreSubmitFailed { err: windows::core::Error, close_failed: bool },
    PostSubmitUncertain(windows::core::Error),
}

/// Jobs whose `ExecuteCommandLists` ran but whose subsequent `Signal` or
/// `SetEventOnCompletion` failed: held alive so in-flight GPU copies never
/// touch freed staging/texture memory, while their descriptors stay unflipped.
static QUARANTINED_IN_FLIGHT: LazyLock<Mutex<Vec<Arc<Job>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// In-flight `(allocator, list, fence)` sets quarantined after an uncertain
/// post-submit error (`P0-6`) so the GPU never sees a reset/destroyed allocator.
#[allow(dead_code)]
struct QuarantinedRecording((ID3D12CommandAllocator, ID3D12GraphicsCommandList, ID3D12Fence));
// SAFETY: quarantined D3D12 COM objects are never recorded or reset again; they
// are only retained in process memory to keep in-flight GPU references alive.
unsafe impl Send for QuarantinedRecording {}

static QUARANTINED_RECORDINGS: LazyLock<Mutex<Vec<QuarantinedRecording>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Settles `jobs` according to [`CopyOutcome`]:
/// - [`CopyOutcome::Completed`]: runs [`finish`] (marks uploaded, clears dirty,
///   flips descriptors).
/// - [`CopyOutcome::PreSubmitFailed`]: transitions `then` to `Failed`, removes
///   only matching `Arc::ptr_eq` entries from `ON_THEIR_WAY`, then rolls back
///   `ahead` to `NONE` so a later pass can retry cleanly.
/// - [`CopyOutcome::PostSubmitUncertain`]: transitions `then` to `Failed`,
///   transitions `ahead` to terminal `FAILED` (never back to `NONE` while GPU
///   completion is uncertain), removes matching `ON_THEIR_WAY` entries, and
///   quarantines `jobs` in [`QUARANTINED_IN_FLIGHT`].
fn settle_copy_outcome(worker_id: usize, jobs: Vec<Arc<Job>>, outcome: CopyOutcome) {
    match outcome {
        CopyOutcome::Completed => finish(jobs),
        CopyOutcome::PreSubmitFailed { err, close_failed } => {
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_probe_host_detail("tex_ahead_err", || format!("w={worker_id} pre_err={err} close={close_failed}"));
            tracing::warn!(worker = worker_id, jobs = jobs.len(), close_failed, error = %err, "uploads ahead failed before ExecuteCommandLists; rolling back for retry");
            rollback_failed(jobs, false);
        }
        CopyOutcome::PostSubmitUncertain(e) => {
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_probe_host_detail("tex_ahead_err", || format!("w={worker_id} post_err={e}"));
            tracing::warn!(worker = worker_id, jobs = jobs.len(), error = %e, "uploads ahead uncertain after ExecuteCommandLists; quarantining without flipping descriptors");
            rollback_failed(jobs, true);
        }
    }
}

/// Rolls back `jobs` after a copy failure without marking them uploaded,
/// without clearing `staging.dirty`, and without running descriptor-flip
/// (`job.then`) callbacks.
///
/// Order (`P0-5`):
/// 1. Transition `job.then` to `ThenState::Failed` (drops pending callbacks
///    and causes any late `job.then(f)` registration to drop `f` too).
/// 2. Remove from `ON_THEIR_WAY` **only if `Arc::ptr_eq(existing, job)`**
///    BEFORE transitioning `job.copy.ahead`, preventing removal of a newer
///    retry job.
/// 3. Transition `job.copy.ahead` from `PENDING` to `NONE` (pre-submit retry)
///    or `FAILED` (post-submit uncertain — never re-claimed while uncertain).
fn rollback_failed(jobs: Vec<Arc<Job>>, quarantine: bool) {
    for job in &jobs {
        *job.then.lock().unwrap_or_else(|e| e.into_inner()) = ThenState::Failed;
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        for job in &jobs {
            if way.get(&job.copy.serial).is_some_and(|cur| Arc::ptr_eq(cur, job)) {
                way.remove(&job.copy.serial);
            }
        }
        IN_FLIGHT.store(way.len(), Ordering::Release);
        let next_state = if quarantine { FAILED } else { NONE };
        for job in &jobs {
            let _ = job.copy.ahead.compare_exchange(PENDING, next_state, Ordering::AcqRel, Ordering::Acquire);
        }
        LANDED.notify_all();
    }
    if quarantine {
        QUARANTINED_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).extend(jobs);
    } else {
        // Pre-submit rollback (`P1-B11`): requeue placed-texture descriptor slots
        // pointing at these memory ranges so the next texture pass retries them
        // even if the descriptor fingerprint has not changed.
        for job in &jobs {
            crate::descriptor::host::read_short(job.staging.memory as u64);
        }
    }
}
fn finish(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        // Ensure any asynchronous paging fence on this texture's backing
        // pageable (placed pool heap or committed resource) has settled before
        // publishing `ahead = DONE` and flipping live shader-visible views.
        crate::residency::settle_raw(job.copy.pageable_raw());
        job.staging.uploaded.store(true, Relaxed);
        job.staging.dirty.store(false, Relaxed);
        job.staging.note_held();
        // A grown host copy (mip-level upgrade) filled on the CopyQueue:
        // tell descriptor slots still pointing at the old lower-mip copy to
        // remake their views now that the full higher-mip copy has landed.
        if job.staging.first == job.staging.level0 && job.copy.grown.swap(false, Relaxed) {
            crate::descriptor::host::levels_changed(job.staging.memory as u64);
        }
        job.copy.ahead.store(DONE, Ordering::Release);
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
    }
    for job in &jobs {
        let us = job.asked.elapsed().as_micros() as u64;
        let n = STATS[0].fetch_add(1, Relaxed) + 1;
        let bytes = STATS[1].fetch_add(job.staging.read as u64, Relaxed) + job.staging.read as u64;
        let all = STATS[2].fetch_add(us, Relaxed) + us;
        let most = STATS[3].fetch_max(us, Relaxed).max(us);
        if n == 1 || n.is_multiple_of(5000) {
            tracing::info!(
                "textures uploaded ahead of the lists (VICTORY_UPLOAD_AHEAD=1), since the start: {n}, {} MB, {:.1} ms from the asking until they were there, the longest {:.0}; {} turned down, {} waited for by lists",
                bytes >> 20,
                all as f64 / n as f64 / 1e3,
                most as f64 / 1e3,
                STATS[4].load(Relaxed),
                STATS[5].load(Relaxed)
            );
        }
        let prev = std::mem::replace(
            &mut *job.then.lock().unwrap_or_else(|e| e.into_inner()),
            ThenState::Completed,
        );
        if let ThenState::Pending(callbacks) = prev {
            for f in callbacks {
                f();
            }
        }
    }
    // Remove from `ON_THEIR_WAY` only after `job.then` callbacks have queued
    // their `FLIPS` entries so `drain()` observes every flip ready to apply.
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        for job in &jobs {
            if way.get(&job.copy.serial).is_some_and(|cur| Arc::ptr_eq(cur, job)) {
                way.remove(&job.copy.serial);
            }
        }
        IN_FLIGHT.store(way.len(), std::sync::atomic::Ordering::Release);
        LANDED.notify_all();
    }
    crate::descriptor::host::flip_now();
}

/// Whether `resource`'s host copy currently has an in-flight background
/// CopyQueue upload (`PENDING`), as opposed to [`there`] (`DONE`).
pub(crate) fn pending(resource: This) -> bool {
    crate::resource::made_copy(resource).is_some_and(|copy| copy.ahead.load(Ordering::Acquire) == PENDING)
}

/// Waits only until any `PENDING` background CopyQueue uploads among `resources`
/// finish and run their completion callbacks (queuing slot flips into `FLIPS`),
/// without draining unrelated world uploads. Lock-free when none are `PENDING`.
pub(crate) fn wait_pending(resources: &[This]) -> usize {
    if resources.is_empty() || IN_FLIGHT.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let mut serials: Vec<u64> = Vec::new();
    for &resource in resources {
        if let Some(copy) = crate::resource::made_copy(resource)
            && copy.ahead.load(Ordering::Acquire) == PENDING
            && !serials.contains(&copy.serial)
        {
            serials.push(copy.serial);
        }
    }
    if serials.is_empty() {
        return 0;
    }
    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            DRAINING.fetch_sub(1, Ordering::Release);
        }
    }
    DRAINING.fetch_add(1, Ordering::AcqRel);
    let _guard = DrainGuard;
    QUEUE.1.notify_all();
    detile_gpu::notify_all();
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let started = std::time::Instant::now();
    while serials.iter().any(|s| way.contains_key(s)) && started.elapsed().as_millis() < 2000 {
        way = LANDED
            .wait_timeout(way, std::time::Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    serials.len()
}

/// Pure 7-point D3D12 CopyQueue + descriptor-publish eligibility predicate for
/// `W4-A2` (`VICTORY_BAKE_COPY_QUEUE`): guarantees the destination texture is a
/// plain SRV (`flags & 0x7 == 0`) in `D3D12_RESOURCE_STATE_COMMON` (`state == 0`),
/// non-tiled, non-on-demand, non-movie-plane, non-aliased, non-host-written, and
/// has no prior in-flight Direct pool-alias dependency (`!begun_before`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn copy_queue_bake_eligible(
    flags: u32,
    state: u32,
    tiled: bool,
    on_demand: bool,
    movie_plane: bool,
    aliased: bool,
    host_wrote: bool,
    begun_before: bool,
) -> bool {
    (flags & 0x7) == 0
        && state == 0
        && !tiled
        && !on_demand
        && !movie_plane
        && !aliased
        && !host_wrote
        && !begun_before
}

struct BakeCopyList {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
}

// SAFETY: `BakeCopyList` is exclusively accessed under `BAKE_COPY_LIST` mutex;
// D3D12 command queues, allocators, lists, and fences are free-threaded.
unsafe impl Send for BakeCopyList {}

static BAKE_COPY_LIST: Mutex<Option<BakeCopyList>> = Mutex::new(None);

/// Records and executes a synchronous CopyQueue upload batch for eligible
/// unshown decoration-bake sources (`W4-A2`, `VICTORY_BAKE_COPY_QUEUE`),
/// bypassing `self.submitted.lock()` and `WHY_SYNC` 3D-queue drains.
/// Returns a per-item mask indicating which `items` were uploaded and are safe
/// for immediate `host.publish_uploaded_slot(...)`.
pub(crate) fn copy_bake_batch(items: &[(This, u32)]) -> Option<Vec<bool>> {
    if items.is_empty() || !crate::toggled!("VICTORY_BAKE_COPY_QUEUE") {
        return None;
    }
    let queue = workers()?;
    let mut done = vec![false; items.len()];
    let mut ready: Vec<(usize, This, Arc<HostTexture>, Arc<Staging>, bool)> = Vec::new();
    for (idx, &(resource, first)) in items.iter().enumerate() {
        let Some(copy) = crate::resource::host_copy(resource) else {
            continue;
        };
        if copy.flags() & 0x7 != 0
            || copy.state.load(Ordering::Acquire) != 0
            || copy.tiled.is_some()
            || crate::resource::is_aliased(resource)
            || super::host_wrote(resource as usize)
            || crate::pool::begun_before(&copy.texture).is_some()
        {
            continue;
        }
        // Wait if an `ahead` worker is already uploading `copy` and mark `LISTED`
        // so no background worker can race our CopyQueue upload.
        listed(&copy);
        if copy.state.load(Ordering::Acquire) != 0 || crate::pool::begun_before(&copy.texture).is_some() {
            continue;
        }
        let was_staged = super::is_staged(resource);
        let Some(staging) = super::staging(resource, &copy, first) else {
            continue;
        };
        if !copy_queue_bake_eligible(
            copy.flags(),
            copy.state.load(Ordering::Acquire),
            copy.tiled.is_some(),
            staging.on_demand,
            staging.movie_plane(),
            crate::resource::is_aliased(resource),
            super::host_wrote(resource as usize),
            crate::pool::begun_before(&copy.texture).is_some(),
        ) {
            if !was_staged {
                super::unstage(resource);
            }
            continue;
        }
        staging.exact.store(true, Relaxed);
        staging.refresh();
        ready.push((idx, resource, copy, staging, was_staged));
    }
    if ready.is_empty() {
        return Some(done);
    }
    let mut slot = BAKE_COPY_LIST.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let host = crate::host::host()?;
        // SAFETY: plain D3D12 copy-list/allocator/fence creation on live device.
        let created = unsafe {
            (|| -> windows::core::Result<BakeCopyList> {
                let allocator: ID3D12CommandAllocator =
                    host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                let list: ID3D12GraphicsCommandList =
                    host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                list.Close()?;
                let fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                Ok(BakeCopyList { queue: queue.clone(), allocator, list, fence, value: 0 })
            })()
        };
        match created {
            Ok(b) => *slot = Some(b),
            Err(e) => {
                tracing::warn!(error = %e, "W4-A2: failed to create BakeCopyList; falling back to Direct bake_list");
                for (_, resource, _, _, was_staged) in ready {
                    if !was_staged {
                        super::unstage(resource);
                    }
                }
                return None;
            }
        }
    }
    let bake = slot.as_mut()?;
    let next_val = bake.value + 1;
    // SAFETY: `bake` allocator/list completed its prior fence wait; every
    // `copy.texture` (`COMMON` state) and `staging.buffer` lives until after
    // `SetEventOnCompletion` returns.
    let cl: Option<ID3D12CommandList> = unsafe {
        (|| -> windows::core::Result<ID3D12CommandList> {
            bake.allocator.Reset()?;
            bake.list.Reset(&bake.allocator, None)?;
            for (_, _, copy, staging, _) in &ready {
                for (i, footprint) in staging.footprints.iter().enumerate() {
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&copy.texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: staging.first - staging.level0 + i as u32,
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&staging.buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: staging.base + footprint.Offset,
                                ..*footprint
                            },
                        },
                    };
                    bake.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                }
            }
            bake.list.Close()?;
            bake.list.cast()
        })()
        .map_err(|e| {
            tracing::warn!(error = %e, "W4-A2: BakeCopyList recording failed; falling back to Direct bake_list");
        })
        .ok()
    };
    let Some(cl) = cl else {
        *slot = None;
        for (_, resource, _, _, was_staged) in ready {
            if !was_staged {
                super::unstage(resource);
            }
        }
        return None;
    };
    // Post-submission (`ExecuteCommandLists` onwards): never drop the live
    // allocator/staging or fall back to Direct while CopyQueue may still be
    // reading them; route any `Signal`/`SetEventOnCompletion` failure to `fail`.
    // SAFETY: `cl` is closed; `bake.allocator`, `copy.texture`, and `staging.buffer`
    // stay live until `SetEventOnCompletion` completes.
    let submitted = unsafe {
        crate::residency::execute_command_lists(&bake.queue, &[Some(cl)]);
        bake.queue
            .Signal(&bake.fence, next_val)
            .and_then(|()| bake.fence.SetEventOnCompletion(next_val, windows::Win32::Foundation::HANDLE::default()))
    };
    if let Err(e) = submitted {
        crate::host::fail(format_args!("W4-A2: BakeCopyList post-submit wait failed ({e})"));
    }
    bake.value = next_val;
    drop(slot);
    for (idx, resource, copy, staging, was_staged) in ready {
        staging.uploaded.store(true, Relaxed);
        staging.dirty.store(false, Relaxed);
        staging.note_held();
        if staging.first == staging.level0 && copy.grown.swap(false, Relaxed) {
            crate::descriptor::host::levels_changed(staging.memory as u64);
        }
        if !was_staged {
            super::unstage(resource);
        }
        done[idx] = true;
    }
    Some(done)
}

/// Whether `resource`'s host copy was filled here: no list still brings what
/// it shows.
pub(crate) fn there(resource: This) -> bool {
    crate::resource::made_copy(resource).is_some_and(|copy| copy.ahead.load(Ordering::Acquire) == DONE)
}

/// The state of [`HostTexture::ahead`] of a new host copy.
pub(crate) fn fresh() -> AtomicU8 {
    AtomicU8::new(NONE)
}

/// Whether a CopyQueue worker should launch its collected batch immediately
/// without waiting in the 2 ms trickle-coalescing window.
pub(super) fn should_skip_coalesce(
    batch_len: usize,
    batch_bytes: u64,
    in_flight: usize,
    draining: usize,
    now_ms: u64,
) -> bool {
    batch_len >= BATCH.1
        || batch_bytes >= BATCH.0
        || draining != 0
        || now_ms < 45_000
        || in_flight >= 16
}

#[cfg(test)]
#[path = "../../tests/unit/texture/ahead.rs"]
mod tests;
