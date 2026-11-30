//! Stable file-backed views for the CPU sides of two-sided shadows. The GPU
//! still reads each submission's immutable upload snapshot. The file is never
//! imported into D3D12. Nothing here copies title bytes or adds traffic on the bus.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};

const ALIGN: u64 = 64 << 10; // Windows file-view offset granularity
const BLOCK: u64 = 256 << 20;
const LIMIT: u64 = 16 << 30;
const MIN: u64 = 256 << 10;
static DIR: OnceLock<PathBuf> = OnceLock::new();
static FILE_ID: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

pub(super) fn set_dir(dir: PathBuf) {
    let _ = DIR.set(dir);
}

struct Arena {
    section: OwnedHandle,
    // Closed after every mapped view and the section have gone.
    _file: File,
}

impl Arena {
    fn create(dir: &Path, capacity: u64) -> io::Result<Self> {
        let id = FILE_ID.fetch_add(1, Relaxed);
        let path = dir.join(format!("shadow-{}-{id}.tmp", std::process::id()));
        let file = OpenOptions::new().create_new(true).read(true).write(true).share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(path)?;
        // FSCTL_SET_SPARSE accepts no input or output buffer. Empty ranges
        // of the new file read as zero. The filesystem provides the backing
        // for touched pages, so the mapping needs no pagefile reservation.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DeviceIoControl(file: *mut core::ffi::c_void, code: u32, input: *const u8, input_size: u32,
                output: *mut u8, output_size: u32, bytes: *mut u32, overlapped: *mut core::ffi::c_void) -> i32;
        }
        let mut returned = 0;
        // SAFETY: an exclusively owned, writable, synchronous file; returned is writable.
        if unsafe { DeviceIoControl(file.as_raw_handle(), 0x900c4, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        file.set_len(capacity)?;
        // SAFETY: the file has the full mapping length. A null name creates a private section.
        let raw = unsafe { CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READWRITE, 0, 0, std::ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileMappingW transferred ownership of the new handle.
        Ok(Self { section: unsafe { OwnedHandle::from_raw_handle(raw) }, _file: file })
    }
}

struct Block {
    arena: Weak<Arena>,
    capacity: u64,
    next: u64,
}

#[derive(Default)]
struct Pool {
    blocks: Vec<Block>,
    making: bool,
    retry: Option<Instant>,
}

// Allocation threads reserve disjoint extents under this lock. File creation,
// section mapping, unmapping and final handle release take place outside it.
static POOL: Mutex<Pool> = Mutex::new(Pool { blocks: Vec::new(), making: false, retry: None });

fn extent(pool: &Mutex<Pool>, dir: &Path, size: u64) -> Option<(Arc<Arena>, u64)> {
    let rounded = size.checked_next_multiple_of(ALIGN)?;
    if rounded == 0 || rounded > LIMIT { return None; }
    let capacity = BLOCK.max(rounded);
    let mut held = pool.lock().unwrap_or_else(|e| e.into_inner());
    held.blocks.retain(|b| b.arena.strong_count() != 0);
    for block in &mut held.blocks {
        if rounded <= block.capacity - block.next && let Some(arena) = block.arena.upgrade() {
            let offset = block.next;
            block.next += rounded;
            return Some((arena, offset));
        }
    }
    // A whole block disappears when its last shadow drops. Within a live
    // block an old extent is never reused: a fresh twin starts entirely zero.
    if held.making || held.retry.is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        || held.blocks.iter().map(|b| b.capacity).sum::<u64>() > LIMIT - capacity {
        return None;
    }
    held.making = true;
    drop(held);
    let made = Arena::create(dir, capacity);
    let mut held = pool.lock().unwrap_or_else(|e| e.into_inner());
    held.making = false;
    let arena = match made {
        Ok(a) => Arc::new(a),
        Err(e) => {
            if held.retry.is_none() { tracing::warn!(error = %e, "could not create file-backed CPU shadow arena"); }
            held.retry = Some(Instant::now());
            return None;
        }
    };
    held.retry = None;
    held.blocks.push(Block { arena: Arc::downgrade(&arena), capacity, next: rounded });
    Some((arena, 0))
}

/// A CPU mapping owned until its last borrower finishes, including work queued
/// on the copy threads. Remapping an extent never changes the bytes in its file.
#[derive(Clone)]
pub(crate) struct MappingLease(Arc<Mapping>);
struct Mapping {
    address: usize,
    size: u64,
    _arena: Arc<Arena>,
}

impl MappingLease {
    fn open(arena: &Arc<Arena>, offset: u64, size: u64) -> Option<Self> {
        // SAFETY: the extent belongs to this section, starts on 64 KiB and never moves.
        let address = unsafe { MapViewOfFile(arena.section.as_raw_handle(), FILE_MAP_WRITE,
            (offset >> 32) as u32, offset as u32, size.try_into().ok()?) }.Value as usize;
        if address == 0 { return None; }
        MAPPED.fetch_add(size, Relaxed);
        Some(Self(Arc::new(Mapping { address, size, _arena: arena.clone() })))
    }

    pub(super) fn data(&self) -> *mut u8 { self.0.address as *mut u8 }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: all outstanding leases for this view have been released.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.address as *mut _ }); }
        MAPPED.fetch_sub(self.size, Relaxed);
    }
}

