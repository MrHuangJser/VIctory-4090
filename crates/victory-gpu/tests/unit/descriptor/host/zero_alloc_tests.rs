use super::*;

#[test]
fn keep_ref_skips_clone_on_identity_and_retires_on_replacement() {
    use windows::core::Interface;

    let Some(h) = host() else {
        return; // no host GPU
    };
    let Some(heap) = HostHeap::new(false, 4) else {
        return;
    };
    let s0 = heap.dynamic(1).unwrap();
    let (buf_a, _) = h.upload_buffer(256).expect("upload buffer A");
    let (buf_b, _) = h.upload_buffer(256).expect("upload buffer B");

    let base_a = crate::host::references(&buf_a);
    let base_b = crate::host::references(&buf_b);

    // First bind takes one COM reference into `kept[s0]`.
    heap.keep_ref(s0, Some(&buf_a));
    assert_eq!(crate::host::references(&buf_a), base_a + 1);
    assert_eq!(
        heap.kept_in(s0).as_ref().map(Interface::as_raw),
        Some(buf_a.as_raw())
    );
    #[cfg(feature = "diagnostics")]
    assert_eq!(heap.shows(s0, &buf_a), Some(true));

    // Repeated binds of the same COM resource short-circuit without cloning
    // or pushing duplicates into the retirement queue.
    for _ in 0..16 {
        heap.keep_ref(s0, Some(&buf_a));
    }
    assert_eq!(crate::host::references(&buf_a), base_a + 1);
    assert_eq!(
        heap.kept_in(s0).as_ref().map(Interface::as_raw),
        Some(buf_a.as_raw())
    );

    // Replacing with `buf_b` swaps the slot and retires `buf_a`.
    heap.keep_ref(s0, Some(&buf_b));
    assert_eq!(
        heap.kept_in(s0).as_ref().map(Interface::as_raw),
        Some(buf_b.as_raw())
    );
    assert_eq!(crate::host::references(&buf_b), base_b + 1);
    // `buf_a` is no longer held by the slot: refcount is `base_a` (dropped
    // immediately if bury_lag == 0) or `base_a + 1` (still in retirement queue).
    let refs_a = crate::host::references(&buf_a);
    assert!(refs_a == base_a || refs_a == base_a + 1);
    #[cfg(feature = "diagnostics")]
    {
        assert_eq!(heap.shows(s0, &buf_b), Some(true));
        assert_eq!(heap.shows(s0, &buf_a), Some(false));
    }

    // Clearing to `None` retires `buf_b`; clearing again is a no-op.
    heap.keep_ref(s0, None);
    assert!(heap.kept_in(s0).is_none());
    heap.keep_ref(s0, None);
    assert!(heap.kept_in(s0).is_none());
    let refs_b = crate::host::references(&buf_b);
    assert!(refs_b == base_b || refs_b == base_b + 1);

    heap.release(heap.id(), s0, 1, true);
}

#[test]
fn fresh_table_batch_coalesces_cbv_null_and_stride_shadow_across_chunks() {
    use windows::core::Interface;

    let Some(h) = host() else {
        return; // no host GPU
    };
    let Some(heap) = HostHeap::new(false, 4) else {
        return;
    };
    let n = 80u32; // crosses the 64-slot FreshTableBatch::CHUNK boundary
    let first = heap.dynamic(n).expect("80 dynamic slots");
    let (buf, _) = h.upload_buffer(4096).expect("upload buffer");
    // SAFETY: live upload buffer.
    let gpu = unsafe { buf.GetGPUVirtualAddress() };

    let refs_before = crate::host::references(&buf);
    let mut retired = Vec::new();
    {
        let mut batch = heap.begin_table_batch();
        for k in 0..n {
            let idx = first + k;
            if k % 3 == 0 {
                batch.constant_at(idx, &buf, gpu + u64::from(k % 8) * 256, 256, &mut retired);
            } else {
                batch.make_null(idx, &mut retired);
            }
        }
        batch.flush();
    }
    for k in 0..n {
        let idx = first + k;
        let want_stride = if k % 3 == 0 {
            heap_cbv_stride_word(256, heap.raw == 0 && victory_shader::emit::heap_cbv_raw())
        } else {
            0
        };
        assert_eq!(
            heap.stride_shadow[idx as usize].load(std::sync::atomic::Ordering::Relaxed),
            want_stride
        );
        // Dynamic FreshTableBatch writes pin via DynamicPinRing instead of per-slot `kept[idx]`.
        assert!(heap.kept_in(idx).is_none());
    }
    // All 27 CBV writes to `buf` in this frame deduplicate to a single pin reference.
    assert_eq!(crate::host::references(&buf), refs_before + 1);
    let raw_set: std::collections::HashSet<usize> = [buf.as_raw() as usize].into_iter().collect();
    assert!(
        heap.slots_showing(&raw_set, 0, 0).iter().any(|&(_, raw, ..)| raw == buf.as_raw() as usize),
        "DynamicPinRing must keep dynamically bound resources visible to slots_showing"
    );
    // Advancing the pin ring by 4 frames retires the deduplicated pin cleanly.
    {
        let mut ring = heap.dynamic_pins.lock().unwrap_or_else(|e| e.into_inner());
        let cur = ring.frame;
        let (other, _) = h.upload_buffer(256).expect("other upload buffer");
        ring.pin(cur + 4, other.as_raw() as usize, &other, &mut retired);
    }
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].as_raw(), buf.as_raw());
    crate::host::retire_resources(retired);
    heap.release(heap.id(), first, n, true);
}

