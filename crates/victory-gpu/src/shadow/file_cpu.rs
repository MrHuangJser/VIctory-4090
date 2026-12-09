//! Stable file-backed views for the CPU sides of two-sided shadows. The GPU
//! still reads each submission's immutable upload snapshot. The file is never
//! imported into D3D12. Nothing here copies title bytes or adds traffic on the bus.
//!
//! Freed extents are unmapped and zero-punched (`FSCTL_SET_ZERO_DATA`) off the
//! critical frame threads on a low-priority `victory-unmap` background reaper
//! thread, then returned to a sorted coalescing extent freelist per arena so
//! long-lived small shadows never pin hundreds of megabytes of dead sparse
//! file-cache pages across streaming camera rotations.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock, RwLock, Weak};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE};
use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};

const ALIGN: u64 = 64 << 10; // Windows file-view offset granularity (also NTFS sparse unit)
const CHUNK: u64 = 4 << 20; // 4 MiB sub-window chunk for large shadows
pub(super) const CHUNK_BYTES: usize = CHUNK as usize;
const SPAN_TAG: u64 = 1u64 << 63;
const SHARDS: usize = 16;
// Small shadows (`64 KiB .. < 1 MiB`) share compact 16 MiB arenas with
// `FSCTL_SET_ZERO_DATA` hole-punching + coalesced freelist reuse. Large shadows
// (`>= 1 MiB`) each own a dedicated `FILE_ATTRIBUTE_TEMPORARY |
// FILE_FLAG_DELETE_ON_CLOSE` sparse file so teardown reclaims 100% of physical
// cache pages via `CloseHandle` with zero `FSCTL_SET_ZERO_DATA` NTFS FCB lock
// stalls against unrelated live shadows (eliminates the 386-1,398 ms FCB stalls
// measured in `opt47`/`opt48`).
const BLOCK: u64 = 16 << 20;
const DEDICATED_MIN: u64 = 1 << 20;
// Keep a small background standby pool of untouched 4 MiB sparse files
// (0 RAM, 0 disk clusters, 0 commit) on `victory-unmap` so bursting 1-4 MiB
// streaming shadows pop in < 1 us instead of running `CreateFileW` on frame
// threads (`opt49` `ft_p99` spike root cause).
const PREWARM_4M_TARGET: usize = 32;
const LIMIT: u64 = 16 << 30;
const MIN: u64 = 64 << 10;
const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
const FSCTL_SET_ZERO_DATA: u32 = 0x0009_80C8;

#[repr(C)]
struct FileZeroDataInformation {
    file_offset: i64,
    beyond_final_zero: i64,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(
        file: *mut core::ffi::c_void,
        code: u32,
        input: *const u8,
        input_size: u32,
        output: *mut u8,
        output_size: u32,
        bytes: *mut u32,
        overlapped: *mut core::ffi::c_void,
    ) -> i32;
}

static DIR: OnceLock<PathBuf> = OnceLock::new();
static FILE_ID: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static OVERSIZE_BYPASSES: AtomicU64 = AtomicU64::new(0);
static EVICTIONS: AtomicU64 = AtomicU64::new(0);
static MAP_NS: AtomicU64 = AtomicU64::new(0);
static UNMAP_NS: AtomicU64 = AtomicU64::new(0);
static REAPER_UNMAP_NS: AtomicU64 = AtomicU64::new(0);
static REAPER_PUNCH_NS: AtomicU64 = AtomicU64::new(0);
static PUNCHED_BYTES: AtomicU64 = AtomicU64::new(0);
static PUNCH_FAILS: AtomicU64 = AtomicU64::new(0);
static PENDING_REAP_BYTES: AtomicU64 = AtomicU64::new(0);
static CLOCK: AtomicU64 = AtomicU64::new(1);

pub(super) fn set_dir(dir: PathBuf) {
    let _ = DIR.set(dir);
}

struct Arena {
    id: u64,
    // Declared before `file` so Rust drops `section` before closing `file`
    // (`FILE_FLAG_DELETE_ON_CLOSE`).
    section: OwnedHandle,
    file: File,
    /// `None` for dedicated per-shadow `>= 1 MiB` sparse files (reclaimed via
    /// `CloseHandle` + `FILE_FLAG_DELETE_ON_CLOSE` with zero hole-punch IOCTLs);
    /// `Some` for shared `16 MiB` small-shadow arenas.
    pool: Option<Weak<PoolInner>>,
    /// Dedicated capacity bytes (only non-zero when `pool.is_none()`).
    dedicated_bytes: u64,
    #[cfg(test)]
    path: PathBuf,
}

