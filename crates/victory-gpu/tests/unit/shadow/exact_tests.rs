use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::Interface;

use super::{
    EXACT_IDLE_FRAMES, EXACT_MIN_ALLOC, EXACT_MOST, EXACT_QUARANTINE_FRAMES, ExactPolicy,
    ExactPool, ExactStore, exact_bucket, exact_pool_limit_from,
};

#[test]
fn exact_buckets_round_to_power_of_two_at_least_64k() {
    assert_eq!(exact_bucket(1), EXACT_MIN_ALLOC);
    assert_eq!(exact_bucket(456), EXACT_MIN_ALLOC);
    assert_eq!(exact_bucket(EXACT_MIN_ALLOC), EXACT_MIN_ALLOC);
    assert_eq!(exact_bucket(EXACT_MIN_ALLOC + 1), 128 << 10);
    assert_eq!(exact_bucket(300 << 10), 512 << 10);
    assert_eq!(exact_bucket(EXACT_MOST), EXACT_MOST);
}

#[test]
fn exact_pool_limit_adapts_to_ram_and_override() {
    const MIB: u64 = 1 << 20;
    assert_eq!(exact_pool_limit_from(false, false, None), 320 * MIB);
    assert_eq!(exact_pool_limit_from(false, true, None), 256 * MIB);
    assert_eq!(exact_pool_limit_from(true, true, None), 64 * MIB);
    assert_eq!(exact_pool_limit_from(true, false, None), 64 * MIB);
    assert_eq!(exact_pool_limit_from(false, false, Some(0)), 0);
    assert_eq!(exact_pool_limit_from(true, true, Some(128)), 128 * MIB);
    assert_eq!(exact_pool_limit_from(false, false, Some(u64::MAX)), u64::MAX);
}

#[test]
fn quarantine_waits_for_both_frames_and_gpu_submissions() {
    let mut pool: ExactPool<u32> = ExactPool::new();
    let b = EXACT_MIN_ALLOC;
    assert!(pool.push_quarantine(10, 50, b, 1, 2 * b).is_ok());
    assert!(pool.push_quarantine(10, 55, b, 2, 2 * b).is_ok());
    // Over capacity: rejected and returned to caller for retirement.
    assert_eq!(pool.push_quarantine(10, 60, b, 3, 2 * b), Err(3));
    assert_eq!(pool.bytes, 2 * b);
    assert_eq!(pool.quarantined_count(), 2);

    // Submission finished, but fewer than QUARANTINE_FRAMES elapsed: still held.
    assert_eq!(pool.pop_ready(b, 10 + EXACT_QUARANTINE_FRAMES - 1, 100), None);
    // Enough frames elapsed, but GPU submission 50 still in flight: still held.
    assert_eq!(pool.pop_ready(b, 10 + EXACT_QUARANTINE_FRAMES, 49), None);
    // Submission 50 finished, submission 55 still in flight: only #1 graduates.
    assert_eq!(pool.pop_ready(b, 10 + EXACT_QUARANTINE_FRAMES, 50), Some(1));
    assert_eq!(pool.quarantined_count(), 1);
    assert_eq!(pool.bytes, b);
    // Submission 55 finished: #2 graduates.
    assert_eq!(pool.pop_ready(b, 10 + EXACT_QUARANTINE_FRAMES, 55), Some(2));
    assert_eq!(pool.quarantined_count(), 0);
    assert_eq!(pool.bytes, 0);
}

#[test]
fn drain_ready_frees_retired_buffers_without_touching_quarantine() {
    let mut pool: ExactPool<u32> = ExactPool::new();
    let b = EXACT_MIN_ALLOC;
    assert!(pool.push_ready(b, 10, 3 * b).is_ok());
    assert!(pool.push_quarantine(5, 20, b, 20, 3 * b).is_ok());
    assert_eq!(pool.bytes, 2 * b);

    let drained = pool.drain_ready();
    assert_eq!(drained, vec![10]);
    assert_eq!(pool.quarantined_count(), 1);
    assert_eq!(pool.bytes, b);
}

#[test]
fn drain_ready_to_keeps_floor_and_evicts_largest_buckets_first() {
    let mut pool: ExactPool<u32> = ExactPool::new();
    let small = EXACT_MIN_ALLOC;
    let big = 4 * EXACT_MIN_ALLOC;
    let limit = 10 * EXACT_MIN_ALLOC;
    assert!(pool.push_ready(small, 1, limit).is_ok());
    assert!(pool.push_ready(small, 2, limit).is_ok());
    assert!(pool.push_ready(big, 3, limit).is_ok());
    assert_eq!(pool.bytes, 6 * small);

    // Trimming down to `2 * small` drops the 4x bucket first while keeping
    // the two 64 KiB recycling buffers warm under host memory pressure.
    let drained = pool.drain_ready_to(2 * small);
    assert_eq!(drained, vec![3]);
    assert_eq!(pool.bytes, 2 * small);
    assert_eq!(pool.pop_ready(small, 1, 1), Some(2));
    assert_eq!(pool.pop_ready(small, 1, 1), Some(1));
    assert_eq!(pool.bytes, 0);
}