#[test]
fn list_views_generation_persists_across_frames_and_invalidates_on_bump() {
    let g0 = list_views_generation(32);
    let g1 = list_views_generation(63);
    let g2 = list_views_generation(64);
    assert_eq!(g0, g1);
    assert_eq!(g1, g2);
    invalidate_list_views();
    assert_ne!(list_views_generation(32), g0);
}

#[test]
fn list_views_recycles_evicted_cpu_descriptor_slots() {
    let Some(mut views) = ListViews::new() else {
        return;
    };
    let (s0, f0) = views.peek_slots(false).unwrap();
    assert_eq!((s0, f0), (0, false));
    views.commit_slots(false, f0);
    let (s1, f1) = views.peek_slots(true).unwrap();
    assert_eq!((s1, f1), (1, false));
    views.commit_slots(true, f1);
    assert_eq!(views.next, 3);
    let k0 = view_key([1, 10, 20]);
    let k1 = view_key([1, 30, 40]);
    views.insert(k0, ListView::new_placed_buf(None, None, 0, 0, s0, false, false, 1, 0, 0, false));
    views.insert(k1, ListView::new_placed_buf(None, None, 0, 0, s1, true, false, 1, 0, 0, false));
    assert!(views.remove(k0).is_some());
    assert!(views.remove(k1).is_some());
    assert_eq!(views.peek_slots(false), Some((s0, true)));
    views.commit_slots(false, true);
    assert_eq!(views.peek_slots(true), Some((s1, true)));
    views.commit_slots(true, true);
    // Reusing freed slots must not bump `views.next`.
    assert_eq!(views.next, 3);
}

#[test]
fn list_views_exact_retains_active_entries_one_frame_and_evicts_idle() {
    let Some(mut views) = ListViews::new() else {
        return;
    };
    let make_exact = |frame: u64| {
        ListView::new_full(
            Some(View::Constant(0, 0)),
            None,
            0,
            false,
            true,
            true,
            false,
            1,
            false,
            frame,
            0,
            0,
            None,
            None,
            false,
            true,
        )
    };
    let epoch = (1, 1);
    let mut flushes = 0u32;
    prepare_list_views(&mut views, 1, 32, epoch, || flushes += 1);
    let k_active = view_key([1, 2, 3]);
    let k_idle = view_key([4, 5, 6]);
    let (idx_active, _) = views.insert(k_active, make_exact(32));
    let (idx_idle, _) = views.insert(k_idle, make_exact(32));
    views.exact_keys.push((k_active, idx_active));
    views.exact_keys.push((k_idle, idx_idle));

    // Next frame (33): both were used at frame 32 (32 + 1 >= 33), so neither is evicted yet.
    prepare_list_views(&mut views, 2, 33, epoch, || flushes += 1);
    assert_eq!(flushes, 1, "only initial epoch setup should flush");
    assert!(views.get(k_active).is_some());
    assert!(views.get(k_idle).is_some());
    assert!(views.get(k_active).unwrap().valid_for(33, 1));
    views.get_mut(k_active).unwrap().last_used_frame = 33;

    // Frame 34: k_active was touched at 33 (kept), k_idle stayed at 32 (evicted).
    prepare_list_views(&mut views, 3, 34, epoch, || flushes += 1);
    assert_eq!(flushes, 2, "evicting an idle exact entry flushes staged copies");
    assert!(views.get(k_active).is_some());
    assert!(views.get(k_idle).is_none());
    assert_eq!(views.exact_keys, vec![(k_active, idx_active)]);
}