impl Arena {
    fn create(dir: &Path, capacity: u64, pool: Option<Weak<PoolInner>>) -> io::Result<Self> {
        let id = FILE_ID.fetch_add(1, Relaxed);
        let path = dir.join(format!("shadow-{}-{id}.tmp", std::process::id()));
        let file = OpenOptions::new().create_new(true).read(true).write(true).share_mode(0)
            .custom_flags(FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE).open(&path)?;
        // FSCTL_SET_SPARSE accepts no input or output buffer. Empty ranges
        // of the new file read as zero. The filesystem provides the backing
        // for touched pages, so the mapping needs no pagefile reservation.
        let mut returned = 0;
        // SAFETY: an exclusively owned, writable, synchronous file; `returned` is writable.
        if unsafe { DeviceIoControl(file.as_raw_handle(), FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        file.set_len(capacity)?;
        // SAFETY: the file has the full mapping length. A null name creates a private section.
        let raw = unsafe { CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READWRITE, 0, 0, std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let dedicated_bytes = if pool.is_none() { capacity } else { 0 };
        // SAFETY: CreateFileMappingW transferred ownership of the new handle.
        Ok(Self {
            id,
            section: unsafe { OwnedHandle::from_raw_handle(raw) },
            file,
            pool,
            dedicated_bytes,
            #[cfg(test)]
            path,
        })
    }

    /// Reclaims NTFS sparse clusters and purges System File Cache pages for
    /// `[offset, offset + len)` after every view overlapping that extent has
    /// been unmapped. Returns `true` iff the kernel zero-punched the range so
    /// it can safely be returned to the arena's zero-initialised freelist.
    fn punch_zero(&self, offset: u64, len: u64) -> bool {
        let Some(end) = offset.checked_add(len) else { return false };
        let (Ok(file_offset), Ok(beyond_final_zero)) = (i64::try_from(offset), i64::try_from(end)) else {
            return false;
        };
        if len == 0 {
            return true;
        }
        let info = FileZeroDataInformation { file_offset, beyond_final_zero };
        let mut returned = 0u32;
        // SAFETY: `self.file` is a live writable sparse file handle; `info` is a valid
        // `FILE_ZERO_DATA_INFORMATION` of 16 bytes; all views covering `[offset, end)`
        // have already been unmapped before `Extent::drop` submits this extent.
        unsafe {
            DeviceIoControl(
                self.file.as_raw_handle(),
                FSCTL_SET_ZERO_DATA,
                (&raw const info).cast::<u8>(),
                size_of::<FileZeroDataInformation>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            ) != 0
        }
    }
}

struct Block {
    id: u64,
    arena: Weak<Arena>,
    capacity: u64,
    next: u64,
    live_bytes: u64,
    /// Sorted, non-overlapping, non-adjacent `(offset, len)` holes that have
    /// already been zero-punched via `FSCTL_SET_ZERO_DATA`.
    free: Vec<(u64, u64)>,
    #[cfg(test)]
    path: PathBuf,
}

impl Block {
    fn free_bytes(&self) -> u64 {
        self.free.iter().map(|&(_, len)| len).sum()
    }

    fn assigned_bytes(&self) -> u64 {
        self.next.saturating_sub(self.free_bytes())
    }

    fn return_free(&mut self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut idx = self.free.partition_point(|&(o, _)| o < offset);
        self.free.insert(idx, (offset, len));
        if idx > 0 {
            let (prev_off, prev_len) = self.free[idx - 1];
            if prev_off + prev_len == self.free[idx].0 {
                self.free[idx - 1].1 += self.free[idx].1;
                self.free.remove(idx);
                idx -= 1;
            }
        }
        if idx + 1 < self.free.len() {
            let (cur_off, cur_len) = self.free[idx];
            if cur_off + cur_len == self.free[idx + 1].0 {
                self.free[idx].1 += self.free[idx + 1].1;
                self.free.remove(idx + 1);
            }
        }
        // Pull back the high-water bump cursor whenever trailing holes reach `next`.
        while let Some(&(last_off, last_len)) = self.free.last()
            && last_off + last_len == self.next
        {
            self.free.pop();
            self.next = last_off;
        }
    }
}

#[derive(Default)]
struct Pool {
    blocks: Vec<Block>,
    making: bool,
    retry: Option<Instant>,
    dedicated_files: usize,
    dedicated_bytes: u64,
    prewarm_enabled: bool,
    prewarm_dir: Option<PathBuf>,
    spares_4m: Vec<Arena>,
    #[cfg(test)]
    punched_bytes: u64,
    #[cfg(test)]
    dedicated_paths: HashMap<u64, PathBuf>,
}

#[derive(Default)]
struct PoolInner {
    state: Mutex<Pool>,
    ready: Condvar,
}

#[derive(Default)]
struct ArenaPool {
    inner: Arc<PoolInner>,
}

impl ArenaPool {
    fn with_prewarm() -> Self {
        let pool = Self::default();
        pool.inner.state.lock().unwrap_or_else(|e| e.into_inner()).prewarm_enabled = true;
        pool
    }

    #[cfg(test)]
    fn clear_spares(&self) {
        let mut held = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        held.prewarm_enabled = false;
        let drained = std::mem::take(&mut held.spares_4m);
        drop(held);
        drop(drained);
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Default)]
struct PoolStats {
    arenas: usize,
    dedicated_files: usize,
    capacity_bytes: u64,
    high_water_bytes: u64,
    assigned_bytes: u64,
    free_bytes: u64,
    #[cfg(test)]
    punched_bytes: u64,
    #[cfg(test)]
    paths: Vec<PathBuf>,
}

impl ArenaPool {
    fn stats(&self) -> PoolStats {
        let held = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = PoolStats {
            dedicated_files: held.dedicated_files,
            capacity_bytes: held.dedicated_bytes,
            high_water_bytes: held.dedicated_bytes,
            assigned_bytes: held.dedicated_bytes,
            #[cfg(test)]
            punched_bytes: held.punched_bytes,
            ..Default::default()
        };
        for b in held.blocks.iter().filter(|b| b.arena.strong_count() > 0) {
            out.arenas += 1;
            out.capacity_bytes += b.capacity;
            out.high_water_bytes += b.next;
            out.free_bytes += b.free_bytes();
            out.assigned_bytes += b.assigned_bytes();
            #[cfg(test)]
            out.paths.push(b.path.clone());
        }
        #[cfg(test)]
        out.paths.extend(held.dedicated_paths.values().cloned());
        out
    }
}

// Allocation threads reserve disjoint extents under this lock. File creation,
// section mapping, unmapping, hole-punching and final handle release take place
// outside it, while concurrent callers wait on `ready` instead of falling back
// to private `VirtualAlloc(MEM_COMMIT)` mirrors.
static POOL: LazyLock<ArenaPool> = LazyLock::new(ArenaPool::with_prewarm);

/// Owns a `[offset, offset + rounded)` reservation inside an `Arena`. Both
/// `View` and every `Mapping` created from that `View` hold an `Arc<Extent>`,
/// guaranteeing that `Extent::drop` only runs after the `View` AND every
/// `MappingLease` (including queued copy workers) have finished and every
/// `UnmapViewOfFile` for the extent has executed on `victory-unmap`.
struct Extent {
    arena: Arc<Arena>,
    dedicated_pool: Option<Weak<PoolInner>>,
    offset: u64,
    rounded: u64,
}

impl Drop for Extent {
    fn drop(&mut self) {
        let freed = FreedExtent {
            arena: self.arena.clone(),
            dedicated_pool: self.dedicated_pool.clone(),
            offset: self.offset,
            rounded: self.rounded,
        };
        if ON_REAPER_THREAD.with(Cell::get) {
            REAPER_FREED.with(|buf| buf.borrow_mut().push(freed));
        } else {
            reaper().enqueue_free(freed);
        }
    }
}

struct FreedExtent {
    arena: Arc<Arena>,
    dedicated_pool: Option<Weak<PoolInner>>,
    offset: u64,
    rounded: u64,
}

enum ReapJob {
    Unmap {
        address: usize,
        size: u64,
        extent: Option<Arc<Extent>>,
    },
    FreeExtent(FreedExtent),
    RefillSpares(Weak<PoolInner>),
    #[cfg(test)]
    Fence(std::sync::mpsc::SyncSender<()>),
}

thread_local! {
    static ON_REAPER_THREAD: Cell<bool> = const { Cell::new(false) };
    static REAPER_FREED: RefCell<Vec<FreedExtent>> = const { RefCell::new(Vec::new()) };
}

struct ReaperState {
    queue: VecDeque<ReapJob>,
    #[cfg(test)]
    fences_queued: usize,
}

struct Reaper {
    state: Mutex<ReaperState>,
    wake: Condvar,
}

impl Reaper {
    fn start() -> Arc<Self> {
        let reaper = Arc::new(Self {
            state: Mutex::new(ReaperState {
                queue: VecDeque::new(),
                #[cfg(test)]
                fences_queued: 0,
            }),
            wake: Condvar::new(),
        });
        let worker = reaper.clone();
        let _ = std::thread::Builder::new()
            .name("victory-unmap".into())
            .spawn(move || worker.run());
        reaper
    }

    fn enqueue_unmap(&self, address: usize, size: u64, extent: Option<Arc<Extent>>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let notify = guard.queue.is_empty() || guard.queue.len() == 127;
        guard.queue.push_back(ReapJob::Unmap { address, size, extent });
        if notify {
            self.wake.notify_one();
        }
    }

    fn enqueue_free(&self, freed: FreedExtent) {
        PENDING_REAP_BYTES.fetch_add(freed.rounded, Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let notify = guard.queue.is_empty() || guard.queue.len() == 127;
        guard.queue.push_back(ReapJob::FreeExtent(freed));
        if notify {
            self.wake.notify_one();
        }
    }

    fn request_refill(&self, pool: &Arc<PoolInner>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let was_empty = guard.queue.is_empty();
        guard.queue.push_back(ReapJob::RefillSpares(Arc::downgrade(pool)));
        if was_empty {
            self.wake.notify_one();
        }
    }

    #[cfg(test)]
    fn flush(&self) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.fences_queued += 1;
            guard.queue.push_back(ReapJob::Fence(tx));
            self.wake.notify_one();
        }
        let _ = rx.recv();
    }

    fn run(self: Arc<Self>) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        const COALESCE_WINDOW: Duration = Duration::from_millis(2);
        const COALESCE_BATCH: usize = 128;

        crate::cores::keep_off_the_frames_cores("victory-unmap");
        // SAFETY: our own thread handle and valid Win32 priority constant.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        ON_REAPER_THREAD.with(|c| c.set(true));

        let mut batch = Vec::new();
        let mut freed = Vec::new();
        let mut refill_pools: Vec<Weak<PoolInner>> = Vec::new();
        #[cfg(test)]
        let mut fences = Vec::new();
        loop {
            {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                while guard.queue.is_empty() {
                    guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                // Briefly coalesce burst drops (e.g., `let_go_idle` releasing dozens of
                // shadows at once) so adjacent freed extents merge into one
                // `FSCTL_SET_ZERO_DATA` IOCTL or trigger the zero-IOCTL whole-block drop.
                let deadline = Instant::now() + COALESCE_WINDOW;
                while guard.queue.len() < COALESCE_BATCH {
                    #[cfg(test)]
                    if guard.fences_queued > 0 {
                        break;
                    }
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (g, timeout) = self.wake.wait_timeout(guard, rem).unwrap_or_else(|e| e.into_inner());
                    guard = g;
                    if timeout.timed_out() {
                        break;
                    }
                }
                #[cfg(test)]
                {
                    guard.fences_queued = 0;
                }
                batch.extend(guard.queue.drain(..));
            }

            let mut queued_free_bytes = 0u64;
            for job in batch.drain(..) {
                match job {
                    ReapJob::Unmap { address, size, extent } => {
                        let t0 = Instant::now();
                        // SAFETY: all outstanding leases for this view have been released.
                        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: address as *mut _ }); }
                        REAPER_UNMAP_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
                        MAPPED.fetch_sub(size, Relaxed);
                        // Dropping `extent` here after `UnmapViewOfFile` ensures `Extent::drop`
                        // only fires once every mapping of the extent has been unmapped.
                        drop(extent);
                    }
                    ReapJob::FreeExtent(ext) => {
                        queued_free_bytes += ext.rounded;
                        freed.push(ext);
                    }
                    ReapJob::RefillSpares(pool) => {
                        if !refill_pools.iter().any(|p| Weak::ptr_eq(p, &pool)) {
                            refill_pools.push(pool);
                        }
                    }
                    #[cfg(test)]
                    ReapJob::Fence(tx) => fences.push(tx),
                }
            }
            REAPER_FREED.with(|buf| freed.extend(buf.borrow_mut().drain(..)));

            if !freed.is_empty() {
                reap_freed_extents(&mut freed);
            }
            if queued_free_bytes != 0 {
                PENDING_REAP_BYTES.fetch_sub(queued_free_bytes, Relaxed);
            }
            // Refill pre-warmed 4 MiB sparse files only when no unmap/free work is waiting;
            // if new work interrupts mid-refill, retain the pool so refill resumes right after.
            let mut interrupted = Vec::new();
            for weak in refill_pools.drain(..) {
                let Some(pool) = weak.upgrade() else { continue };
                let mut paused = false;
                loop {
                    if !self.state.lock().unwrap_or_else(|e| e.into_inner()).queue.is_empty() {
                        paused = true;
                        break;
                    }
                    let dir = {
                        let held = pool.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !held.prewarm_enabled || held.spares_4m.len() >= PREWARM_4M_TARGET {
                            None
                        } else {
                            held.prewarm_dir.clone()
                        }
                    };
                    let Some(dir) = dir else { break };
                    match Arena::create(&dir, CHUNK, None) {
                        Ok(arena) => {
                            let mut held = pool.state.lock().unwrap_or_else(|e| e.into_inner());
                            if held.prewarm_enabled && held.spares_4m.len() < PREWARM_4M_TARGET {
                                held.spares_4m.push(arena);
                            }
                        }
                        Err(_) => break,
                    }
                }
                if paused {
                    interrupted.push(weak);
                }
            }
            refill_pools.extend(interrupted);
            #[cfg(test)]
            for tx in fences.drain(..) {
                let _ = tx.send(());
            }
        }
    }
}

