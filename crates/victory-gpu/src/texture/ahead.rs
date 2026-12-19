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

/// [`HostTexture::ahead`]: no upload was asked for yet; one is on its way
/// here; it has run; one was recorded into a list.
pub(crate) const NONE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
pub(crate) const LISTED: u8 = 3;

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

/// An upload on its way.
pub(crate) struct Job {
    staging: Arc<Staging>,
    copy: Arc<HostTexture>,
    asked: std::time::Instant,
    /// What to do when it has run; `None`: it has.
    then: Mutex<Option<Vec<Box<dyn FnOnce() + Send>>>>,
}

impl Job {
    /// Calls `f` when the copy has run: now if it has.
    pub(crate) fn then(&self, f: impl FnOnce() + Send + 'static) {
        let mut then = self.then.lock().unwrap_or_else(|e| e.into_inner());
        match then.as_mut() {
            Some(then) => then.push(Box::new(f)),
            None => {
                drop(then);
                f();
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

/// Uploads named by a waiting list must not sit behind an unrelated
/// streaming burst. Preserve FIFO order within each class, including
/// requests promoted by earlier waiters. Workers never mix the classes.
struct UploadQueue<T> {
    demanded: VecDeque<T>,
    background: VecDeque<T>,
}

impl<T> UploadQueue<T> {
    const fn new() -> Self {
        Self { demanded: VecDeque::new(), background: VecDeque::new() }
    }

    fn promote(&mut self, requested: impl Fn(&T) -> bool) {
        for _ in 0..self.background.len() {
            let item = self.background.pop_front().unwrap();
            if requested(&item) {
                self.demanded.push_back(item);
            } else {
                self.background.push_back(item);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.demanded.is_empty() && self.background.is_empty()
    }

    fn next_batch(&mut self) -> &mut VecDeque<T> {
        if self.demanded.is_empty() { &mut self.background } else { &mut self.demanded }
    }
}

static QUEUE: (Mutex<UploadQueue<Arc<Job>>>, Condvar) = (Mutex::new(UploadQueue::new()), Condvar::new());

struct DrainGuard;

impl DrainGuard {
    /// serials is sorted. An empty slice requests a full drain.
    fn begin(serials: &[u64]) -> Self {
        // Hold the same mutex as wait_timeout so a worker cannot miss the
        // wake between checking DRAINING and going to sleep.
        let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
        DRAINING.fetch_add(1, Ordering::AcqRel);
        if !serials.is_empty() {
            queue.promote(|job| serials.binary_search(&job.copy.serial).is_ok());
        }
        drop(queue);
        QUEUE.1.notify_all();
        Self
    }
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        DRAINING.fetch_sub(1, Ordering::Release);
    }
}

/// Those on their way, keyed by host copy serial ([`HostTexture::serial`]) for `O(1)` lookup/removal.
static ON_THEIR_WAY: LazyLock<Mutex<HashMap<u64, Arc<Job>>>> = LazyLock::new(Default::default);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static DRAINING: AtomicUsize = AtomicUsize::new(0);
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

fn claim(resource: This, first: u32, there: u64) -> Option<Taken> {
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
    let job = Arc::new(Job { staging, copy, asked: std::time::Instant::now(), then: Mutex::new(Some(Vec::new())) });
    BYTES.fetch_add(job.staging.read as u64, Relaxed);
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.insert(job.copy.serial, job.clone());
        IN_FLIGHT.store(way.len(), std::sync::atomic::Ordering::Release);
    }
    Some(Taken::New(job))
}

/// Sends a job of [`take`] on its way.
pub(crate) fn send(job: &Arc<Job>) {
    QUEUE.0.lock().unwrap_or_else(|e| e.into_inner()).background.push_back(job.clone());
    QUEUE.1.notify_one();
}

/// Waits until every upload currently on its way here has finished copying
/// and run its completion callbacks (queuing slot flips into `FLIPS`).
/// Returns how many jobs were waited for.
pub(crate) fn drain() -> usize {
    if IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return 0;
    }
    let _guard = DrainGuard::begin(&[]);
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
pub(crate) fn listed(copy: &HostTexture) {
    if copy.ahead.compare_exchange(NONE, LISTED, Ordering::AcqRel, Ordering::Acquire) != Err(PENDING) {
        return;
    }
    STATS[5].fetch_add(1, Relaxed);
    let _guard = DrainGuard::begin(&[copy.serial]);
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let started = std::time::Instant::now();
    while way.contains_key(&copy.serial) && started.elapsed().as_millis() < 1000 {
        way = LANDED.wait_timeout(way, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The copy queue and its threads, made on first use.
fn workers() -> Option<&'static ID3D12CommandQueue> {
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
            for n in 0..worker_count() {
                let worker = Worker::new(n, &host.device, queue.clone()).ok()?;
                std::thread::Builder::new()
                    .name(format!("uploads ahead {n}"))
                    .spawn(move || {
                        crate::cores::keep_streaming_worker(
                            "uploads ahead",
                            windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                        );
                        worker.work()
                    })
                    .ok()?;
            }
            Some(Queue(queue))
        })
        .as_ref()
        .map(|q| &q.0)
}

struct Worker {
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    id: usize,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
}

// SAFETY: a worker's objects are its thread's own; the queue is free-threaded.
unsafe impl Send for Worker {}

impl Worker {
    fn new(id: usize, device: &ID3D12Device, queue: ID3D12CommandQueue) -> windows::core::Result<Worker> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            Ok(Worker { id, queue, allocator, list, fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)? })
        }
    }

    fn work(self) {
        let mut value = 0;
        loop {
            let mut jobs = Vec::new();
            {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() {
                    queue = QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                let urgent = !queue.demanded.is_empty();
                let batch = queue.next_batch();
                let mut bytes = 0;
                while bytes < BATCH.0 && jobs.len() < BATCH.1
                    && let Some(job) = batch.pop_front()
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
                if !urgent && !should_skip_coalesce(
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
                            && let Some(job) = queue.background.pop_front()
                        {
                            bytes += job.staging.read as u64;
                            jobs.push(job);
                        }
                        if jobs.len() >= BATCH.1 || bytes >= BATCH.0
                            || IN_FLIGHT.load(Ordering::Acquire) >= 16
                            || !queue.demanded.is_empty()
                        {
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
            value += 1;
            if let Err(e) = self.copy(&jobs, value) {
                #[cfg(feature = "diagnostics")]
                crate::host::wbi_probe_host_detail("tex_ahead_err", || format!("w={} err={e}", self.id));
                tracing::warn!(error = %e, "uploads ahead did not run");
            }
            finish(jobs);
        }
    }

    fn copy(&self, jobs: &[Arc<Job>], value: u64) -> windows::core::Result<()> {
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
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            #[cfg(feature = "diagnostics")]
            let wbi_tok = crate::host::wbi_copy_begin(1 + self.id, &self.list, || {
                format!("tex_ahead_{} jobs={}", self.id, jobs.len())
            });
            for job in jobs {
                job.record(&self.list);
            }
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_copy_end(1 + self.id, &self.list, wbi_tok);
            self.list.Close()?;
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_probe_host_detail("tex_ahead_before", || {
                format!("w={} jobs={} bytes={total_bytes} first_tex={first_tex:#x}", self.id, jobs.len())
            });
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.queue.Signal(&self.fence, value)?;
            // (Without an event: this waits.)
            self.fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())?;
            #[cfg(feature = "diagnostics")]
            crate::host::wbi_probe_host_detail("tex_ahead_after", || {
                format!("w={} jobs={} bytes={total_bytes}", self.id, jobs.len())
            });
        }
        Ok(())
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

/// The jobs' copies have run.
fn finish(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        job.staging.uploaded.store(true, Relaxed);
        job.staging.dirty.store(false, Relaxed);
        job.staging.note_held();
        // A grown host copy (mip-level upgrade) filled on the CopyQueue:
        // tell descriptor slots still pointing at the old lower-mip copy to
        // remake their views now that the full higher-mip copy has landed.
        if job.staging.first == job.staging.level0 && job.copy.grown.swap(false, Relaxed) {
            crate::descriptor::host::levels_changed(job.staging.memory as u64);
        }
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
        let then = job.then.lock().unwrap_or_else(|e| e.into_inner()).take();
        for f in then.into_iter().flatten() {
            f();
        }
    }
    // Remove from `ON_THEIR_WAY` only after `job.then` callbacks have queued
    // their `FLIPS` entries so `drain()` observes every flip ready to apply.
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        for job in &jobs {
            // A list can skip wait_pending as soon as it sees DONE. The
            // callbacks that enqueue descriptor flips must be visible first.
            job.copy.ahead.store(DONE, Ordering::Release);
            way.remove(&job.copy.serial);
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
        {
            serials.push(copy.serial);
        }
    }
    if serials.is_empty() {
        return 0;
    }
    serials.sort_unstable();
    serials.dedup();
    let _guard = DrainGuard::begin(&serials);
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
        bake.queue.ExecuteCommandLists(&[Some(cl)]);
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