#[test]
fn pb_ring_due_buckets_selects_exact_expiring_slots() {
    let all: Vec<usize> = (0..PB_RING_LEN).collect();
    // 1-frame advance: only `frame % PB_RING_LEN` expires.
    let (b, n) = pb_ring_due_buckets(10, 11);
    assert_eq!(&b[..n], &[11 % PB_RING_LEN]);
    let (b, n) = pb_ring_due_buckets(PB_RING_LEN as u64 - 1, PB_RING_LEN as u64);
    assert_eq!(&b[..n], &[0]);
    // 2-frame jump: buckets for `last_frame + 1` and `last_frame + 2` expire in order.
    let (b, n) = pb_ring_due_buckets(10, 12);
    assert_eq!(&b[..n], &[11 % PB_RING_LEN, 12 % PB_RING_LEN]);
    // >= PB_RING_LEN jump or backwards frame: scans all buckets safely.
    let (b, n) = pb_ring_due_buckets(10, 10 + PB_RING_LEN as u64);
    assert_eq!(&b[..n], all.as_slice());
    let (b, n) = pb_ring_due_buckets(20, 18);
    assert_eq!(&b[..n], all.as_slice());
}

#[test]
fn list_views_pb_ring_preserves_4f_ttl_migrates_rehits_and_handles_frame_jumps() {
    let Some(mut views) = ListViews::new() else {
        return;
    };
    let make_pb = |at: u32, frame: u64| {
        ListView::new_placed_buf(None, None, 0x1000, 256, at, false, false, frame, 0, 0, false)
    };
    let epoch = (1, 1);
    let mut flushes = 0u32;
    prepare_list_views(&mut views, 1, 10, epoch, || flushes += 1);

    let k_idle = view_key([1, 10, 1]);
    let k_rehit = view_key([1, 11, 1]);
    let (idx_idle, _) = views.insert(k_idle, make_pb(0, 10));
    let (idx_rehit, _) = views.insert(k_rehit, make_pb(1, 10));
    let cold_b = ((10 + PB_COLD_TTL) as usize) % PB_RING_LEN;
    views.pb_ring[cold_b].push((k_idle, idx_idle));
    views.pb_ring[cold_b].push((k_rehit, idx_rehit));

    // Frames 11..10+PB_COLD_TTL: both stay alive (`10 + PB_COLD_TTL > f`). Mark `k_rehit` hit on frame 12.
    for f in 11..(10 + PB_COLD_TTL) {
        prepare_list_views(&mut views, f, f, epoch, || flushes += 1);
        assert!(views.get(k_idle).is_some(), "k_idle must survive frame {f}");
        assert!(views.get(k_rehit).is_some(), "k_rehit must survive frame {f}");
        if f == 12 {
            let v = views.get_mut(k_rehit).unwrap();
            v.last_used_frame = 12;
            v.flags |= LV_EVER_HIT;
        }
    }
    assert_eq!(flushes, 1, "no eviction flush should occur before cold ttl expiry");

    // Frame `10 + PB_COLD_TTL`: `k_idle` (never hit) evicts immediately, while
    // `k_rehit` (hit at 12) migrates to hot expiry bucket `(12 + PB_HOT_TTL) % PB_RING_LEN`.
    let exp_idle = 10 + PB_COLD_TTL;
    prepare_list_views(&mut views, exp_idle, exp_idle, epoch, || flushes += 1);
    assert_eq!(flushes, 2);
    assert!(views.get(k_idle).is_none());
    assert!(views.get(k_rehit).is_some());
    assert!(views.pb_ring[cold_b].is_empty());
    let hot_b = ((12 + PB_HOT_TTL) as usize) % PB_RING_LEN;
    assert_eq!(views.pb_ring[hot_b], vec![(k_rehit, idx_rehit)]);

    // Frame `12 + PB_HOT_TTL - 1`: `k_rehit` still survives.
    prepare_list_views(&mut views, 12 + PB_HOT_TTL - 1, 12 + PB_HOT_TTL - 1, epoch, || flushes += 1);
    assert!(views.get(k_rehit).is_some());

    // Frame `12 + PB_HOT_TTL`: `k_rehit` evicts cleanly.
    prepare_list_views(&mut views, 12 + PB_HOT_TTL, 12 + PB_HOT_TTL, epoch, || flushes += 1);
    assert!(views.get(k_rehit).is_none());
    assert!(views.pb_ring.iter().all(Vec::is_empty));
}

