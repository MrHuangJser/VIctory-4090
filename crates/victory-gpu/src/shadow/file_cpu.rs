//! Stable file-backed views for the CPU sides of two-sided shadows. The GPU
//! still reads each submission's immutable upload snapshot. The file is never
//! imported into D3D12. Nothing here copies title bytes or adds traffic on the bus.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
use windows_sys::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};

const ALIGN: u64 = 64 << 10; // Windows file-view offset granularity
const CHUNK: u64 = 4 << 20; // 4 MiB sub-window chunk for large shadows
pub(super) const CHUNK_BYTES: usize = CHUNK as usize;
const SPAN_TAG: u64 = 1u64 << 63;
const SHARDS: usize = 16;
const BLOCK: u64 = 256 << 20;
const LIMIT: u64 = 16 << 30;
const MIN: u64 = 64 << 10;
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
static CLOCK: AtomicU64 = AtomicU64::new(1);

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
    base: u64,
    size: u64,
    last_used: AtomicU64,
    _arena: Arc<Arena>,
}

impl MappingLease {
    fn open(arena: &Arc<Arena>, arena_offset: u64, base: u64, size: u64) -> Option<Self> {
        let t0 = Instant::now();
        // SAFETY: the extent belongs to this section, starts on 64 KiB and never moves.
        let address = unsafe { MapViewOfFile(arena.section.as_raw_handle(), FILE_MAP_WRITE,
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
            _arena: arena.clone(),
        })))
    }

    pub(super) fn data(&self) -> *mut u8 { self.0.address as *mut u8 }
    pub(super) fn base(&self) -> usize { self.0.base as usize }
    pub(super) fn len(&self) -> usize { self.0.size as usize }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let t0 = Instant::now();
        // SAFETY: all outstanding leases for this view have been released.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.address as *mut _ }); }
        UNMAP_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
        MAPPED.fetch_sub(self.size, Relaxed);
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
        let mb = if ram < 24 * GIB {
            512
        } else if ram <= 48 * GIB {
            1536
        } else {
            3072
        };
        return mb << 20;
    }
    s.parse::<u64>().ok().and_then(|n| n.checked_mul(1 << 20)).unwrap_or(0)
}

// `VICTORY_SHADOW_VIEW_CACHE_MB`: retain at most this much mapped capacity
// between accesses (`auto` scales 512/1536/3072 MiB of virtual views by
// physical RAM). Unset or zero pins each view for the lifetime of its shadow.
static VIEW_LIMIT: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    let raw = std::env::var("VICTORY_SHADOW_VIEW_CACHE_MB").ok();
    parse_view_limit(raw.as_deref(), total_physical_ram())
});
static MAPPED: AtomicU64 = AtomicU64::new(0);
static NEXT_VIEW: AtomicU64 = AtomicU64::new(0);
static CACHE: std::sync::LazyLock<Arc<Cache>> = std::sync::LazyLock::new(|| Arc::new(Cache::new()));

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
        // Drop leases outside all shard locks so `UnmapViewOfFile` never blocks readers.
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
    arena: Arc<Arena>,
    offset: u64,
    size: u64,
    id: u64,
    pinned: Option<MappingLease>,
    cache: Arc<Cache>,
    limit: u64,
    keys: Mutex<HashSet<u64>>,
}

impl View {
    fn map(pool: &Mutex<Pool>, dir: &Path, size: u64) -> Option<Self> {
        Self::map_in(pool, dir, size, *VIEW_LIMIT, CACHE.clone())
    }