fn reap_freed_extents(freed: &mut Vec<FreedExtent>) {
    freed.sort_unstable_by_key(|f| (f.arena.id, f.offset));
    let mut i = 0;
    while i < freed.len() {
        let arena_id = freed[i].arena.id;
        let mut end = i + 1;
        while end < freed.len() && freed[end].arena.id == arena_id {
            end += 1;
        }
        let arena = freed[i].arena.clone();
        let dedicated_pool = freed[i].dedicated_pool.clone();
        let mut total_bytes = 0u64;
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for ext in &freed[i..end] {
            total_bytes += ext.rounded;
            if let Some(last) = spans.last_mut()
                && last.0 + last.1 == ext.offset
            {
                last.1 += ext.rounded;
            } else {
                spans.push((ext.offset, ext.rounded));
            }
        }
        i = end;

        // Dedicated per-shadow `>= 1 MiB` file: update pool accounting and let
        // `FILE_FLAG_DELETE_ON_CLOSE` discard all dirty cache pages instantly on
        // `CloseHandle` with zero `FSCTL_SET_ZERO_DATA` IOCTLs and zero NTFS FCB
        // contention against other live shadows.
        let Some(pool_weak) = arena.pool.as_ref() else {
            if let Some(pool) = dedicated_pool.and_then(|w| w.upgrade()) {
                let mut held = pool.state.lock().unwrap_or_else(|e| e.into_inner());
                held.dedicated_files = held.dedicated_files.saturating_sub(1);
                held.dedicated_bytes = held.dedicated_bytes.saturating_sub(arena.dedicated_bytes);
                #[cfg(test)]
                held.dedicated_paths.remove(&arena_id);
            }
            drop(arena);
            continue;
        };

        let Some(pool) = pool_weak.upgrade() else {
            continue;
        };

        // Fast path: if every remaining extent in this arena just died, unlink
        // the block under the pool lock and let `FILE_FLAG_DELETE_ON_CLOSE`
        // tear down the entire sparse file with zero `FSCTL_SET_ZERO_DATA` calls.
        let mut whole_block_dead = false;
        {
            let mut held = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = held.blocks.iter().position(|b| b.id == arena_id)
                && held.blocks[idx].live_bytes <= total_bytes
            {
                held.blocks.remove(idx);
                whole_block_dead = true;
            }
        }
        if whole_block_dead {
            drop(arena);
            continue;
        }

        // Punch zero holes outside all locks so allocation threads never stall
        // behind NTFS sparse-cluster IOCTLs.
        let mut punched = Vec::with_capacity(spans.len());
        for (off, len) in spans {
            let t0 = Instant::now();
            let ok = arena.punch_zero(off, len);
            REAPER_PUNCH_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
            if ok {
                PUNCHED_BYTES.fetch_add(len, Relaxed);
                punched.push((off, len));
            } else {
                PUNCH_FAILS.fetch_add(1, Relaxed);
            }
        }

        // Return only verified zero-punched holes to the arena's freelist.
        let mut held = pool.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = held.blocks.iter().position(|b| b.id == arena_id) {
            #[cfg(test)]
            let mut punched_in_pool = 0u64;
            let b = &mut held.blocks[idx];
            b.live_bytes = b.live_bytes.saturating_sub(total_bytes);
            for (off, len) in punched {
                b.return_free(off, len);
                #[cfg(test)]
                {
                    punched_in_pool += len;
                }
            }
            if b.live_bytes == 0 {
                held.blocks.remove(idx);
            }
            #[cfg(test)]
            {
                held.punched_bytes += punched_in_pool;
            }
        }
    }
    // Drop the batch's `Arc<Arena>` refs now that dead blocks are unlinked.
    freed.clear();
}