#[test]
fn list_view_pool_idx_roundtrips_within_64_byte_layout() {
    assert_eq!(std::mem::size_of::<Option<ListView>>(), 64);
    let lv_none = ListView::new_placed_buf(None, None, 0x2000, 512, 5, false, false, 100, 0, 0, false);
    assert_eq!(lv_none.pool_idx(), None);
    let lv_zero = ListView::new_placed_buf(Some(0), None, 0x2000, 512, 5, false, false, 100, 0, 0, false);
    assert_eq!(lv_zero.pool_idx(), Some(0));
    let lv_max = ListView::new_placed_buf(Some(LV_POOL_MAX), None, 0x2000, 512, 5, false, false, 100, 0, 0, false);
    assert_eq!(lv_max.pool_idx(), Some(LV_POOL_MAX));
    assert!(lv_max.is_placed_buf());
    assert!(lv_max.is_buffer_srv());
    assert_eq!(lv_max.kind(), Some(victory_shader::ResourceType::Srv));
}

#[test]
#[ignore = "benchmark"]
fn bench_pb_ring_eviction_and_pooled_refcount_throughput() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    const THREADS: usize = 8;
    const FRAMES: usize = 60;
    const NEW_PER_FRAME: usize = 2200;
    const SHARED_SHADOWS: usize = 16;

    // 1. Baseline: 8 threads doing 4-frame full-vector swap_remove eviction + Arc clone/drop.
    let shared: Vec<Arc<AtomicU64>> = (0..SHARED_SHADOWS).map(|i| Arc::new(AtomicU64::new(i as u64))).collect();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..THREADS {
            let shared = &shared;
            s.spawn(move || {
                let mut map: std::collections::HashMap<u64, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>> = Default::default();
                let mut entries: Vec<Option<(Arc<AtomicU64>, u32)>> = Vec::new();
                let mut free: Vec<u32> = Vec::new();
                let mut keys: Vec<(u64, u32)> = Vec::new();
                let mut next_key = (tid as u64) << 32;
                for f in 1..=FRAMES as u64 {
                    let mut i = 0;
                    while i < keys.len() {
                        let (k, idx) = keys[i];
                        let keep = entries[idx as usize].as_ref().is_some_and(|e| u64::from(e.1) + 4 >= f);
                        if keep {
                            i += 1;
                        } else {
                            map.remove(&k);
                            entries[idx as usize] = None;
                            free.push(idx);
                            keys.swap_remove(i);
                        }
                    }
                    for j in 0..NEW_PER_FRAME {
                        next_key += 1;
                        let sh = Arc::clone(&shared[j & (SHARED_SHADOWS - 1)]);
                        let idx = if let Some(fr) = free.pop() {
                            entries[fr as usize] = Some((sh, f as u32));
                            fr
                        } else {
                            let id = entries.len() as u32;
                            entries.push(Some((sh, f as u32)));
                            id
                        };
                        map.insert(next_key, idx);
                        keys.push((next_key, idx));
                    }
                }
                std::hint::black_box(map.len());
            });
        }
    });
    let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // 2. Optimized: 5-bucket ring eviction + thread-local non-atomic shadow RC pool.
    let t1 = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..THREADS {
            let shared = &shared;
            s.spawn(move || {
                let mut map: std::collections::HashMap<u64, u32, std::hash::BuildHasherDefault<crate::host::AddressHash>> = Default::default();
                let mut entries: Vec<Option<(u32, u32)>> = Vec::new();
                let mut free: Vec<u32> = Vec::new();
                let mut ring: [Vec<(u64, u32)>; PB_RING_LEN] = std::array::from_fn(|_| Vec::new());
                let mut pool: Vec<Option<(Arc<AtomicU64>, u32)>> =
                    (0..SHARED_SHADOWS).map(|i| Some((Arc::clone(&shared[i]), 1u32))).collect();
                let mut next_key = (tid as u64) << 32;
                let mut last_f = 0u64;
                for f in 1..=FRAMES as u64 {
                    let (due, dn) = pb_ring_due_buckets(last_f, f);
                    for &b in &due[..dn] {
                        let mut bucket = std::mem::take(&mut ring[b]);
                        for (k, idx) in bucket.drain(..) {
                            let keep_b = entries[idx as usize]
                                .and_then(|(_, lf)| (u64::from(lf) + 4 >= f).then_some((lf as usize) % PB_RING_LEN));
                            if let Some(nb) = keep_b {
                                ring[nb].push((k, idx));
                            } else {
                                map.remove(&k);
                                if let Some((pidx, _)) = entries[idx as usize].take()
                                    && let Some(slot) = pool[pidx as usize].as_mut()
                                {
                                    slot.1 -= 1;
                                }
                                free.push(idx);
                            }
                        }
                        ring[b] = bucket;
                    }
                    last_f = f;
                    for j in 0..NEW_PER_FRAME {
                        next_key += 1;
                        let pidx = (j & (SHARED_SHADOWS - 1)) as u32;
                        pool[pidx as usize].as_mut().unwrap().1 += 1;
                        let idx = if let Some(fr) = free.pop() {
                            entries[fr as usize] = Some((pidx, f as u32));
                            fr
                        } else {
                            let id = entries.len() as u32;
                            entries.push(Some((pidx, f as u32)));
                            id
                        };
                        map.insert(next_key, idx);
                        ring[(f as usize) % PB_RING_LEN].push((next_key, idx));
                    }
                }
                std::hint::black_box((map.len(), pool.len()));
            });
        }
    });
    let new_ms = t1.elapsed().as_secs_f64() * 1000.0;
    println!(
        "pb_ring + pooled RC (8T x {FRAMES}f x {NEW_PER_FRAME}): old={old_ms:.2}ms ({:.3}ms/f) -> new={new_ms:.2}ms ({:.3}ms/f), speedup={:.2}x",
        old_ms / FRAMES as f64,
        new_ms / FRAMES as f64,
        old_ms / new_ms.max(0.001)
    );
}