// `VICTORY_SHADOW_VIEW_CACHE_MB`: retain at most this much mapped capacity
// between accesses. Unset or zero pins each view for the lifetime of its shadow.
static VIEW_LIMIT: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    std::env::var("VICTORY_SHADOW_VIEW_CACHE_MB").ok().and_then(|s| s.trim().parse::<u64>().ok())
        .and_then(|n| n.checked_mul(1 << 20)).unwrap_or(0)
});
static MAPPED: AtomicU64 = AtomicU64::new(0);
static NEXT_VIEW: AtomicU64 = AtomicU64::new(0);
static CACHE: std::sync::LazyLock<Arc<Mutex<Cache>>> = std::sync::LazyLock::new(Arc::default);

#[derive(Default)]
struct Cache {
    // Monotonic use stamps keep lookup and oldest-first eviction logarithmic.
    stamps: std::collections::HashMap<u64, u64>,
    entries: std::collections::BTreeMap<u64, (u64, MappingLease)>,
    clock: u64,
    bytes: u64,
}

impl Cache {
    fn remove(&mut self, id: u64) -> Option<MappingLease> {
        let stamp = self.stamps.remove(&id)?;
        let (_, lease) = self.entries.remove(&stamp).expect("a cached view has a mapping");
        self.bytes -= lease.0.size;
        Some(lease)
    }

    fn insert(&mut self, id: u64, lease: MappingLease) {
        self.clock += 1;
        self.bytes += lease.0.size;
        self.stamps.insert(id, self.clock);
        self.entries.insert(self.clock, (id, lease));
    }

    fn take(&mut self, id: u64) -> Option<MappingLease> {
        let lease = self.remove(id)?;
        self.insert(id, lease.clone());
        Some(lease)
    }
}

pub(super) struct View {
    arena: Arc<Arena>,
    offset: u64,
    size: u64,
    id: u64,
    pinned: Option<MappingLease>,
    cache: Arc<Mutex<Cache>>,
    limit: u64,
}

impl View {
    fn map(pool: &Mutex<Pool>, dir: &Path, size: u64) -> Option<Self> {
        Self::map_in(pool, dir, size, *VIEW_LIMIT, CACHE.clone())
    }

    fn map_in(pool: &Mutex<Pool>, dir: &Path, size: u64, limit: u64, cache: Arc<Mutex<Cache>>) -> Option<Self> {
        let (arena, offset) = extent(pool, dir, size)?;
        let pinned = if limit == 0 { Some(MappingLease::open(&arena, offset, size)?) } else { None };
        LIVE.fetch_add(size, Relaxed);
        let view = Self { arena, offset, size, pinned, id: NEXT_VIEW.fetch_add(1, Relaxed), cache, limit };
        // Failure before publication takes the existing alternate backing path.
        if limit != 0 { view.try_lease()?; }
        Some(view)
    }