static REAPER: LazyLock<Arc<Reaper>> = LazyLock::new(Reaper::start);

#[inline]
fn reaper() -> &'static Arc<Reaper> {
    &REAPER
}

#[cfg(test)]
pub(super) fn flush_reaper_for_test() {
    reaper().flush();
}

fn extent(pool: &ArenaPool, dir: &Path, size: u64) -> Option<Arc<Extent>> {
    let rounded = size.checked_next_multiple_of(ALIGN)?;
    if rounded == 0 || rounded > LIMIT { return None; }

    // Dedicated sparse `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE`
    // file for every shadow >= 1 MiB: zero `held.making` serialization across
    // threads, zero shared-arena fragmentation, and zero `FSCTL_SET_ZERO_DATA`
    // NTFS FCB lock stalls on teardown. Shadows in `[1 MiB, 4 MiB]` pop a
    // pre-warmed untouched 4 MiB sparse file in < 1 us so `CreateFileW` runs
    // off critical frame threads on `victory-unmap`.
    if rounded >= DEDICATED_MIN {
        let mut popped: Option<Arena> = None;
        let mut need_refill = false;
        {
            let mut held = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let total_cap = held.dedicated_bytes
                + held.blocks.iter().filter(|b| b.arena.strong_count() > 0).map(|b| b.capacity).sum::<u64>();
            if held.retry.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
                || total_cap > LIMIT - rounded
            {
                return None;
            }
            if held.prewarm_enabled && rounded <= CHUNK {
                if held.prewarm_dir.is_none() {
                    held.prewarm_dir = Some(dir.to_path_buf());
                }
                if held.prewarm_dir.as_deref() == Some(dir) {
                    popped = held.spares_4m.pop();
                    if held.spares_4m.len() <= PREWARM_4M_TARGET / 2 {
                        need_refill = true;
                    }
                }
            }
        }
        if need_refill {
            reaper().request_refill(&pool.inner);
        }
        let arena = match popped {
            Some(mut a) => {
                // Account the actual shadow's rounded size (unused sparse tail costs 0 bytes).
                a.dedicated_bytes = rounded;
                Arc::new(a)
            }
            None => match Arena::create(dir, rounded, None) {
                Ok(a) => Arc::new(a),
                Err(e) => {
                    let mut held = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    if held.retry.is_none() { tracing::warn!(error = %e, "could not create dedicated file-backed CPU shadow"); }
                    held.retry = Some(Instant::now());
                    return None;
                }
            },
        };
        {
            let mut held = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            held.retry = None;
            held.dedicated_files += 1;
            held.dedicated_bytes += rounded;
            #[cfg(test)]
            held.dedicated_paths.insert(arena.id, arena.path.clone());
        }
        return Some(Arc::new(Extent {
            arena,
            dedicated_pool: Some(Arc::downgrade(&pool.inner)),
            offset: 0,
            rounded,
        }));
    }

    let capacity = BLOCK.max(rounded);
    let mut held = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        held.blocks.retain(|b| b.arena.strong_count() != 0);

        // Pass 1: best-fit reuse from zero-punched coalesced holes across all
        // live small arenas before advancing any bump cursor or creating a new file.
        let mut best: Option<(usize, usize, u64)> = None;
        for (bi, block) in held.blocks.iter().enumerate() {
            for (fi, &(_, len)) in block.free.iter().enumerate() {
                if len >= rounded {
                    let waste = len - rounded;
                    if best.is_none_or(|(_, _, best_waste)| waste < best_waste) {
                        best = Some((bi, fi, waste));
                        if waste == 0 {
                            break;
                        }
                    }
                }
            }
            if best.is_some_and(|(_, _, w)| w == 0) {
                break;
            }
        }
        if let Some((bi, fi, _)) = best
            && let Some(arena) = held.blocks[bi].arena.upgrade()
        {
            let block = &mut held.blocks[bi];
            let (offset, len) = block.free[fi];
            if len == rounded {
                block.free.remove(fi);
            } else {
                block.free[fi] = (offset + rounded, len - rounded);
            }
            block.live_bytes += rounded;
            return Some(Arc::new(Extent { arena, dedicated_pool: None, offset, rounded }));
        }

        // Pass 2: allocate from the untouched sparse tail of an existing small arena.
        for block in &mut held.blocks {
            if rounded <= block.capacity - block.next && let Some(arena) = block.arena.upgrade() {
                let offset = block.next;
                block.next += rounded;
                block.live_bytes += rounded;
                return Some(Arc::new(Extent { arena, dedicated_pool: None, offset, rounded }));
            }
        }

        // Pass 3: serialise creation of a new sparse small-arena file outside the lock.
        if held.making {
            held = pool.inner.ready.wait(held).unwrap_or_else(|e| e.into_inner());
            continue;
        }
        let total_cap = held.dedicated_bytes + held.blocks.iter().map(|b| b.capacity).sum::<u64>();
        if held.retry.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            || total_cap > LIMIT - capacity
        {
            return None;
        }
        held.making = true;
        drop(held);
        let made = Arena::create(dir, capacity, Some(Arc::downgrade(&pool.inner)));
        let mut held = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        held.making = false;
        let arena = match made {
            Ok(a) => Arc::new(a),
            Err(e) => {
                if held.retry.is_none() { tracing::warn!(error = %e, "could not create file-backed CPU shadow arena"); }
                held.retry = Some(Instant::now());
                pool.inner.ready.notify_all();
                return None;
            }
        };
        held.retry = None;
        held.blocks.push(Block {
            id: arena.id,
            arena: Arc::downgrade(&arena),
            capacity,
            next: rounded,
            live_bytes: rounded,
            free: Vec::new(),
            #[cfg(test)]
            path: arena.path.clone(),
        });
        pool.inner.ready.notify_all();
        return Some(Arc::new(Extent { arena, dedicated_pool: None, offset: 0, rounded }));
    }
}

