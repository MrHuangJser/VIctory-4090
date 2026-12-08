use super::*;
use std::os::windows::ffi::OsStrExt;

fn compressed_file_size(path: &Path) -> u64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCompressedFileSizeW(path: *const u16, high: *mut u32) -> u32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut high = 0u32;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `high` is writable.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == u32::MAX {
        return 0;
    }
    (u64::from(high) << 32) | u64::from(low)
}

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
    flush_reaper_for_test();
    // `worker` still holds `send` (`MappingLease`), keeping both the extent and arena alive.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    signal.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), (91, 27));
    flush_reaper_for_test();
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
    flush_reaper_for_test();
}

#[test]
fn parse_view_limit_handles_auto_numeric_and_unset() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    assert_eq!(parse_view_limit(None, Some(32 * GIB)), 0);
    assert_eq!(parse_view_limit(Some("0"), Some(32 * GIB)), 0);
    assert_eq!(parse_view_limit(Some("64"), Some(32 * GIB)), 64 * MIB);
    assert_eq!(parse_view_limit(Some("auto"), Some(16 * GIB)), 1024 * MIB);
    assert_eq!(parse_view_limit(Some("AUTO"), Some(32 * GIB)), 8192 * MIB);
    assert_eq!(parse_view_limit(Some("auto"), Some(64 * GIB)), 16384 * MIB);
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
    let held = pool.inner.state.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(held.blocks.len(), 1, "all 8 threads should share one newly created sparse arena");
    assert_eq!(held.blocks[0].next, 8 * ALIGN);
    drop(held);
    drop(views);
    flush_reaper_for_test();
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
    drop(view);
    flush_reaper_for_test();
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
    flush_reaper_for_test();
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
    flush_reaper_for_test();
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
    flush_reaper_for_test();
}

