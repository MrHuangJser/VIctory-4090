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

    assert_eq!(crate::host::references(&buf_a), 1);
    assert_eq!(crate::host::references(&buf_b), 1);

    // First bind takes one COM reference into `kept[s0]`.
    heap.keep_ref(s0, Some(&buf_a));
    assert_eq!(crate::host::references(&buf_a), 2);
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
    assert_eq!(crate::host::references(&buf_a), 2);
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
    assert_eq!(crate::host::references(&buf_b), 2);
    // `buf_a` is no longer held by the slot: refcount is 1 (dropped
    // immediately if bury_lag == 0) or 2 (local + retirement queue).
    assert!(matches!(crate::host::references(&buf_a), 1 | 2));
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
    assert!(matches!(crate::host::references(&buf_b), 1 | 2));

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
        let want_stride = if k % 3 == 0 { victory_shader::emit::VIEW_CONSTANT } else { 0 };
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
    views.insert(k0, ListView::new_placed_buf(None, s0, false, false, 1, 0, 0, false));
    views.insert(k1, ListView::new_placed_buf(None, s1, true, false, 1, 0, 0, false));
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