/// A CPU mapping owned until its last borrower finishes, including work queued
/// on the copy threads. Remapping an extent never changes the bytes in its file.
#[derive(Clone)]
pub(crate) struct MappingLease(Arc<Mapping>);
struct Mapping {
    address: usize,
    base: u64,
    size: u64,
    last_used: AtomicU64,
    extent: Option<Arc<Extent>>,
}

impl MappingLease {
    fn open(extent: &Arc<Extent>, base: u64, size: u64) -> Option<Self> {
        let arena_offset = extent.offset + base;
        let t0 = Instant::now();
        // SAFETY: the extent belongs to this section, starts on 64 KiB and never moves.
        let address = unsafe { MapViewOfFile(extent.arena.section.as_raw_handle(), FILE_MAP_WRITE,
            (arena_offset >> 32) as u32, arena_offset as u32, size.try_into().ok()?) }.Value as usize;
        MAP_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
        if address == 0 { return None; }
        MAPPED.fetch_add(size, Relaxed);
        let stamp = CLOCK.fetch_add(1, Relaxed) + 1;
        Some(Self(Arc::new(Mapping {
            address,
            base,
            size,
            last_used: AtomicU64::new(stamp),
            extent: Some(extent.clone()),
        })))
    }

    pub(super) fn data(&self) -> *mut u8 { self.0.address as *mut u8 }
    pub(super) fn base(&self) -> usize { self.0.base as usize }
    pub(super) fn len(&self) -> usize { self.0.size as usize }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let t0 = Instant::now();
        reaper().enqueue_unmap(self.address, self.size, self.extent.take());
        UNMAP_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
    }
}