#[test]
fn list_view_inline_texture_metadata_matches_valid_for_and_tabled_rec() {
    assert_eq!(std::mem::size_of::<Option<ListView>>(), 64);

    // Cross-frame texture entry: valid across frames while `tex_gen` matches,
    // invalidated immediately when `tex_gen` bumps.
    let mut tex_cf = ListView::new_full(
        None,
        None,
        7,
        false,
        false,
        false,
        false,
        42,
        true,
        10,
        0,
        0,
        None,
        Some(victory_shader::native::ResourceType::Srv),
        true,
        false,
    );
    assert!(tex_cf.valid_for(10, 42));
    assert!(tex_cf.valid_for(99, 42));
    assert!(!tex_cf.valid_for(10, 43));
    assert_eq!(tex_cf.tabled_rec(), u64::MAX);
    tex_cf.set_tabled(Some((12, true)), 77);
    assert_eq!(tex_cf.tabled_rec(), 77);
    assert_eq!(tex_cf.tabled(), Some((12, true)));

    // Same-frame-only texture entry: valid only on `made_frame` with matching `tex_gen`.
    let tex_sf = ListView::new_full(
        None,
        None,
        8,
        false,
        false,
        false,
        false,
        42,
        false,
        10,
        0,
        0,
        None,
        Some(victory_shader::native::ResourceType::Srv),
        true,
        false,
    );
    assert!(tex_sf.valid_for(10, 42));
    assert!(!tex_sf.valid_for(11, 42));
    assert!(!tex_sf.valid_for(10, 43));

    // Exact buffer entry: 1-frame TTL regardless of `tex_gen`.
    let exact_buf = ListView::new_placed_buf(None, None, 0x1000, 256, 9, false, true, 10, 0, 16, false);
    assert!(exact_buf.valid_for(10, 999));
    assert!(exact_buf.valid_for(11, 999));
    assert!(!exact_buf.valid_for(12, 999));
}