#[test]
fn exact_recycles_quarantined_gpu_buffer_and_zeroes_stale_bytes() {
    if crate::host::host().is_none() {
        return; // no host GPU
    }
    let store = ExactStore::new();
    let policy = ExactPolicy {
        many: 2,
        pool_limit: 4 * EXACT_MIN_ALLOC,
        count_global: false,
    };

    // Invalid asks are rejected without touching the host.
    assert!(store.get_or_create(0x1000, 0, 1, policy, || 0, || 0).is_none());
    assert!(store.get_or_create(0x1002, 16, 1, policy, || 0, || 0).is_none());
    assert!(store.get_or_create(0x1000, EXACT_MOST + 4, 1, policy, || 0, || 0).is_none());

    // Populate two entries on frame 1 so the map reaches `many = 2`.
    let first = store.get_or_create(0x1_0000, 1024, 1, policy, || 10, || 10).unwrap();
    let hit = store.get_or_create(0x1_0000, 1024, 1, policy, || 10, || 10).unwrap();
    assert!(Arc::ptr_eq(&first, &hit));
    assert_eq!(first.width(), EXACT_MIN_ALLOC);
    drop(hit);

    // Dirty every byte of the first buffer's view so reuse must zero it.
    // SAFETY: `first.data` is mapped for `EXACT_MIN_ALLOC >= 1024` bytes.
    unsafe { std::ptr::write_bytes(first.data, 0xAB, 1024) };
    let first_raw = first.buffer.as_raw() as usize;
    drop(first);

    let second = store.get_or_create(0x2_0000, 512, 1, policy, || 10, || 10).unwrap();
    // Keep `second` held by the caller so pruning skips it and evicts only `first`.
    // Verify `sample_retired` runs only AFTER eviction removes `first` from the map.
    let evict_frame = 1 + EXACT_IDLE_FRAMES;
    let sampled_after_evict = AtomicBool::new(false);
    let third = store
        .get_or_create(
            0x3_0000,
            512,
            evict_frame,
            policy,
            || {
                sampled_after_evict.store(store.snapshot().0 == 1, Ordering::Relaxed);
                20
            },
            || 10,
        )
        .unwrap();
    assert!(sampled_after_evict.load(Ordering::Relaxed), "watermark must be sampled after map eviction");
    assert_eq!(store.snapshot().1, 1, "idle unreferenced entry enters quarantine");
    assert_eq!(store.stats[1].load(Ordering::Relaxed), 3);
    assert_eq!(store.stats[2].load(Ordering::Relaxed), 0);

    // Before GPU submission 20 finishes, quarantine does not hand out `first`.
    let ready_frame = evict_frame + EXACT_QUARANTINE_FRAMES;
    let fourth = store.get_or_create(0x4_0000, 256, ready_frame, policy, || 20, || 19).unwrap();
    assert_ne!(fourth.buffer.as_raw() as usize, first_raw);
    assert_eq!(store.stats[2].load(Ordering::Relaxed), 0);

    // Once both frame lag and GPU submission 20 finish, `first` is recycled
    // into the next 64 KiB ask and all previously dirty bytes are zeroed.
    let recycled = store.get_or_create(0x5_0000, 256, ready_frame, policy, || 20, || 20).unwrap();
    assert_eq!(recycled.buffer.as_raw() as usize, first_raw, "expected recycled D3D12 resource");
    assert_eq!(store.stats[2].load(Ordering::Relaxed), 1);
    // SAFETY: `recycled.data` is mapped for `EXACT_MIN_ALLOC >= 1024` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(recycled.data, 1024) };
    assert!(bytes.iter().all(|&b| b == 0), "recycled buffer must not leak stale bytes");

    // Under memory pressure, ready buffers are drained cleanly.
    drop(second);
    drop(third);
    drop(fourth);
    drop(recycled);
    store.trim(ready_frame + 10, 100, true);
    assert_eq!(store.snapshot().2, 0);
}

#[test]
fn exact_pool_disabled_keeps_256_byte_allocation_size() {
    if crate::host::host().is_none() {
        return; // no host GPU
    }
    let store = ExactStore::new();
    let disabled = ExactPolicy {
        many: 64,
        pool_limit: 0,
        count_global: false,
    };
    let s = store.get_or_create(0x20_0000, 128, 1, disabled, || 0, || 0).unwrap();
    assert_eq!(s.width(), 256, "pool_limit=0 must not round small views up to 64 KiB");
}