fn total_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status.dwLength` is initialised to the struct size.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    ok.then_some(status.ullTotalPhys)
}

fn parse_view_limit(raw: Option<&str>, total_ram: Option<u64>) -> u64 {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    if s.eq_ignore_ascii_case("auto") {
        const GIB: u64 = 1 << 30;
        let ram = total_ram.unwrap_or(32 * GIB);
        // Virtual views of sparse files add zero `MEM_COMMIT` (physical backing
        // is strictly governed by touched sparse pages and reclaimed via
        // `FSCTL_SET_ZERO_DATA` on drop). Keeping the VA budget well above the
        // ~1.5-2.0 GiB live working set prevents LRU eviction thrashing while
        // preserving lazy 4 MiB sub-window mapping on huge loose shadows.
        let mb = if ram < 24 * GIB {
            1024
        } else if ram <= 48 * GIB {
            8192
        } else {
            16384
        };
        return mb << 20;
    }
    s.parse::<u64>().ok().and_then(|n| n.checked_mul(1 << 20)).unwrap_or(0)
}

// `VICTORY_SHADOW_VIEW_CACHE_MB`: retain at most this much mapped capacity
// between accesses (`auto` scales 1024/8192/16384 MiB of virtual views by
// physical RAM). Defaults to `auto` in production (`0` pins each view for the
// lifetime of its shadow).
static VIEW_LIMIT: LazyLock<u64> = LazyLock::new(|| {
    let raw = std::env::var("VICTORY_SHADOW_VIEW_CACHE_MB").ok();
    let effective = raw.as_deref().or(if cfg!(test) { None } else { Some("auto") });
    parse_view_limit(effective, total_physical_ram())
});
static MAPPED: AtomicU64 = AtomicU64::new(0);
static NEXT_VIEW: AtomicU64 = AtomicU64::new(0);
static CACHE: LazyLock<Arc<Cache>> = LazyLock::new(|| Arc::new(Cache::new()));

#[inline]
fn shard_index(id: u64, key: u64) -> usize {
    let mut h = id.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ key.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 30;
    (h as usize) & (SHARDS - 1)
}

#[inline]
fn touch_hit(lease: &MappingLease) {
    let h = HITS.fetch_add(1, Relaxed);
    let cur = if h & 63 == 0 {
        CLOCK.fetch_add(1, Relaxed) + 1
    } else {
        CLOCK.load(Relaxed)
    };
    if lease.0.last_used.load(Relaxed) != cur {
        lease.0.last_used.store(cur, Relaxed);
    }
}

#[derive(Default)]
struct Shard {
    entries: HashMap<(u64, u64), MappingLease>,
    bytes: u64,
}

impl Shard {
    fn remove_key(&mut self, full_key: (u64, u64), total: &AtomicU64) -> Option<MappingLease> {
        let lease = self.entries.remove(&full_key)?;
        self.bytes -= lease.0.size;
        total.fetch_sub(lease.0.size, Relaxed);
        Some(lease)
    }

    fn evict_oldest(&mut self, skip: Option<(u64, u64)>, total: &AtomicU64) -> Option<MappingLease> {
        let victim = self
            .entries
            .iter()
            .filter(|&(&k, _)| Some(k) != skip)
            .min_by_key(|(_, lease)| lease.0.last_used.load(Relaxed))
            .map(|(&k, _)| k)?;
        EVICTIONS.fetch_add(1, Relaxed);
        self.remove_key(victim, total)
    }
}

struct Cache {
    shards: [RwLock<Shard>; SHARDS],
    cached_bytes: AtomicU64,
}

impl Cache {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(Shard::default())),
            cached_bytes: AtomicU64::new(0),
        }
    }

    fn bytes(&self) -> u64 {
        self.cached_bytes.load(Relaxed)
    }

    fn remove_view_keys(&self, id: u64, keys: &mut HashSet<u64>) {
        let mut expired = Vec::new();
        for key in keys.drain() {
            let shard = &self.shards[shard_index(id, key)];
            let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
            if let Some(lease) = guard.remove_key((id, key), &self.cached_bytes) {
                expired.push(lease);
            }
        }
        // Drop leases outside all shard locks; `Mapping::drop` hands unmapping
        // asynchronously to `victory-unmap`.
        drop(expired);
    }

    fn trim_over_limit(&self, limit: u64, start_shard: usize, skip: (u64, u64), expired: &mut Vec<MappingLease>) {
        while self.cached_bytes.load(Relaxed) > limit {
            let mut evicted_any = false;
            for step in 1..=SHARDS {
                if self.cached_bytes.load(Relaxed) <= limit {
                    return;
                }
                let idx = (start_shard + step) & (SHARDS - 1);
                let mut guard = self.shards[idx].write().unwrap_or_else(|e| e.into_inner());
                if guard.entries.is_empty() {
                    continue;
                }
                if let Some(lease) = guard.evict_oldest(Some(skip), &self.cached_bytes) {
                    expired.push(lease);
                    evicted_any = true;
                }
            }
            if !evicted_any {
                break;
            }
        }
    }
}

pub(super) struct View {
    extent: Arc<Extent>,
    size: u64,
    id: u64,
    pinned: Option<MappingLease>,
    cache: Arc<Cache>,
    limit: u64,
    keys: Mutex<HashSet<u64>>,
}

impl View {
    fn map(pool: &ArenaPool, dir: &Path, size: u64) -> Option<Self> {
        Self::map_in(pool, dir, size, *VIEW_LIMIT, CACHE.clone())
    }

    fn map_in(pool: &ArenaPool, dir: &Path, size: u64, limit: u64, cache: Arc<Cache>) -> Option<Self> {
        let extent = extent(pool, dir, size)?;
        let pinned = if limit == 0 { Some(MappingLease::open(&extent, 0, size)?) } else { None };
        LIVE.fetch_add(size, Relaxed);
        let view = Self {
            extent,
            size,
            pinned,
            id: NEXT_VIEW.fetch_add(1, Relaxed),
            cache,
            limit,
            keys: Mutex::new(HashSet::new()),
        };
        // Failure before publication takes the existing alternate backing path.
        // Probe only the first chunk so large views never bypass the cache on creation.
        if limit != 0 {
            view.try_lease_range(0, size.min(CHUNK))?;
        }
        Some(view)
    }

    fn try_lease_range(&self, offset: u64, len: u64) -> Option<MappingLease> {
        if let Some(pinned) = &self.pinned {
            return Some(pinned.clone());
        }
        if self.size == 0 {
            return None;
        }
        let off = offset.min(self.size.saturating_sub(1));
        let end = offset.saturating_add(len).min(self.size).max(off + 1).min(self.size);
        let chunk_idx = off / CHUNK;
        let chunk_base = chunk_idx * CHUNK;
        let chunk_end = (chunk_base + CHUNK).min(self.size);
        let (key, win_base, win_size) = if end <= chunk_end {
            (chunk_idx, chunk_base, chunk_end - chunk_base)
        } else {
            let win_base = off & !(ALIGN - 1);
            let win_end = end.next_multiple_of(ALIGN).min(self.size);
            let win_size = win_end - win_base;
            (SPAN_TAG | (win_base / ALIGN), win_base, win_size)
        };

        let s_idx = shard_index(self.id, key);
        let shard = &self.cache.shards[s_idx];
        {
            let guard = shard.read().unwrap_or_else(|e| e.into_inner());
            if let Some(lease) = guard.entries.get(&(self.id, key))
                && lease.0.base <= off
                && end <= lease.0.base + lease.0.size
            {
                touch_hit(lease);
                return Some(lease.clone());
            }
        }

        CACHE_MISSES.fetch_add(1, Relaxed);
        let mapped = MappingLease::open(&self.extent, win_base, win_size)?;
        if win_size > self.limit {
            OVERSIZE_BYPASSES.fetch_add(1, Relaxed);
            return Some(mapped);
        }

        let shard_target = (self.limit / SHARDS as u64).max(CHUNK.min(self.limit));
        let mut expired = Vec::new();
        let inserted = {
            let mut guard = shard.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.entries.get(&(self.id, key))
                && existing.0.base <= off
                && end <= existing.0.base + existing.0.size
            {
                touch_hit(existing);
                let found = existing.clone();
                drop(guard);
                drop(mapped);
                return Some(found);
            }
            if let Some(prev) = guard.remove_key((self.id, key), &self.cache.cached_bytes) {
                expired.push(prev);
            }
            // Only enforce the per-shard target for spans that fit within a
            // single shard (`win_size <= shard_target`); an oversize multi-chunk
            // span (`> shard_target`) must not wipe every other cached entry in
            // its shard while global `cached_bytes` is still well under `self.limit`.
            while !guard.entries.is_empty()
                && (self.cache.cached_bytes.load(Relaxed) + win_size > self.limit
                    || (win_size <= shard_target && guard.bytes + win_size > shard_target))
            {
                let Some(lease) = guard.evict_oldest(None, &self.cache.cached_bytes) else {
                    break;
                };
                expired.push(lease);
            }
            guard.bytes += win_size;
            self.cache.cached_bytes.fetch_add(win_size, Relaxed);
            guard.entries.insert((self.id, key), mapped.clone());
            true
        };
        if inserted {
            self.keys.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
        }
        if self.cache.cached_bytes.load(Relaxed) > self.limit {
            self.cache.trim_over_limit(self.limit, s_idx, (self.id, key), &mut expired);
        }
        drop(expired);
        Some(mapped)
    }

    #[inline]
    pub(super) fn pinned_ptr(&self) -> Option<(usize, usize)> {
        self.pinned.as_ref().map(|p| (p.data() as usize, p.len()))
    }

    #[cfg(any(test, feature = "diagnostics"))]
    pub(super) fn lease(&self) -> MappingLease {
        self.lease_range(0, self.size)
    }

    pub(super) fn lease_range(&self, offset: u64, len: u64) -> MappingLease {
        self.try_lease_range(offset, len).unwrap_or_else(|| crate::host::fail(format_args!("cannot map the CPU mirror's existing backing file: {}", io::Error::last_os_error())))
    }

    #[cfg(test)]
    pub(super) fn for_test(dir: &Path, size: u64) -> Option<Self> {
        Self::map(&ArenaPool::default(), dir, size)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if self.pinned.is_none() {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            self.cache.remove_view_keys(self.id, &mut keys);
        }
        LIVE.fetch_sub(self.size, Relaxed);
    }
}

pub(super) fn allocate(size: u64) -> Option<View> {
    if size < MIN { return None; }
    let found = DIR.get().and_then(|dir| View::map(&POOL, dir, size));
    if found.is_none() { MISSES.fetch_add(1, Relaxed); }
    found
}

/// Trims cached file-backed CPU shadow views down to `target_bytes` under host
/// physical RAM pressure (e.g. after repeated save reloads when mapped sparse
/// views ballooned to ~5 GiB and starved the process working set).
pub(super) fn trim_to(target_bytes: u64) {
    if CACHE.bytes() <= target_bytes {
        return;
    }
    let mut expired = Vec::new();
    CACHE.trim_over_limit(target_bytes, 0, (u64::MAX, u64::MAX), &mut expired);
    drop(expired);
}

/// Lock-free `(live_bytes, mapped_bytes)` for the F3 HUD.
pub(crate) fn hud_bytes() -> (u64, u64) {
    (LIVE.load(Relaxed), MAPPED.load(Relaxed))
}

pub(super) fn report() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 5000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() { return; }
    let st = POOL.stats();
    let hits = HITS.swap(0, Relaxed);
    let misses = CACHE_MISSES.swap(0, Relaxed);
    let oversize_bypasses = OVERSIZE_BYPASSES.swap(0, Relaxed);
    let evictions = EVICTIONS.swap(0, Relaxed);
    let map_ms = MAP_NS.swap(0, Relaxed) as f64 / 1_000_000.0;
    let unmap_ms = UNMAP_NS.swap(0, Relaxed) as f64 / 1_000_000.0;
    let reap_unmap_ms = REAPER_UNMAP_NS.swap(0, Relaxed) as f64 / 1_000_000.0;
    let reap_punch_ms = REAPER_PUNCH_NS.swap(0, Relaxed) as f64 / 1_000_000.0;
    let punched_mb = PUNCHED_BYTES.swap(0, Relaxed) >> 20;
    let punch_fails = PUNCH_FAILS.load(Relaxed);
    let pending_reap_mb = PENDING_REAP_BYTES.load(Relaxed) >> 20;
    let total = hits + misses;
    let hit_pct = if total == 0 { 100.0 } else { hits as f64 * 100.0 / total as f64 };
    tracing::info!(
        live_mb = LIVE.load(Relaxed) >> 20,
        mapped_mb = MAPPED.load(Relaxed) >> 20,
        cached_mb = CACHE.bytes() >> 20,
        limit_mb = *VIEW_LIMIT >> 20,
        hits,
        misses,
        oversize_bypasses,
        evictions,
        hit_pct = format_args!("{hit_pct:.1}"),
        map_ms = format_args!("{map_ms:.1}"),
        unmap_ms = format_args!("{unmap_ms:.1}"),
        reap_unmap_ms = format_args!("{reap_unmap_ms:.1}"),
        reap_punch_ms = format_args!("{reap_punch_ms:.1}"),
        punched_mb,
        punch_fails,
        pending_reap_mb,
        arenas = st.arenas,
        dedicated_files = st.dedicated_files,
        file_capacity_mb = st.capacity_bytes >> 20,
        assigned_mb = st.assigned_bytes >> 20,
        free_holes_mb = st.free_bytes >> 20,
        high_water_mb = st.high_water_bytes >> 20,
        fallbacks = MISSES.load(Relaxed),
        "file-backed CPU shadow views"
    );
}

#[cfg(test)]
#[path = "../../tests/unit/shadow/file_cpu.rs"]
mod tests;