    fn map_in(pool: &Mutex<Pool>, dir: &Path, size: u64, limit: u64, cache: Arc<Cache>) -> Option<Self> {
        let (arena, offset) = extent(pool, dir, size)?;
        let pinned = if limit == 0 { Some(MappingLease::open(&arena, offset, 0, size)?) } else { None };
        LIVE.fetch_add(size, Relaxed);
        let view = Self {
            arena,
            offset,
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
        let mapped = MappingLease::open(&self.arena, self.offset + win_base, win_base, win_size)?;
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
            while !guard.entries.is_empty()
                && (guard.bytes + win_size > shard_target
                    || self.cache.cached_bytes.load(Relaxed) + win_size > self.limit)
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
        Self::map(&Mutex::new(Pool::default()), dir, size)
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
    let hits = HITS.swap(0, Relaxed);
    let misses = CACHE_MISSES.swap(0, Relaxed);
    let oversize_bypasses = OVERSIZE_BYPASSES.swap(0, Relaxed);
    let evictions = EVICTIONS.swap(0, Relaxed);
    let map_ms = MAP_NS.swap(0, Relaxed) as f64 / 1_000_000.0;
    let unmap_ms = UNMAP_NS.swap(0, Relaxed) as f64 / 1_000_000.0;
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
        arenas,
        file_capacity_mb = capacity >> 20,
        assigned_mb = used >> 20,
        fallbacks = MISSES.load(Relaxed),
        "file-backed CPU shadow views"
    );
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
        let cache = Arc::new(Cache::new());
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
        assert_eq!(cache.bytes(), ALIGN);
        let remapped = original.lease();
        // SAFETY: same file extent at a new address. No worker access until signalled.
        unsafe {
            assert_eq!(remapped.data().add(3).read(), 91);
            remapped.data().add(9).write(27);
            assert_eq!(other.lease().data().add(3).read(), 0);
        }
        drop((original, other, remapped));
        assert_eq!(cache.bytes(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        signal.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), (91, 27));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn large_view_uses_chunked_subwindows_without_oversize_bypass() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Mutex::new(Pool::default());
        let cache = Arc::new(Cache::new());
        // 12 MiB shadow under an 8 MiB view-cache budget: whole-view mapping
        // would bypass the cache every time, whereas 4 MiB chunks stay cached.
        let size = 3 * CHUNK;
        let limit = 2 * CHUNK;
        let view = View::map_in(&pool, dir.path(), size, limit, cache.clone()).unwrap();
        assert_eq!(cache.bytes(), CHUNK);

        let before_bypass = OVERSIZE_BYPASSES.load(Relaxed);
        let c0 = view.lease_range(128, 4096);
        assert_eq!(c0.base(), 0);
        assert_eq!(c0.len(), CHUNK as usize);
        // SAFETY: offset 128 lies inside chunk 0.
        unsafe { c0.data().add(128).write(0x5A) };

        let c2 = view.lease_range(2 * CHUNK + 64, 4096);
        assert_eq!(c2.base(), (2 * CHUNK) as usize);
        assert_eq!(c2.len(), CHUNK as usize);
        // SAFETY: offset 64 lies inside chunk 2.
        unsafe { c2.data().add(64).write(0xA5) };
        assert_eq!(cache.bytes(), 2 * CHUNK);

        // Touching chunk 1 evicts the older chunk while keeping total <= limit.
        let c1 = view.lease_range(CHUNK + 32, 4096);
        assert_eq!(c1.base(), CHUNK as usize);
        assert!(cache.bytes() <= limit);
        assert_eq!(OVERSIZE_BYPASSES.load(Relaxed), before_bypass);

        // Re-reading chunk 0 and chunk 2 preserves written bytes across remaps.
        let r0 = view.lease_range(128, 4096);
        let r2 = view.lease_range(2 * CHUNK + 64, 4096);
        // SAFETY: offsets lie inside the mapped chunks.
        unsafe {
            assert_eq!(r0.data().add(128).read(), 0x5A);
            assert_eq!(r2.data().add(64).read(), 0xA5);
        }
        drop((c0, c1, c2, r0, r2, view));
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn parse_view_limit_handles_auto_numeric_and_unset() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(parse_view_limit(None, Some(32 * GIB)), 0);
        assert_eq!(parse_view_limit(Some("0"), Some(32 * GIB)), 0);
        assert_eq!(parse_view_limit(Some("64"), Some(32 * GIB)), 64 * MIB);
        assert_eq!(parse_view_limit(Some("auto"), Some(16 * GIB)), 512 * MIB);
        assert_eq!(parse_view_limit(Some("AUTO"), Some(32 * GIB)), 1536 * MIB);
        assert_eq!(parse_view_limit(Some("auto"), Some(64 * GIB)), 3072 * MIB);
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