#[test]
fn exact_concurrent_misses_return_the_same_shadow_and_pool_losers() {
    if crate::host::host().is_none() {
        return; // no host GPU
    }
    let store = Arc::new(ExactStore::new());
    let policy = ExactPolicy {
        many: 64,
        pool_limit: 16 * EXACT_MIN_ALLOC,
        count_global: false,
    };

    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut out = Vec::new();
            for k in 0..8u64 {
                let s = store
                    .get_or_create(0x10_0000 + k * 0x1000, 456, 1, policy, || 0, || 0)
                    .unwrap();
                out.push(s);
            }
            out
        }));
    }
    let results: Vec<Vec<Arc<super::Shadow>>> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();
    for k in 0..8 {
        let winner = &results[0][k];
        for thread in &results[1..] {
            assert!(Arc::ptr_eq(winner, &thread[k]), "every thread sees one canonical Shadow");
        }
    }
    assert_eq!(store.snapshot().0, 8);
    assert_eq!(store.stats[1].load(Ordering::Relaxed) + store.stats[2].load(Ordering::Relaxed), 8);
}

#[test]
fn exact_slab_packs_small_views_and_recycles_after_quarantine() {
    use super::{EXACT_QUARANTINE_FRAMES, EXACT_SLAB_BYTES, EXACT_SLAB_IDLE_FRAMES};
    if crate::host::host().is_none() {
        return; // no host GPU
    }
    let store = ExactStore::new();
    let policy = ExactPolicy {
        many: 2,
        pool_limit: 4 * EXACT_MIN_ALLOC,
        count_global: false,
    };

    // Two small read-only views in the same 256B bucket share one 4 MiB D3D12 resource.
    let a = store.get_or_create_suballoc(0x30_0000, 128, 1, policy, || 10, || 10).unwrap();
    let b = store.get_or_create_suballoc(0x30_1000, 200, 1, policy, || 10, || 10).unwrap();
    assert!(a.is_exact_slab() && b.is_exact_slab());
    assert_eq!(a.buffer.as_raw(), b.buffer.as_raw(), "same bucket must share one 4 MiB slab");
    assert_eq!(a.offset(0x30_0000), 0);
    assert_eq!(b.offset(0x30_1000), 256);
    assert_eq!(a.width(), 256);
    assert_eq!(b.width(), 512);
    assert_eq!(a.gpu(0x30_0000) % 256, 0);
    assert_eq!(b.gpu(0x30_1000) % 256, 0);
    assert_eq!(b.gpu(0x30_1000) - a.gpu(0x30_0000), 256);
    // SAFETY: live slab backing resource.
    assert_eq!(unsafe { a.buffer.GetDesc() }.Width, EXACT_SLAB_BYTES);
    assert_eq!(store.slab_snapshot(), (1, EXACT_SLAB_BYTES, 2, 0));

    // Dedicated (non-suballoc) ask at the same address gets a separate bias-0 resource.
    let ded = store.get_or_create(0x30_0000, 128, 1, policy, || 10, || 10).unwrap();
    assert!(!ded.is_exact_slab());
    assert_ne!(ded.buffer.as_raw(), a.buffer.as_raw());
    assert_eq!(ded.offset(0x30_0000), 0);
    drop(ded);

    // Dirty `a`'s bytes, drop `a`, and keep `b` alive. Before `EXACT_SLAB_IDLE_FRAMES`
    // `a` must stay pinned; at `EXACT_SLAB_IDLE_FRAMES` pruning moves `a` to quarantine.
    // SAFETY: `a.data` is mapped for at least 256 bytes.
    unsafe { std::ptr::write_bytes(a.data, 0xCD, 256) };
    drop(a);
    store.prune_idle(1 + EXACT_SLAB_IDLE_FRAMES - 1, policy, || 20, || 10);
    assert_eq!(store.slab_snapshot().3, 0, "must wait full EXACT_SLAB_IDLE_FRAMES before quarantine");

    let evict_frame = 1 + EXACT_SLAB_IDLE_FRAMES;
    store.prune_idle(evict_frame, policy, || 20, || 10);
    assert_eq!(store.slab_snapshot(), (1, EXACT_SLAB_BYTES, 1, 1));

    // Before GPU submission 20 completes, `a`'s bias 0 is NOT handed out yet.
    let ready_frame = evict_frame + EXACT_QUARANTINE_FRAMES;
    let c = store.get_or_create_suballoc(0x30_2000, 128, ready_frame, policy, || 25, || 19).unwrap();
    assert_eq!(c.offset(0x30_2000), 512, "quarantined slot 0 must not be reused before GPU retirement");

    // Once GPU submission 20 completes, slot 0 is recycled and zeroed.
    let reused = store.get_or_create_suballoc(0x30_3000, 128, ready_frame, policy, || 25, || 20).unwrap();
    assert_eq!(reused.offset(0x30_3000), 0, "graduated slab slot 0 should be reused");
    // SAFETY: `reused.data` is mapped for 256 bytes.
    let bytes = unsafe { std::slice::from_raw_parts(reused.data, 256) };
    assert!(bytes.iter().all(|&byte| byte == 0), "recycled slab slot must be zeroed");

    // Views larger than 16 KiB fall back to dedicated pooled buffers.
    let big = store.get_or_create_suballoc(0x31_0000, 32 << 10, ready_frame, policy, || 25, || 25).unwrap();
    assert!(!big.is_exact_slab());
    assert_eq!(big.offset(0x31_0000), 0);

    drop(b);
    drop(c);
    drop(reused);
    drop(big);
}