/// Tier 1 (M1): pinning 1 small view inside a 16 MiB small-shadow arena while
/// churning 10 rounds of 30 × 512 KiB views must stay within 1 single arena,
/// hand out 100% zeroed reused extents, and release NTFS sparse clusters back
/// to the OS.
#[test]
fn punches_holes_and_reuses_extents_within_single_arena() {
    let dir = tempfile::tempdir().unwrap();
    let pool = ArenaPool::default();
    let cache = Arc::new(Cache::new());
    const LIMIT: u64 = 8192 << 20;
    const SMALL_CHURN: u64 = 512 << 10; // < DEDICATED_MIN (1 MiB): shared 16 MiB arena
    const WAVE_COUNT: usize = 30; // 15 MiB + 64 KiB pinned <= 16 MiB single arena

    // One long-lived 64 KiB view pins the first small arena open across all 10 rounds.
    let pinned_small = View::map_in(&pool, dir.path(), ALIGN, LIMIT, cache.clone()).unwrap();
    {
        let lease = pinned_small.lease_range(0, ALIGN);
        // SAFETY: `lease` covers `ALIGN` writable bytes exclusively owned by this test.
        unsafe { std::ptr::write_bytes(lease.data(), 0x5A, ALIGN as usize) };
    }

    for round in 0..10u8 {
        let mut wave = Vec::with_capacity(WAVE_COUNT);
        for i in 0..WAVE_COUNT {
            let v = View::map_in(&pool, dir.path(), SMALL_CHURN, LIMIT, cache.clone()).unwrap();
            let lease = v.lease_range(0, SMALL_CHURN);
            // SAFETY: freshly allocated or hole-punched extent of `SMALL_CHURN` bytes.
            unsafe {
                let first = lease.data().read();
                let mid = lease.data().add((SMALL_CHURN / 2) as usize).read();
                let last = lease.data().add((SMALL_CHURN - 1) as usize).read();
                assert_eq!((first, mid, last), (0, 0, 0), "round {round} view {i} must start all-zero");
                let pattern = round.wrapping_mul(17).wrapping_add(i as u8).wrapping_add(1);
                for off in (0..SMALL_CHURN as usize).step_by(ALIGN as usize) {
                    lease.data().add(off).write(pattern);
                    lease.data().add(off + ALIGN as usize - 1).write(pattern ^ 0xFF);
                }
            }
            wave.push(v);
        }
        let st_peak = pool.stats();
        assert_eq!(st_peak.arenas, 1, "round {round}: must stay inside 1 small arena");
        assert_eq!(st_peak.assigned_bytes, ALIGN + WAVE_COUNT as u64 * SMALL_CHURN);
        assert!(st_peak.high_water_bytes <= ALIGN + WAVE_COUNT as u64 * SMALL_CHURN, "high-water must not drift across rounds");

        drop(wave);
        flush_reaper_for_test();

        let st_after = pool.stats();
        assert_eq!(st_after.arenas, 1, "pinned_small keeps the 1 small arena alive");
        assert_eq!(st_after.assigned_bytes, ALIGN);
        assert_eq!(st_after.high_water_bytes, ALIGN, "trailing holes must pull `next` back to ALIGN");
        assert_eq!(st_after.paths.len(), 1);
        let on_disk = compressed_file_size(&st_after.paths[0]);
        assert!(
            on_disk <= 2 * ALIGN,
            "round {round}: NTFS sparse clusters must be reclaimed after hole-punch (got {} KiB)",
            on_disk >> 10
        );
    }

    // Verify `pinned_small`'s bytes remained completely intact across 10 rounds of neighbor punches.
    {
        let lease = pinned_small.lease_range(0, ALIGN);
        // SAFETY: `lease` covers `ALIGN` bytes of `pinned_small`.
        unsafe {
            assert_eq!(lease.data().read(), 0x5A);
            assert_eq!(lease.data().add(ALIGN as usize - 1).read(), 0x5A);
        }
    }
    drop(pinned_small);
    flush_reaper_for_test();
    assert_eq!(pool.stats().arenas, 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Tier 1 (M1-v2): shadows >= 1 MiB own dedicated `FILE_FLAG_DELETE_ON_CLOSE`
/// sparse files so releasing them reclaims 100% of NTFS backing via `CloseHandle`
/// with zero `FSCTL_SET_ZERO_DATA` IOCTLs and zero NTFS FCB contention.
#[test]
fn dedicated_large_views_reclaim_via_delete_on_close_with_zero_punch_ioctls() {
    let dir = tempfile::tempdir().unwrap();
    let pool = ArenaPool::default();
    let cache = Arc::new(Cache::new());
    const LIMIT: u64 = 8192 << 20;

    let mut views = Vec::new();
    for i in 0..8u8 {
        let v = View::map_in(&pool, dir.path(), 4 << 20, LIMIT, cache.clone()).unwrap();
        let lease = v.lease_range(0, 4 << 20);
        // SAFETY: `lease` owns 4 MiB writable bytes.
        unsafe { std::ptr::write_bytes(lease.data(), i + 1, 4 << 20) };
        views.push(v);
    }
    let st_live = pool.stats();
    assert_eq!(st_live.arenas, 0, ">= 1 MiB views must use dedicated files, not shared small arenas");
    assert_eq!(st_live.dedicated_files, 8);
    assert_eq!(st_live.assigned_bytes, 32 << 20);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 8);

    drop(views);
    flush_reaper_for_test();
    let st_after = pool.stats();
    assert_eq!(st_after.dedicated_files, 0);
    assert_eq!(st_after.assigned_bytes, 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert_eq!(
        st_after.punched_bytes,
        0,
        "dedicated >= 1 MiB views must reclaim via DELETE_ON_CLOSE with zero FSCTL_SET_ZERO_DATA IOCTLs"
    );
}

#[test]
fn prewarm_pool_hands_out_4m_sparse_files_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let pool = ArenaPool::with_prewarm();
    let cache = Arc::new(Cache::new());
    const LIMIT: u64 = 8192 << 20;

    // First 2 MiB allocation triggers background pre-warm of 4 MiB spares.
    let seed = View::map_in(&pool, dir.path(), 2 << 20, LIMIT, cache.clone()).unwrap();
    // Flush until `victory-unmap` finishes refilling (may pause briefly if sibling tests enqueue unmaps).
    for _ in 0..8 {
        flush_reaper_for_test();
        if pool.inner.state.lock().unwrap_or_else(|e| e.into_inner()).spares_4m.len() >= PREWARM_4M_TARGET / 2 {
            break;
        }
    }
    assert!(
        pool.inner.state.lock().unwrap_or_else(|e| e.into_inner()).spares_4m.len() >= PREWARM_4M_TARGET / 2,
        "victory-unmap must pre-warm 4 MiB sparse files in the background"
    );

    // Burst of 16 × 4 MiB views pops straight from `spares_4m` in microseconds.
    let t0 = Instant::now();
    let mut views = Vec::with_capacity(16);
    for _ in 0..16 {
        views.push(View::map_in(&pool, dir.path(), CHUNK, LIMIT, cache.clone()).unwrap());
    }
    let burst_ms = t0.elapsed().as_secs_f64() * 1e3;
    assert!(burst_ms < 25.0, "16 pre-warmed 4 MiB views should allocate fast, took {burst_ms:.2} ms");

    drop(views);
    drop(seed);
    flush_reaper_for_test();
    pool.clear_spares();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Tier 1 (M2): dropping 500 views hands `UnmapViewOfFile` + hole-punching to
/// `victory-unmap` without stalling the caller thread and drains cleanly to 0.
#[test]
fn async_unmap_reaper_never_blocks_caller_and_drains_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let pool = ArenaPool::default();
    let cache = Arc::new(Cache::new());
    const LIMIT: u64 = 8192 << 20;

    let mut views = Vec::with_capacity(500);
    for i in 0..500u32 {
        let v = View::map_in(&pool, dir.path(), ALIGN, LIMIT, cache.clone()).unwrap();
        let lease = v.lease_range(0, ALIGN);
        // SAFETY: `lease` covers `ALIGN` writable bytes.
        unsafe { lease.data().write((i & 0xFF) as u8) };
        views.push(v);
    }

    let t0 = Instant::now();
    drop(views);
    let caller_drop_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cache.bytes(), 0);
    // 500 asynchronous queue pushes take well under 10 ms even in debug builds.
    assert!(
        caller_drop_ms < 50.0,
        "caller drop of 500 views took {caller_drop_ms:.2} ms (expected async handoff)"
    );

    flush_reaper_for_test();
    assert_eq!(pool.stats().arenas, 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Tier 2 (M1 + M2): offline reproduction of the 360-degree camera rotation
/// streaming churn (`800 MiB` pinned small views + 12 worker threads × 20 waves
/// of `±650 MiB` churn). Run with:
/// `cargo test --release --locked -p victory-gpu bench_file_cpu_rotation_churn -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_file_cpu_rotation_churn() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Arc::new(ArenaPool::default());
    let cache = Arc::new(Cache::new());
    const LIMIT: u64 = 8192 << 20;
    const THREADS: usize = 12;
    const WAVES: usize = 20;

    // 1. Establish 800 MiB of long-lived pinned small views (256 KiB each = 3,200 views)
    //    scattered across arenas, simulating persistent world headers/geometry.
    const PINNED_SIZE: u64 = 256 << 10;
    const PINNED_COUNT: usize = 3200;
    let mut pinned = Vec::with_capacity(PINNED_COUNT);
    for i in 0..PINNED_COUNT {
        let v = View::map_in(&pool, dir.path(), PINNED_SIZE, LIMIT, cache.clone()).unwrap();
        let lease = v.lease_range(0, PINNED_SIZE);
        // SAFETY: `lease` covers `PINNED_SIZE` writable bytes.
        unsafe { lease.data().write((i & 0xFF) as u8) };
        pinned.push(v);
    }
    let pinned_bytes = PINNED_COUNT as u64 * PINNED_SIZE;
    let evict_before = EVICTIONS.load(Relaxed);

    // 2. Run 20 streaming rotation waves across 12 concurrent worker threads:
    //    each wave allocates +648 MiB (12 threads × 27 × 2 MiB), touches dirty
    //    pages across every 64 KiB unit, then drops the entire wave.
    //    Also pin 1 small 64 KiB anchor at the peak of wave 0 so every active
    //    arena stays pinned open (exact interleaved layout from 360° rotation).
    const CHURN_SIZE: u64 = 2 << 20;
    const PER_THREAD: usize = 27; // 12 * 27 * 2 MiB = 648 MiB per wave
    let mut drop_us_all: Vec<f64> = Vec::with_capacity(WAVES * THREADS * PER_THREAD);
    let mut alloc_us_all: Vec<f64> = Vec::with_capacity(WAVES * THREADS * PER_THREAD);
    let mut peak_arenas = 0usize;
    let mut peak_ratio = 0.0f64;
    let mut work_ms = 0.0f64;
    let mut flush_ms = 0.0f64;
    let reap_unmap_before = REAPER_UNMAP_NS.load(Relaxed);
    let reap_punch_before = REAPER_PUNCH_NS.load(Relaxed);
    let punched_before = PUNCHED_BYTES.load(Relaxed);

    let wall_t0 = Instant::now();
    for wave in 0..WAVES {
        let wave_t0 = Instant::now();
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let pool = pool.clone();
            let cache = cache.clone();
            let path = dir.path().to_path_buf();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let mut local_alloc_us = Vec::with_capacity(PER_THREAD);
                let mut local_drop_us = Vec::with_capacity(PER_THREAD);
                let mut views = Vec::with_capacity(PER_THREAD);
                barrier.wait();
                for i in 0..PER_THREAD {
                    let t0 = Instant::now();
                    let v = View::map_in(&pool, &path, CHURN_SIZE, LIMIT, cache.clone()).unwrap();
                    let lease = v.lease_range(0, CHURN_SIZE);
                    local_alloc_us.push(t0.elapsed().as_secs_f64() * 1e6);
                    // Fill contiguous pages (matching real shadow memcpy traffic).
                    // SAFETY: `lease` owns `CHURN_SIZE` writable bytes.
                    unsafe {
                        let b = ((wave + tid + i) & 0xFF) as u8;
                        std::ptr::write_bytes(lease.data(), b, CHURN_SIZE as usize);
                    }
                    drop(lease);
                    views.push(v);
                }
                barrier.wait();
                for v in views {
                    let t0 = Instant::now();
                    drop(v);
                    local_drop_us.push(t0.elapsed().as_secs_f64() * 1e6);
                }
                (local_alloc_us, local_drop_us)
            }));
        }
        for h in handles {
            let (a, d) = h.join().unwrap();
            alloc_us_all.extend(a);
            drop_us_all.extend(d);
        }
        work_ms += wave_t0.elapsed().as_secs_f64() * 1e3;
        // Let the background reaper drain between rotation waves (realistic frame cadence).
        let flush_t0 = Instant::now();
        flush_reaper_for_test();
        flush_ms += flush_t0.elapsed().as_secs_f64() * 1e3;
        let st = pool.stats();
        peak_arenas = peak_arenas.max(st.arenas);
        let ratio = st.assigned_bytes as f64 / pinned_bytes as f64;
        peak_ratio = peak_ratio.max(ratio);
    }
    let total_s = wall_t0.elapsed().as_secs_f64();

    let st_end = pool.stats();
    let compressed_total: u64 = st_end.paths.iter().map(|p| compressed_file_size(p)).sum();
    let evictions = EVICTIONS.load(Relaxed).saturating_sub(evict_before);
    let reap_unmap_ms = (REAPER_UNMAP_NS.load(Relaxed) - reap_unmap_before) as f64 / 1e6;
    let reap_punch_ms = (REAPER_PUNCH_NS.load(Relaxed) - reap_punch_before) as f64 / 1e6;
    let punched_mb = (PUNCHED_BYTES.load(Relaxed) - punched_before) >> 20;
    alloc_us_all.sort_by(|a, b| a.total_cmp(b));
    drop_us_all.sort_by(|a, b| a.total_cmp(b));
    let pct = |v: &[f64], p: f64| v[((v.len().saturating_sub(1)) as f64 * p) as usize];

    eprintln!(
        "bench_file_cpu_rotation_churn ({WAVES} waves x 648 MiB + 800 MiB pinned in {total_s:.2}s):\n  \
         arenas={} (peak={}) capacity={} MiB assigned={} MiB high_water={} MiB live={} MiB\n  \
         assigned/live={:.3}x (peak={:.3}x) compressed_on_disk={} MiB evictions={}\n  \
         phases: work={work_ms:.1}ms flush={flush_ms:.1}ms (reap_unmap={reap_unmap_ms:.1}ms reap_punch={reap_punch_ms:.1}ms punched={punched_mb}MiB)\n  \
         caller alloc: p50={:.1} us p99={:.1} us | caller drop: p50={:.1} us p99={:.1} us max={:.1} us",
        st_end.arenas,
        peak_arenas,
        st_end.capacity_bytes >> 20,
        st_end.assigned_bytes >> 20,
        st_end.high_water_bytes >> 20,
        pinned_bytes >> 20,
        st_end.assigned_bytes as f64 / pinned_bytes as f64,
        peak_ratio,
        compressed_total >> 20,
        evictions,
        pct(&alloc_us_all, 0.50),
        pct(&alloc_us_all, 0.99),
        pct(&drop_us_all, 0.50),
        pct(&drop_us_all, 0.99),
        pct(&drop_us_all, 1.00),
    );

    assert_eq!(evictions, 0, "must have zero view-cache evictions under 8 GiB auto cap");
    assert!(
        (st_end.assigned_bytes as f64 / pinned_bytes as f64) <= 1.15,
        "assigned/live fragmentation must stay <= 1.15x"
    );
    assert!(
        pct(&drop_us_all, 0.99) < 200.0,
        "caller drop p99 must stay < 200 us (0.2 ms), got {:.1} us",
        pct(&drop_us_all, 0.99)
    );

    drop(pinned);
    flush_reaper_for_test();
    assert_eq!(pool.stats().arenas, 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Tier 2 (M1 + M2 + M5): synthetic 32 GiB RAM cliff simulator.
/// Dynamically pins a `VirtualAlloc(MEM_COMMIT)` RAM balloon to squeeze
/// system `ullAvailPhys` down to ~2.2 GiB (matching live 29.5 GB commit on
/// a 32 GiB host), verifies `ram_watermark()` enters `MemoryZone::Red`, runs
/// multi-threaded `file_cpu` rotation churn under that physical ceiling, and
/// releases the balloon via RAII on exit.
/// Run with:
/// `cargo test --release --locked -p victory-gpu --lib bench_under_synthetic_32gb_ram_balloon -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_under_synthetic_32gb_ram_balloon() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    const MIB: u64 = 1 << 20;
    const TARGET_AVAIL_BYTES: u64 = 2250 * MIB; // ~2.2 GiB (< 2.5 GiB Red watermark)
    const CHUNK_BYTES_BALLOON: usize = 64 << 20;

    let avail_phys = || -> u64 {
        let mut s = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        // SAFETY: `dwLength` initialized to struct size.
        assert_ne!(unsafe { GlobalMemoryStatusEx(&mut s) }, 0);
        s.ullAvailPhys
    };

    struct RamBalloon(Vec<*mut u8>);
    impl Drop for RamBalloon {
        fn drop(&mut self) {
            for p in self.0.drain(..) {
                // SAFETY: every pointer came from `VirtualAlloc(..., MEM_RESERVE | MEM_COMMIT)`.
                unsafe {
                    let _ = VirtualFree(p.cast(), 0, MEM_RELEASE);
                }
            }
        }
    }

    let avail_before = avail_phys();
    let mut balloon = RamBalloon(Vec::new());
    while avail_phys() > TARGET_AVAIL_BYTES + (CHUNK_BYTES_BALLOON as u64) {
        // SAFETY: committing a 64 MiB anonymous private region and faulting each 4 KiB page.
        let p = unsafe { VirtualAlloc(std::ptr::null(), CHUNK_BYTES_BALLOON, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        if p.is_null() {
            break;
        }
        // SAFETY: `p` is freshly committed and writable for `CHUNK_BYTES_BALLOON` bytes.
        unsafe {
            for off in (0..CHUNK_BYTES_BALLOON).step_by(4096) {
                p.add(off).write_volatile(0x3C);
            }
        }
        balloon.0.push(p);
    }
    let avail_squeezed = avail_phys();
    let (zone, idle_ms) = crate::host::ram_watermark();
    eprintln!(
        "RAM balloon inflated: {} MiB pinned ({} chunks) | avail_phys: {} MiB -> {} MiB | watermark={:?} ({idle_ms} ms)",
        (balloon.0.len() * CHUNK_BYTES_BALLOON) >> 20,
        balloon.0.len(),
        avail_before >> 20,
        avail_squeezed >> 20,
        zone,
    );
    assert_eq!(zone, crate::host::MemoryZone::Red, "balloon must drive watermark into Red zone");
    assert_eq!(idle_ms, 1_500);

    // Run 10 waves of 8-thread file_cpu rotation churn (400 MiB pinned + 384 MiB churn)
    // right against the 2.2 GiB physical RAM ceiling.
    let dir = tempfile::tempdir().unwrap();
    let pool = Arc::new(ArenaPool::default());
    let cache = Arc::new(Cache::new());
    const LIMIT: u64 = 8192 << 20;
    const PINNED_SIZE: u64 = 256 << 10;
    const PINNED_COUNT: usize = 1600; // 400 MiB
    const THREADS: usize = 8;
    const WAVES: usize = 10;
    const CHURN_SIZE: u64 = 2 << 20;
    const PER_THREAD: usize = 24; // 8 * 24 * 2 MiB = 384 MiB/wave

    let mut pinned = Vec::with_capacity(PINNED_COUNT);
    for i in 0..PINNED_COUNT {
        let v = View::map_in(&pool, dir.path(), PINNED_SIZE, LIMIT, cache.clone()).unwrap();
        let lease = v.lease_range(0, PINNED_SIZE);
        // SAFETY: `lease` covers `PINNED_SIZE` writable bytes.
        unsafe { lease.data().write((i & 0xFF) as u8) };
        pinned.push(v);
    }
    let pinned_bytes = PINNED_COUNT as u64 * PINNED_SIZE;
    let evict_before = EVICTIONS.load(Relaxed);
    let mut alloc_us_all = Vec::new();
    let mut drop_us_all = Vec::new();

    let t_start = Instant::now();
    for wave in 0..WAVES {
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let pool = pool.clone();
            let cache = cache.clone();
            let path = dir.path().to_path_buf();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let mut a_us = Vec::with_capacity(PER_THREAD);
                let mut d_us = Vec::with_capacity(PER_THREAD);
                let mut views = Vec::with_capacity(PER_THREAD);
                barrier.wait();
                for i in 0..PER_THREAD {
                    let t0 = Instant::now();
                    let v = View::map_in(&pool, &path, CHURN_SIZE, LIMIT, cache.clone()).unwrap();
                    let lease = v.lease_range(0, CHURN_SIZE);
                    a_us.push(t0.elapsed().as_secs_f64() * 1e6);
                    // SAFETY: `lease` covers `CHURN_SIZE` writable bytes.
                    unsafe { std::ptr::write_bytes(lease.data(), ((wave + tid + i) & 0xFF) as u8, CHURN_SIZE as usize) };
                    drop(lease);
                    views.push(v);
                }
                barrier.wait();
                for v in views {
                    let t0 = Instant::now();
                    drop(v);
                    d_us.push(t0.elapsed().as_secs_f64() * 1e6);
                }
                (a_us, d_us)
            }));
        }
        for h in handles {
            let (a, d) = h.join().unwrap();
            alloc_us_all.extend(a);
            drop_us_all.extend(d);
        }
        flush_reaper_for_test();
    }
    let elapsed_s = t_start.elapsed().as_secs_f64();
    let st = pool.stats();
    let evictions = EVICTIONS.load(Relaxed).saturating_sub(evict_before);
    let avail_under_load = avail_phys();
    alloc_us_all.sort_by(|a, b| a.total_cmp(b));
    drop_us_all.sort_by(|a, b| a.total_cmp(b));
    let pct = |v: &[f64], p: f64| v[((v.len().saturating_sub(1)) as f64 * p) as usize];

    eprintln!(
        "bench_under_synthetic_32gb_ram_balloon ({WAVES} waves x 384 MiB under ~2.2 GiB free RAM in {elapsed_s:.2}s):\n  \
         arenas={} assigned={} MiB live={} MiB ratio={:.3}x evictions={} avail_after_waves={} MiB\n  \
         caller alloc: p50={:.1} us p99={:.1} us max={:.1} us | caller drop: p50={:.1} us p99={:.1} us max={:.1} us",
        st.arenas,
        st.assigned_bytes >> 20,
        pinned_bytes >> 20,
        st.assigned_bytes as f64 / pinned_bytes as f64,
        evictions,
        avail_under_load >> 20,
        pct(&alloc_us_all, 0.50),
        pct(&alloc_us_all, 0.99),
        pct(&alloc_us_all, 1.00),
        pct(&drop_us_all, 0.50),
        pct(&drop_us_all, 0.99),
        pct(&drop_us_all, 1.00),
    );

    assert_eq!(evictions, 0);
    assert!((st.assigned_bytes as f64 / pinned_bytes as f64) <= 1.15);
    assert!(pct(&drop_us_all, 0.99) < 200.0, "drop p99 under 2.2 GiB ceiling must be < 200 us");
    assert!(pct(&alloc_us_all, 0.99) < 20_000.0, "alloc p99 under 2.2 GiB ceiling must avoid 100ms cliff");

    drop(pinned);
    flush_reaper_for_test();
    drop(balloon);
    let avail_restored = avail_phys();
    eprintln!("RAM balloon released: avail_phys restored to {} MiB", avail_restored >> 20);
}