    fn try_lease(&self) -> Option<MappingLease> {
        if let Some(pinned) = &self.pinned { return Some(pinned.clone()); }
        let lock = || self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lease) = lock().take(self.id) { return Some(lease); }
        let mapped = MappingLease::open(&self.arena, self.offset, self.size)?;
        if self.size > self.limit { return Some(mapped); }
        let mut cache = lock();
        if let Some(lease) = cache.take(self.id) { return Some(lease); }
        let mut expired = Vec::new();
        while cache.bytes > self.limit - self.size {
            let id = cache.entries.first_key_value().expect("nonempty view cache").1.0;
            expired.push(cache.remove(id).unwrap());
        }
        cache.insert(self.id, mapped.clone());
        drop(cache);
        drop(expired);
        Some(mapped)
    }

    pub(super) fn lease(&self) -> MappingLease {
        self.try_lease().unwrap_or_else(|| crate::host::fail(format_args!("cannot map the CPU mirror's existing backing file: {}", io::Error::last_os_error())))
    }

    #[cfg(test)]
    pub(super) fn for_test(dir: &Path, size: u64) -> Option<Self> {
        Self::map(&Mutex::new(Pool::default()), dir, size)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if self.pinned.is_none() {
            let removed = self.cache.lock().unwrap_or_else(|e| e.into_inner()).remove(self.id);
            drop(removed);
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

pub(super) fn report() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 5000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() { return; }
    let held = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let (mut arenas, mut capacity, mut used) = (0, 0, 0);
    for b in held.blocks.iter().filter(|b| b.arena.strong_count() > 0) {
        arenas += 1;
        capacity += b.capacity;
        used += b.next;
    }
    drop(held);
    let cached = CACHE.lock().unwrap_or_else(|e| e.into_inner()).bytes;
    tracing::info!(live_bytes = LIVE.load(Relaxed), mapped_bytes = MAPPED.load(Relaxed), cached_bytes = cached,
        view_cache_limit_bytes = *VIEW_LIMIT, arenas, file_capacity_bytes = capacity,
        assigned_or_spent_bytes = used, fallbacks = MISSES.load(Relaxed), "file-backed CPU shadow views");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A send holds its lease after eviction and after the originating shadow
    /// is released. A remap aliases the same extent, including earlier writes.
    #[test]
    fn a_queued_worker_keeps_the_evicted_mapping_across_reset() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Mutex::new(Pool::default());
        let cache = Arc::new(Mutex::new(Cache::default()));
        let map = || View::map_in(&pool, dir.path(), ALIGN, ALIGN, cache.clone()).unwrap();
        let original = map();
        let send = original.lease();
        // SAFETY: only this thread uses these bytes until the signal below.
        unsafe { send.data().add(3).write(91) };
        let (signal, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait.recv().unwrap();
            // SAFETY: the worker owns a lease and the reset is complete.
            unsafe { (send.data().add(3).read(), send.data().add(9).read()) }
        });
        let other = map();
        assert_eq!(cache.lock().unwrap().bytes, ALIGN);
        let remapped = original.lease();
        // SAFETY: same file extent at a new address. No worker access until signalled.
        unsafe {
            assert_eq!(remapped.data().add(3).read(), 91);
            remapped.data().add(9).write(27);
            assert_eq!(other.lease().data().add(3).read(), 0);
        }
        drop((original, other, remapped));
        assert_eq!(cache.lock().unwrap().bytes, 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        signal.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), (91, 27));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// Run alone on a disk-backed volume. Both mirrors have identical capacity
    /// and the same touched bytes. The result is a process private-commit probe;
    /// system RAM and disk traffic during gameplay are measured separately.
    #[test]
    #[ignore = "measures commit in an isolated process"]
    fn file_shadow_commit_against_private_pages() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, MEM_RELEASE, VirtualAlloc, VirtualFree};
        use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        fn private_bytes() -> u64 {
            // SAFETY: the counter buffer is zero-initializable with its full writable size.
            unsafe {
                let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
                c.cb = size_of_val(&c) as u32;
                assert_ne!(K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb), 0);
                c.PrivateUsage as u64
            }
        }
        const SIZE: usize = 128 << 20;
        let folder = tempfile::tempdir().unwrap();
        let before = private_bytes();
        let view = View::for_test(folder.path(), SIZE as u64).unwrap();
        // SAFETY: the anonymous allocation and the live file view both hold SIZE writable bytes.
        let (file, private) = unsafe {
            for offset in (0..SIZE).step_by(64 << 10) { view.lease().data().add(offset).write_volatile(7); }
            let file = private_bytes();
            let p = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).cast::<u8>();
            assert!(!p.is_null());
            for offset in (0..SIZE).step_by(64 << 10) { p.add(offset).write_volatile(7); }
            let private = private_bytes();
            assert_ne!(VirtualFree(p.cast(), 0, MEM_RELEASE), 0);
            (file, private)
        };
        eprintln!("128 MiB shadow: file view added {} KiB of private commit; private pages added {} KiB",
            file.saturating_sub(before) >> 10, private.saturating_sub(file) >> 10);
        assert!(file.saturating_sub(before) < 4 << 20);
        assert!(private.saturating_sub(file) >= (SIZE - (4 << 20)) as u64);
    }

    #[test]
    fn file_shadow_extents_stay_disjoint_and_fresh_until_the_last_owner_drops() {
        let folder = tempfile::tempdir().unwrap();
        let pool = Mutex::new(Pool::default());
        let a = View::map(&pool, folder.path(), ALIGN + 13).unwrap();
        let b = View::map(&pool, folder.path(), ALIGN).unwrap();
        // SAFETY: disjoint owned mapped views of at least the tested sizes.
        unsafe {
            a.lease().data().add(ALIGN as usize + 12).write(42);
            b.lease().data().write(73);
            assert_eq!(a.lease().data().read(), 0);
        }
        let flight = Arc::new(b);
        let snapshot = flight.clone();
        drop(a);
        let c = View::map(&pool, folder.path(), ALIGN + 13).unwrap();
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        // SAFETY: both live views remain valid, each with independent backing.
        unsafe {
            assert_eq!(c.lease().data().add(ALIGN as usize + 12).read(), 0);
            c.lease().data().write(11);
            drop(flight);
            assert_eq!(snapshot.lease().data().read(), 73);
        }
        drop(c);
        drop(snapshot);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
        assert!(extent(&pool, folder.path(), u64::MAX).is_none());
    }
}
