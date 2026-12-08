use super::*;

/// A send holds its lease after eviction and after the originating shadow
/// is released. A remap aliases the same extent, including earlier writes.
#[test]
fn a_queued_worker_keeps_the_evicted_mapping_across_reset() {
    let dir = tempfile::tempdir().unwrap();
    let pool = ArenaPool::default();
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
    let pool = ArenaPool::default();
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

#[test]
fn concurrent_allocations_share_arena_without_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Arc::new(ArenaPool::default());
    let cache = Arc::new(Cache::new());
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let dir = dir.path().to_path_buf();
            let pool = pool.clone();
            let cache = cache.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                View::map_in(&pool, &dir, ALIGN, 4 * CHUNK, cache).expect("must wait for arena, not fall back")
            })
        })
        .collect();
    let views: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let held = pool.state.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(held.blocks.len(), 1, "all 8 threads should share one newly created sparse arena");
    assert_eq!(held.blocks[0].next, 8 * ALIGN);
    drop(held);
    drop(views);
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
    let pool = ArenaPool::default();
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

#[test]
fn oversize_span_does_not_wipe_shard_entries_while_under_global_limit() {
    let folder = tempfile::tempdir().unwrap();
    let pool = ArenaPool::default();
    let cache = Arc::new(Cache::new());
    // Global limit 64 MiB -> shard_target = 64 MiB / 16 = 4 MiB (= CHUNK).
    // A 12 MiB span (> shard_target, < limit) must NOT wipe an existing 4 MiB
    // chunk in the same shard while total cached bytes (16 MiB) <= 64 MiB.
    const LIMIT: u64 = 64 << 20;
    const TOTAL: u64 = 32 << 20;
    let view = View::map_in(&pool, folder.path(), TOTAL, LIMIT, cache.clone()).unwrap();

    // Populate a 4 MiB chunk at offset 0 and request an oversize span [0, 12 MiB)
    // that hashes into the cache while plenty of global budget remains.
    let c0 = view.lease_range(0, 4096);
    assert_eq!(c0.len(), CHUNK as usize);
    assert_eq!(cache.bytes(), CHUNK);

    let big = view.lease_range(0, 12 << 20);
    assert_eq!(big.len(), 12 << 20);
    // Both the 4 MiB chunk and the 12 MiB span must remain cached (16 MiB total <= 64 MiB limit).
    assert_eq!(
        cache.bytes(),
        CHUNK + (12 << 20),
        "oversize span > shard_target must not wipe cached chunks while under global limit"
    );
    drop(c0);
    drop(big);
    drop(view);
    assert_eq!(cache.bytes(), 0);
}
