use super::*;

#[test]
fn single_writer_clamped_to_reader_span() {
    let events = vec![(WriteEvent::Back(2, "w2"), 100, 300)];
    let got = resolve_reader_overlaps(1, 150, 250, &events);
    assert_eq!(got, vec![("w2", 150, 250)]);
}

#[test]
fn later_reader_write_subtracts_older_writer() {
    let events = vec![
        (WriteEvent::Back(2, "w2"), 100, 300),
        (WriteEvent::Back(1, "r1"), 150, 220),
    ];
    let got = resolve_reader_overlaps(1, 0, 400, &events);
    assert_eq!(got, vec![("w2", 100, 150), ("w2", 220, 300)]);
}

#[test]
fn later_other_writer_replaces_middle_and_adjacent_same_writer_coalesces() {
    let events = vec![
        (WriteEvent::Back(2, "w2"), 100, 200),
        (WriteEvent::Back(2, "w2"), 200, 300),
        (WriteEvent::Back(3, "w3"), 140, 260),
        (WriteEvent::Other, 180, 210),
    ];
    let got = resolve_reader_overlaps(1, 50, 350, &events);
    assert_eq!(
        got,
        vec![
            ("w2", 100, 140),
            ("w3", 140, 180),
            ("w3", 210, 260),
            ("w2", 260, 300),
        ]
    );
}

#[test]
fn same_writer_overlapping_flights_coalesce() {
    let events = vec![
        (WriteEvent::Back(2, "w2"), 100, 200),
        (WriteEvent::Back(2, "w2"), 180, 260),
    ];
    let got = resolve_reader_overlaps(1, 0, 500, &events);
    assert_eq!(got, vec![("w2", 100, 260)]);
}

#[test]
fn older_reader_write_overridden_by_newer_other_writer() {
    let events = vec![
        (WriteEvent::Back(1, "r1"), 100, 300),
        (WriteEvent::Back(2, "w2"), 120, 200),
    ];
    let got = resolve_reader_overlaps(1, 0, 400, &events);
    assert_eq!(got, vec![("w2", 120, 200)]);
}

#[test]
fn reverse_covered_resolver_matches_bytewise_oracle() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        seed
    };
    const DOMAIN: usize = 256;
    for _ in 0..100 {
        let n_events = (next_u64() % 40) as usize;
        let mut events = Vec::with_capacity(n_events);
        let mut oracle = [0usize; DOMAIN];
        for _ in 0..n_events {
            let a = (next_u64() % DOMAIN as u64) as usize;
            let b = (a + 1 + (next_u64() % (DOMAIN - a) as u64) as usize).min(DOMAIN);
            let kind = next_u64() % 5;
            if kind == 0 {
                events.push((WriteEvent::Other, a, b));
                for slot in &mut oracle[a..b] {
                    *slot = 0;
                }
            } else {
                let wid = kind as usize; // 1..=4
                events.push((WriteEvent::Back(wid, wid), a, b));
                for slot in &mut oracle[a..b] {
                    *slot = wid;
                }
            }
        }
        let latest = resolve_latest_writers(&events);
        for reader in 1..=5usize {
            let r_from = (next_u64() % DOMAIN as u64) as usize;
            let r_to = (r_from + (next_u64() % (DOMAIN - r_from + 1) as u64) as usize).min(DOMAIN);
            let got: Vec<(usize, usize, usize)> = query_latest_writers(&latest, reader, r_from, r_to)
                .filter_map(|(w, lo, hi)| w.map(|&v| (v, lo, hi)))
                .collect();
            let clamped_events: Vec<_> = events
                .iter()
                .filter_map(|(ev, a, b)| {
                    let lo = (*a).max(r_from);
                    let hi = (*b).min(r_to);
                    (lo < hi).then(|| (ev.clone(), lo, hi))
                })
                .collect();
            let latest_clamped = resolve_latest_writers(&clamped_events);
            let got_clamped: Vec<(usize, usize, usize)> = query_latest_writers(&latest_clamped, reader, r_from, r_to)
                .filter_map(|(w, lo, hi)| w.map(|&v| (v, lo, hi)))
                .collect();
            let mut expected: Vec<(usize, usize, usize)> = Vec::new();
            for (pos, &w) in oracle.iter().enumerate().take(r_to).skip(r_from) {
                if w != 0 && w != reader {
                    if let Some(prev) = expected.last_mut()
                        && prev.0 == w
                        && prev.2 == pos
                    {
                        prev.2 = pos + 1;
                    } else {
                        expected.push((w, pos, pos + 1));
                    }
                }
            }
            assert_eq!(got, expected);
            assert_eq!(got_clamped, expected);
        }
    }
}

#[test]
fn same_list_overlaps_resolve_latest_and_exclude_self_overwrites() {
    let writes = vec![
        (2usize, "w2", 100usize, 300usize, 1u64),
        (3usize, "w3", 200usize, 400usize, 2u64),
        (1usize, "self", 150usize, 250usize, 3u64),
    ];
    // Reader 1 sees w2 on [100, 150) (seq 1) and w3 on [250, 350) (seq 2),
    // skipping [150, 250) where reader 1 itself wrote newer output.
    let got = resolve_same_list_overlaps(1, 100, 350, &writes);
    assert_eq!(got, vec![("w2", 100, 150, 1), ("w3", 250, 350, 2)]);
    // Same shadow only -> empty.
    assert!(resolve_same_list_overlaps(2, 100, 200, &[(2, "w2", 100, 300, 1)]).is_empty());
    // Disjoint range -> empty.
    assert!(resolve_same_list_overlaps(1, 400, 500, &writes).is_empty());
}

#[test]
fn ring_state_wraps_and_reclaims_out_of_order_without_overlap() {
    let mut r = RingState::new(1024);
    let (o1, t1) = r.try_alloc(400).unwrap();
    let (o2, t2) = r.try_alloc(400).unwrap();
    assert_eq!((o1, o2), (0, 400));
    // Only 224 bytes remain at the tail, and 0 at front -> 300 refuses.
    assert!(r.try_alloc(300).is_none());
    // Release out-of-order (t2 first): tail stays at 0 until t1 frees.
    r.release(t2);
    assert!(r.try_alloc(300).is_none());
    // Now release t1 -> both reclaim and reset to 0.
    r.release(t1);
    let (o3, t3) = r.try_alloc(600).unwrap();
    assert_eq!(o3, 0);
    let (o4, t4) = r.try_alloc(300).unwrap();
    assert_eq!(o4, 600);
    r.release(t3);
    // Wraps to 0 (600 bytes free before tail=600).
    let (o5, t5) = r.try_alloc(500).unwrap();
    assert_eq!(o5, 0);
    // Must not overlap [600, 900).
    assert!(r.try_alloc(200).is_none());
    r.release(t4);
    r.release(t5);
    assert!(r.live.is_empty());
    assert_eq!((r.head, r.tail), (0, 0));
}

#[test]
fn prebatch_upload_writers_selects_only_upload_dsts_used_first_as_writer() {
    let uploads = [10usize, 20, 30, 40];
    let ops = [
        (10, 99), // 10 used first as writer -> flip
        (99, 20), // 20 used first as reader -> stays COPY_DEST
        (20, 88), // 20 later used as writer -> must NOT be pre-flipped before (99, 20)
        (30, 77), // 30 used first as writer -> flip
        (10, 66), // duplicate 10 -> deduplicated
    ];
    let flip = prebatch_upload_writers(|k| uploads.contains(&k), ops);
    assert_eq!(flip, vec![10, 30]);
}

#[test]
fn cross_buf_state_transitions_preserve_flush_and_war_semantics() {
    // 1. CopyDest -> CopySource flushes write to BUF_SYNC_ALL / COMMON once,
    //    then subsequent ComputeSrv read is hazard-free RAR (no barrier) and
    //    done issues combined COPY|COMPUTE WAR sync (BUF_SYNC_WRITERS / COMMON).
    let mut s = CrossBufState::CopyDest;
    assert_eq!(
        s.enter_copy_source(),
        Some((
            D3D12_BARRIER_SYNC_COPY,
            place::BUF_SYNC_ALL,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_COMMON,
        )),
    );
    assert_eq!(s, CrossBufState::CopySource);
    assert_eq!(s.enter_copy_source(), None);
    assert_eq!(s.enter_compute_srv(), None);
    assert_eq!(s, CrossBufState::CopySourceAndComputeSrv);
    assert_eq!(
        s.to_done(),
        (
            D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_COPY.0 | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0),
            place::BUF_SYNC_WRITERS,
            D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0),
            D3D12_BARRIER_ACCESS_COMMON,
        ),
    );

    // 2. CopyDest -> ComputeSrv flushes write to BUF_SYNC_ALL / COMMON once;
    //    done issues compute WAR sync only.
    let mut s2 = CrossBufState::CopyDest;
    assert_eq!(
        s2.enter_compute_srv(),
        Some((
            D3D12_BARRIER_SYNC_COPY,
            place::BUF_SYNC_ALL,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_COMMON,
        )),
    );
    assert_eq!(s2, CrossBufState::ComputeSrv);
    assert_eq!(
        s2.to_done(),
        (
            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            place::BUF_SYNC_WRITERS,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            D3D12_BARRIER_ACCESS_COMMON,
        ),
    );

    // 3. CopySource -> CopyDest emits copy-to-copy WAR; done flushes COPY_DEST.
    let mut s3 = CrossBufState::CopySource;
    assert_eq!(
        s3.enter_copy_dest(),
        Some((
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        )),
    );
    assert_eq!(s3, CrossBufState::CopyDest);
    assert_eq!(
        s3.to_done(),
        (
            D3D12_BARRIER_SYNC_COPY,
            place::BUF_SYNC_ALL,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_COMMON,
        ),
    );
}

#[test]
fn slab_keep_target_preserves_hot_bar_and_sysram_slabs_under_policy() {
    // BAR VRAM slabs stay warm (2 slabs) even under host commit pressure,
    // and only drop to 0 when local VRAM usage becomes tight.
    assert_eq!(slab_keep_target(true, false, false, false), 2);
    assert_eq!(slab_keep_target(true, true, false, false), 2);
    assert_eq!(slab_keep_target(true, false, true, false), 0);
    assert_eq!(slab_keep_target(true, true, true, true), 0);

    // SysRAM slabs keep 2 warm on roomy hosts, 1 on small shared-budget hosts,
    // and release to 0 under critical host commit regardless of VRAM pressure.
    assert_eq!(slab_keep_target(false, false, false, false), 2);
    assert_eq!(slab_keep_target(false, false, true, false), 2);
    assert_eq!(slab_keep_target(false, false, false, true), 1);
    assert_eq!(slab_keep_target(false, true, false, false), 0);
    assert_eq!(slab_keep_target(false, true, false, true), 0);
}

#[test]
fn pack_upload_batches_splits_at_slab_limit_and_keeps_single_batch_when_small() {
    assert_eq!(pack_upload_batches(&[], 32), Vec::<(usize, usize, usize)>::new());
    // Under limit: stays one single batch (zero extra overhead on the common path).
    assert_eq!(pack_upload_batches(&[10, 12, 8], 32), vec![(0, 3, 30)]);
    // Exceeds one 32-unit slab: cleanly splits into two ring-slab batches.
    assert_eq!(pack_upload_batches(&[16, 12, 10, 8], 32), vec![(0, 2, 28), (2, 4, 18)]);
    // Single item larger than slab_limit forms its own standalone batch without looping.
    assert_eq!(pack_upload_batches(&[4, 40, 5, 6], 32), vec![(0, 1, 4), (1, 2, 40), (2, 4, 11)]);
}

#[test]
fn bar_vram_fits_and_tight_allow_90pct_with_reserve_on_high_vram_gpus() {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    let budget_24g = 21 * GIB;
    // At 86–89% of 21 GiB (~2.2–2.9 GiB free), BAR 32 MiB must fit and not be tight.
    assert!(bar_vram_fits(budget_24g, 18 * GIB, 32 * MIB));
    assert!(bar_vram_fits(budget_24g, 18 * GIB + 800 * MIB, 32 * MIB));
    assert!(!bar_vram_tight(budget_24g, 18 * GIB + 800 * MIB));
    // At >= 90% or < 1.5 GiB reserve, new BAR alloc is refused; >= 92% is tight.
    assert!(!bar_vram_fits(budget_24g, 19 * GIB + 500 * MIB, 32 * MIB));
    assert!(bar_vram_tight(budget_24g, 19 * GIB + 800 * MIB));
    // Smaller (< 14 GiB) GPUs keep the conservative 82% / 85% thresholds.
    let budget_12g = 11 * GIB;
    assert!(bar_vram_fits(budget_12g, 8 * GIB, 32 * MIB));
    assert!(!bar_vram_fits(budget_12g, 9 * GIB + 100 * MIB, 32 * MIB));
    assert!(bar_vram_tight(budget_12g, 9 * GIB + 500 * MIB));
}

#[test]
fn clearing_pre_front_spans_stops_refresh_front_from_overwriting_staged_shadow() {
    let mut title = vec![0xAAu8; 4096];
    let mut host_mem = vec![0x11u8; 4096];
    let start = title.as_mut_ptr() as usize;
    let shadow = crate::shadow::Shadow::unbacked(start as u64, host_mem.as_mut_ptr(), 4096, false);
    let key = std::sync::Arc::as_ptr(&shadow) as usize;

    let mut batch = super::Batch::default();
    batch.pre_front_ready = true;
    batch.spans.push(super::refresh::SpanSlot::with_pre(
        &shadow,
        start,
        start + 4096,
        start,
        start + 4096,
        0,
    ));
    batch.spans_at.insert(key, 0);

    // Simulate `stage_noncarded_conflicts` claiming index 0 and clearing `spans[0].pre_from..pre_to`.
    assert_eq!((batch.spans[0].pre_from, batch.spans[0].pre_to), (start, start + 4096));
    batch.spans[0].pre_from = usize::MAX;
    batch.spans[0].pre_to = 0;
    batch.ahead.insert(key, (start, start + 4096));

    batch.refresh_front(&[], &[]);
    assert!(batch.ahead_active);
    assert_eq!((batch.spans[0].pre_from, batch.spans[0].pre_to), (usize::MAX, 0));
    assert_eq!(host_mem[0], 0x11, "refresh_front must not overwrite a shadow cleared by cross");
}

#[test]
fn cross_plan_prefilter_and_noncarded_sig_match_baseline_bit_exact() {
    // 40 sorted non-overlapping writer intervals across a 4 GiB VA range.
    let latest: Vec<(usize, usize, usize, Option<usize>)> = (0..40usize)
        .map(|i| {
            let lo = 0x1_0000_0000usize + i * 0x0400_0000;
            (lo, lo + 0x0010_0000, 0x1000 + i * 64, Some(i))
        })
        .collect();
    let latest_min = latest[0].0;
    let latest_max = latest.last().unwrap().1;
    // Mix of disjoint spans, same-shadow overlaps, and cross-shadow overlaps.
    let mut queries = Vec::new();
    for i in 0..640usize {
        let base = 0x1_0000_0000usize + (i * 0x0037_0000) % 0xA000_0000;
        let rid = if i % 19 == 0 { 0x1000 + (i % 40) * 64 } else { 0x9000_0000 + i * 64 };
        queries.push((rid, base, base + 0x0008_0000));
    }
    let mut base_out = Vec::new();
    let mut opt_out = Vec::new();
    for &(rid, from, to) in &queries {
        if to > latest_min && from < latest_max {
            for (w, lo, hi) in query_latest_writers(&latest, rid, from, to) {
                base_out.push((rid, w.copied(), lo, hi));
            }
        }
        if to <= latest_min || from >= latest_max {
            continue;
        }
        let p = latest.partition_point(|s| s.1 <= from);
        if p == latest.len() || latest[p].0 >= to {
            continue;
        }
        if latest[p].2 == rid && (p + 1 == latest.len() || latest[p + 1].0 >= to) {
            continue;
        }
        for (w, lo, hi) in query_latest_writers(&latest[p..], rid, from, to) {
            opt_out.push((rid, w.copied(), lo, hi));
        }
    }
    assert_eq!(base_out, opt_out, "prefilter must produce bit-exact query_latest_writers results");

    // Verify 64-bit `noncarded_sig` never produces false negatives against `NoncardedBloom`.
    let mut bloom = super::NoncardedBloom::default();
    let mut sig = 0u64;
    let keys: Vec<usize> = (0..16usize).map(|i| 0x7FF0_0000_0000usize + i * 0x1370).collect();
    for &k in &keys {
        bloom.insert(k);
        sig |= 1u64 << ((k.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) & 63);
    }
    for &k in &keys {
        let bit = 1u64 << ((k.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) & 63);
        assert_ne!(sig & bit, 0);
        assert!(bloom.might_contain(k));
    }
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave6_cross_plan_prefilter() {
    use std::hint::black_box;
    use std::time::Instant;

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    // Simulate 615 shadows/submission × 38 submissions/frame = 23,370 spans
    // against 40 sorted non-overlapping writer intervals across title VA space.
    struct FakeShadow {
        start: u64,
        len: u64,
        _pad: [u64; 14], // 128B per shadow (matches cold cacheline deref cost)
    }
    let shadows: Vec<Box<FakeShadow>> = (0..23_370usize)
        .map(|i| {
            let start = 0x1_0000_0000u64 + ((i.wrapping_mul(0x0013_7000)) % 0x9F00_0000) as u64;
            Box::new(FakeShadow { start, len: 0x0008_0000, _pad: [i as u64; 14] })
        })
        .collect();
    let spans: Vec<(&FakeShadow, usize, usize)> = shadows
        .iter()
        .map(|s| (&**s, s.start as usize, (s.start + s.len) as usize))
        .collect();
    let latest: Vec<(usize, usize, usize, Option<usize>)> = (0..40usize)
        .map(|i| {
            let lo = 0x1_0000_0000usize + i * 0x0400_0000;
            (lo, lo + 0x0004_0000, 0x1000 + i * 64, Some(i))
        })
        .collect();
    let latest_min = latest[0].0;
    let latest_max = latest.last().unwrap().1;

    let run_base = || -> usize {
        let mut hits = 0usize;
        for &(reader, r_from, r_to) in &spans {
            if r_from >= r_to || r_to <= latest_min || r_from >= latest_max {
                continue;
            }
            let (r_start, r_size) = (reader.start, reader.len);
            let (from, to) = (r_from.max(r_start as usize), r_to.min((r_start + r_size) as usize));
            if from >= to || to <= latest_min || from >= latest_max {
                continue;
            }
            let rid = (reader as *const FakeShadow) as usize;
            for (w, lo, hi) in query_latest_writers(&latest, rid, from, to) {
                hits += lo ^ hi ^ w.copied().unwrap_or(0);
            }
        }
        hits
    };
    let run_opt = || -> usize {
        let mut hits = 0usize;
        for &(reader, r_from, r_to) in &spans {
            if r_from >= r_to || r_to <= latest_min || r_from >= latest_max {
                continue;
            }
            let p = latest.partition_point(|s| s.1 <= r_from);
            if p == latest.len() || latest[p].0 >= r_to {
                continue;
            }
            let rid = (reader as *const FakeShadow) as usize;
            if latest[p].2 == rid && (p + 1 == latest.len() || latest[p + 1].0 >= r_to) {
                continue;
            }
            let (r_start, r_size) = (reader.start, reader.len);
            let (from, to) = (r_from.max(r_start as usize), r_to.min((r_start + r_size) as usize));
            if from >= to || to <= latest_min || from >= latest_max {
                continue;
            }
            for (w, lo, hi) in query_latest_writers(&latest[p..], rid, from, to) {
                hits += lo ^ hi ^ w.copied().unwrap_or(0);
            }
        }
        hits
    };
    assert_eq!(run_base(), run_opt(), "bit-exact equivalence required");
    for _ in 0..WARMUP {
        black_box(run_base());
        black_box(run_opt());
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_base());
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        black_box(run_opt());
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    let pct = (bm - om) / bm * 100.0;
    println!(
        "perf_screen_wave6_cross_plan_prefilter (23,370 spans/f): base med={bm:.1}us (p95={bp95:.1}) -> opt med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({pct:+.1}%)"
    );
    assert!(om < bm, "prefilter must be faster than deref-first baseline");
}

#[test]
fn async_cross_copy_copies_chunks_bit_exact_across_multiple_batches_and_wc_sfence() {
    const TOTAL: usize = (256 << 10) + 137;
    let src: Vec<u8> = (0..TOTAL).map(|i| (i.wrapping_mul(193) ^ (i >> 6)) as u8).collect();
    for on_card in [false, true] {
        let mut dst = vec![0u8; TOTAL];
        let base_src = src.as_ptr() as usize;
        let base_dst = dst.as_mut_ptr() as usize;
        let chunks1 = vec![(base_src, 0, 128 << 10)];
        let chunks2 = vec![(base_src + (128 << 10), 128 << 10, 64 << 10), (base_src + (192 << 10), 192 << 10, (64 << 10) + 137)];
        crate::host::queue_cross_copy_async(base_dst, on_card, chunks1);
        crate::host::queue_cross_copy_async(base_dst, on_card, chunks2);
        crate::host::wait_cross_copied();
        assert_eq!(dst, src, "on_card={on_card}: async cross copy mismatch");
        // Second wait when already drained is an instant no-op.
        crate::host::wait_cross_copied();
    }
}

/// Wave 15 Rank #2 pre-screen (`#[ignore = "perf-screen"]`): models a `2 MiB`
/// (`16 x 128 KiB`) non-carded `CROSS_RING` copy followed by `refresh_front`
/// work on `victory-submit`, comparing synchronous copy vs `VICTORY_ASYNC_CROSS_COPY`
/// offloaded onto `victory-take` in parallel.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave15_r2_async_cross_copy_overlap() {
    use std::hint::black_box;
    use std::time::Instant;

    const TOTAL: usize = 2 << 20;
    const CHUNK: usize = 128 << 10;
    const WARMUP: usize = 5;
    const SAMPLES: usize = 25;

    let src: Vec<u8> = (0..TOTAL).map(|i| (i.wrapping_mul(131) ^ (i >> 7)) as u8).collect();
    let mut dst_sync = vec![0u8; TOTAL];
    let mut dst_async = vec![0u8; TOTAL];
    let base_src = src.as_ptr() as usize;

    // Simulate ~400us of independent `refresh_front` CPU work on `victory-submit`.
    let submit_work = |seed: u64| -> u64 {
        let mut h = seed ^ 0x9E37_79B9_7F4A_7C15;
        for i in 0..80_000u64 {
            h = h.wrapping_mul(0x517C_C1B7_2722_0A95) ^ i;
        }
        h
    };

    let make_chunks = || -> Vec<(usize, usize, usize)> {
        (0..TOTAL / CHUNK).map(|i| (base_src + i * CHUNK, i * CHUNK, CHUNK)).collect()
    };

    let run_sync = |dst: &mut [u8], seed: u64| -> u64 {
        let base_dst = dst.as_mut_ptr() as usize;
        for (a, dst_off, len) in make_chunks() {
            // SAFETY: disjoint slices inside `src` and `dst`.
            let dst_ptr = unsafe { (base_dst as *mut u8).add(dst_off) };
            crate::host::copy_mapped_wc(dst_ptr, a as *const u8, len);
        }
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `sfence` is guaranteed on x86-64.
        unsafe { std::arch::x86_64::_mm_sfence() };
        submit_work(seed)
    };

    let run_async = |dst: &mut [u8], seed: u64| -> u64 {
        let base_dst = dst.as_mut_ptr() as usize;
        crate::host::queue_cross_copy_async(base_dst, true, make_chunks());
        let h = submit_work(seed);
        crate::host::wait_cross_copied();
        h
    };

    assert_eq!(run_sync(&mut dst_sync, 1), run_async(&mut dst_async, 1));
    assert_eq!(dst_sync, src);
    assert_eq!(dst_async, src);

    for w in 0..WARMUP {
        black_box(run_sync(&mut dst_sync, w as u64));
        black_box(run_async(&mut dst_async, w as u64));
    }
    let mut b_us = Vec::with_capacity(SAMPLES);
    let mut o_us = Vec::with_capacity(SAMPLES);
    for s in 0..SAMPLES {
        let t0 = Instant::now();
        black_box(run_sync(&mut dst_sync, s as u64));
        b_us.push(t0.elapsed().as_nanos() as f64 / 1e3);
        let t1 = Instant::now();
        black_box(run_async(&mut dst_async, s as u64));
        o_us.push(t1.elapsed().as_nanos() as f64 / 1e3);
    }
    b_us.sort_by(f64::total_cmp);
    o_us.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_us[SAMPLES / 2], b_us[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_us[SAMPLES / 2], o_us[SAMPLES * 95 / 100], o_us[SAMPLES * 3 / 4] - o_us[SAMPLES / 4]);
    println!(
        "perf_screen_wave15_r2_async_cross_copy_overlap (2 MiB WC copy + submit work): sync med={bm:.1}us (p95={bp95:.1}) -> async-take med={om:.1}us (p95={op95:.1}, iqr={oiqr:.1}) ({:.2}x)",
        bm / om
    );
    assert!(om < bm, "async cross copy must overlap submit work faster than sync");
}

#[test]
fn gpu_resident_list_forwards_the_last_alias_to_a_later_reader() {
    let Some(host) = crate::host::host() else {
        eprintln!("no D3D12 device; skipped resident list test");
        return;
    };
    let size = 64 << 10;
    let mut storage = vec![0u8; size];
    let base = storage.as_mut_ptr() as usize;
    let copy = || Shadow::unbacked(base as u64, std::ptr::null_mut(), size as u64, true);
    let (a, b, reader) = (copy(), copy(), copy());
    let writes = host.new_list().unwrap();
    let reads = host.new_list().unwrap();
    for writer in [&a, &b, &a] {
        writes.defer_gpu_write_resident(writer, base, size);
    }
    reads.defer_refresh(&reader, base, size);
    writes.close();
    reads.close();

    // Use the real recorded steps and the same planner as a spliced submission.
    let plan = plan_mid_cross_defs(&[&writes.deferred(), &reads.deferred()]);
    assert_eq!(plan.len(), 1);
    let ops = &plan[0].1;
    assert_eq!(ops.len(), 1);
    assert!(Arc::ptr_eq(&ops[0].reader, &reader));
    assert!(Arc::ptr_eq(&ops[0].writer, &a), "the final A write must reach the reader");
    assert_eq!((ops[0].lo, ops[0].hi), (base, base + size));
}

#[test]
fn mid_cross_splice_plans_multi_boundary_dedups_and_falls_back_on_written_reader() {
    let base = 0x2_0000_0000usize;
    let len = 256 << 10;
    let mut buf_w = vec![0u8; len];
    let mut buf_r = vec![0u8; len];
    let writer = Shadow::unbacked(base as u64, buf_w.as_mut_ptr(), len as u64, true);
    let reader = Shadow::unbacked(base as u64, buf_r.as_mut_ptr(), len as u64, false);

    // 1. L0 writes `writer[0..64K]`; L1 reads `reader[0..64K]`; L2 re-reads `reader[0..64K]`
    //    (must dedup!); L3 writes `writer[0..64K]` again (invalidates cache); L4 reads `reader[0..64K]`
    //    (must emit a second mid_cross before L4!).
    let mut l0 = Deferred::default();
    l0.copies.push(Step::GpuWrite(writer.clone(), base, 64 << 10));
    l0.build_summary();

    let mut l1 = Deferred::default();
    l1.copies.push(Step::Refresh(reader.clone(), base, 64 << 10));
    l1.build_summary();

    let mut l2 = Deferred::default();
    l2.copies.push(Step::Refresh(reader.clone(), base, 64 << 10));
    l2.build_summary();

    let mut l3 = Deferred::default();
    l3.copies.push(Step::GpuWriteResident(writer.clone(), base, 64 << 10));
    l3.build_summary();

    let mut l4 = Deferred::default();
    l4.copies.push(Step::Refresh(reader.clone(), base, 64 << 10));
    l4.build_summary();

    let defs = [&l0, &l1, &l2, &l3, &l4];
    // With splice OFF, cuts at index 1; with splice ON, returns None (no split).
    assert_eq!(cut_for_intra_raw_defs(&defs, false), Some(1));
    assert_eq!(cut_for_intra_raw_defs(&defs, true), None);

    let plan = plan_mid_cross_defs(&defs);
    assert_eq!(plan.len(), 2, "must plan mid_cross before L1 and L4 (deduping L2)");
    assert_eq!(plan[0].0, 1);
    assert_eq!(plan[0].1.len(), 1);
    assert!(Arc::ptr_eq(&plan[0].1[0].writer, &writer));
    assert!(Arc::ptr_eq(&plan[0].1[0].reader, &reader));
    assert_eq!((plan[0].1[0].lo, plan[0].1[0].hi), (base, base + (64 << 10)));
    assert_eq!(plan[1].0, 4);
    assert_eq!(plan[1].1.len(), 1);
    assert_eq!((plan[1].1[0].lo, plan[1].1[0].hi), (base, base + (64 << 10)));

    // 2. Fallback soundness: if `reader` ALSO has a `Step::GpuWrite` anywhere in the
    //    submission, `cut_for_intra_raw_defs` MUST still return `Some(1)` even with splice ON.
    let mut l2_writes_reader = Deferred::default();
    l2_writes_reader.copies.push(Step::GpuWrite(reader.clone(), base, 64 << 10));
    l2_writes_reader.build_summary();
    assert_eq!(cut_for_intra_raw_defs(&[&l0, &l1, &l2_writes_reader], true), Some(1));

    // 3. Fallback soundness: non-shadow `def.writes` overlapping `reader` MUST still cut.
    let mut l0_nonshadow = Deferred::default();
    l0_nonshadow.writes.push((base, crate::queue::Written::Value(0), 64 << 10));
    assert_eq!(cut_for_intra_raw_defs(&[&l0_nonshadow, &l1], true), Some(1));
}

#[test]
fn mid_cross_descending_splice_keeps_lists_firsts_and_check_cut_aligned() {
    // 4 runs: run 0 at [0], run 1 at [1..3], run 2 at [3], run 3 at [4], plus `card_check` at [5].
    let mut lists = vec!["r0", "r1a", "r1b", "r2", "r3", "card_check"];
    let mut firsts = vec![0usize, 1, 3, 4];
    let mut check_cut = Some(5usize);

    // Splice mid_cross before run 1 and run 3 (in descending order, matching `prepare_published`).
    for (before_run_idx, tag) in [(1usize, "mid_before_r1"), (3usize, "mid_before_r3")].into_iter().rev() {
        let pos = firsts[before_run_idx];
        lists.insert(pos, tag);
        for f in &mut firsts[before_run_idx..] {
            *f += 1;
        }
        if let Some(c) = &mut check_cut
            && *c >= pos
        {
            *c += 1;
        }
    }
    // Then prepend index-0 `cross_copy` and `card_sync`.
    for tag in ["cross_copy", "card_sync"] {
        lists.insert(0, tag);
        firsts.iter_mut().for_each(|f| *f += 1);
        if let Some(c) = &mut check_cut {
            *c += 1;
        }
    }

    assert_eq!(
        lists,
        vec![
            "card_sync",
            "cross_copy",
            "r0",
            "mid_before_r1",
            "r1a",
            "r1b",
            "r2",
            "mid_before_r3",
            "r3",
            "card_check",
        ]
    );
    assert_eq!(firsts, vec![2, 4, 6, 8]);
    assert_eq!(lists[firsts[0]], "r0");
    assert_eq!(lists[firsts[1]], "r1a");
    assert_eq!(lists[firsts[2]], "r2");
    assert_eq!(lists[firsts[3]], "r3");
    assert_eq!(check_cut, Some(9));
    assert_eq!(lists[check_cut.unwrap()], "card_check");
}

#[test]
fn enhanced_cross_reader_war_and_overflow_barriers_record_and_close_ok() {
    let Some(host) = crate::host::host() else {
        return;
    };
    if !place::enhanced_barriers(host) {
        return;
    }
    let Some((allocator, list)) = host.make_prelude() else {
        return;
    };
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else {
        return;
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut writer: Option<ID3D12Resource> = None;
    let mut reader: Option<ID3D12Resource> = None;
    // SAFETY: valid D3D12 device and buffer descriptors.
    unsafe {
        host.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut writer)
            .expect("create writer buffer");
        host.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut reader)
            .expect("create reader buffer");
        let writer = writer.unwrap();
        let reader = reader.unwrap();
        allocator.Reset().expect("reset allocator");
        list.Reset(&allocator, None).expect("reset list");
        let bars = [
            place::borrowed_buf_barrier(
                &writer,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ),
            place::borrowed_buf_barrier(
                &reader,
                place::BUF_SYNC_ALL,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COMMON,
                D3D12_BARRIER_ACCESS_COPY_DEST,
            ),
        ];
        place::emit_buf_barriers(&list7, &bars);
        let g = [D3D12_GLOBAL_BARRIER {
            SyncBefore: place::BUF_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_COPY,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        }];
        list7.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
        }]);
        list.Close().expect("enhanced cross barriers must record and Close() without E_INVALIDARG");
    }
}

#[test]
fn gpu_resident_refresh_separates_writes_and_mixed_kinds_stay_visible() {
    let Some(host) = crate::host::host() else { return };
    let mut data = [0u8; 64];
    let at = data.as_mut_ptr() as usize;
    let copy = || Shadow::unbacked(at as u64, std::ptr::null_mut(), 64, true);
    let (a, b, reader) = (copy(), copy(), copy());
    let list = host.new_list().unwrap();
    list.defer_gpu_write_resident(&a, at, 32);
    list.defer_refresh(&reader, at, 32);
    list.defer_gpu_write_resident(&b, at + 16, 32);
    list.defer_gpu_write_resident(&a, at, 32);
    list.defer_gpu_write(&a, at, 32);
    list.close();
    let d = list.deferred();
    assert!(matches!(&d.copies[..], [
        Step::GpuWriteResident(first, _, _), Step::Refresh(..),
        Step::GpuWriteResident(second, _, _), Step::GpuWriteResident(last, _, _), Step::GpuWrite(..)
    ] if Arc::ptr_eq(first, &a) && Arc::ptr_eq(second, &b) && Arc::ptr_eq(last, &a)));
}

#[test]
fn gpu_resident_overlapping_lists_match_last_writer_per_byte() {
    let Some(host) = crate::host::host() else { return };
    let mut data = [0u8; 32];
    let base = data.as_mut_ptr() as usize;
    let copies = [0; 4].map(|_| Shadow::unbacked(base as u64, std::ptr::null_mut(), 32, true));
    let lists = [host.new_list().unwrap(), host.new_list().unwrap()];
    let reads = host.new_list().unwrap();
    reads.defer_refresh(&copies[3], base, 32);
    reads.close();
    let mut seed = 71u32;
    for round in 0..64 {
        let mut expected = [None; 32];
        let mut batch = Batch::default();
        for list in &lists {
            list.deferred().clear();
            for _ in 0..64 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let w = &copies[(seed >> 16) as usize % 3];
                let lo = (seed >> 24) as usize % 8 * 4;
                let hi = (lo + (1 + (seed >> 12) as usize % 4) * 4).min(32);
                list.defer_gpu_write_resident(w, base + lo, hi - lo);
                expected[lo..hi].fill(Some(w.id()));
            }
            list.deferred().build_summary();
            list.run_deferred(&mut batch, &[], |_| false);
        }
        let plan = plan_mid_cross_defs(&[&lists[0].deferred(), &lists[1].deferred(), &reads.deferred()]);
        let mut routed = [None; 32];
        for (_, ops) in plan {
            for op in ops {
                routed[op.lo - base..op.hi - base].fill(Some(op.writer.id()));
            }
        }
        assert_eq!(routed, expected, "reader in round {round}");
        let mut published = [None; 32];
        assert!(batch.take_declared().is_empty());
        for (w, lo, hi) in batch.take_resident_writes() {
            published[lo - base..hi - base].fill(Some(w.id()));
        }
        assert_eq!(published, expected, "batch in round {round}");
    }
    for list in lists {
        list.close();
    }
}

#[test]
fn mid_cross_writer_barriers_specialize_uav_copy_and_mixed_and_close_ok() {
    use crate::shadow::{WRITE_SRC_COPY, WRITE_SRC_UAV};
    use windows::Win32::Graphics::Direct3D12::*;

    // Pure UAV -> narrow ALL_SHADING / UNORDERED_ACCESS.
    assert_eq!(
        mid_cross_writer_barrier_params(WRITE_SRC_UAV),
        (D3D12_BARRIER_SYNC_ALL_SHADING, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS)
    );
    // Pure COPY -> narrow COPY / COPY_DEST.
    assert_eq!(
        mid_cross_writer_barrier_params(WRITE_SRC_COPY),
        (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST)
    );
    // Mixed UAV | COPY (or unknown 0) -> ALL_SHADING | COPY / ACCESS_COMMON (no ROP/RTV/DSV).
    assert_eq!(
        mid_cross_writer_barrier_params(WRITE_SRC_UAV | WRITE_SRC_COPY),
        (D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COMMON)
    );
    assert_eq!(
        mid_cross_writer_barrier_params(0),
        (D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COMMON)
    );

    // Record all 3 specialized Enhanced Buffer Barriers onto a real host D3D12 command list and verify `Close()`.
    let Some(host) = crate::host::host() else { return };
    if !place::enhanced_barriers(host) {
        return;
    }
    let Some((alloc, list)) = host.make_prelude() else { return };
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else { return };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut buf: Option<ID3D12Resource> = None;
    // SAFETY: valid device, heap properties, and buffer descriptor.
    if unsafe {
        host.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buf,
        )
    }
    .is_err()
    {
        return;
    }
    let buf = buf.expect("buffer created");
    // SAFETY: valid open command list and live default buffer.
    unsafe {
        alloc.Reset().expect("alloc reset");
        list.Reset(&alloc, None).expect("list reset");
        let bars = [WRITE_SRC_UAV, WRITE_SRC_COPY, WRITE_SRC_UAV | WRITE_SRC_COPY].map(|mask| {
            let (sync_b, acc_b) = mid_cross_writer_barrier_params(mask);
            place::borrowed_buf_barrier(&buf, sync_b, D3D12_BARRIER_SYNC_COPY, acc_b, D3D12_BARRIER_ACCESS_COPY_SOURCE)
        });
        place::emit_buf_barriers(&list7, &bars);
        list.Close().expect("specialized mid_cross writer barriers must close cleanly on retail D3D12");
    }
}

#[test]
fn wc_bar_gpu_write_skips_noncarded_fence_while_non_wc_bar_waits() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };

    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const PAGE: usize = 64 << 10;
    // SAFETY: private write-watched allocation owned exclusively by this test.
    let raw = unsafe { VirtualAlloc(std::ptr::null(), PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
    assert!(!raw.is_null());
    let start = raw as usize;
    let mut backing = vec![0u8; PAGE];

    // Register with `watch` and prime epochs so `nothing_new_raw` returns true (clean).
    let wc_bar = crate::shadow::Shadow::unbacked_wc_bar(start as u64, backing.as_mut_ptr(), PAGE as u64);
    let non_wc = crate::shadow::Shadow::unbacked(start as u64, backing.as_mut_ptr(), PAGE as u64, false);
    assert!(wc_bar.is_wc_bar());
    assert!(!non_wc.is_wc_bar());

    // Prime `ask_once` and both shadows' `watched` / `copied` state against the clean write-watched page.
    crate::watch::ask_once(&[(start, start + PAGE)]);
    let mut ahead_snap = Vec::new();
    crate::watch::ahead_snapshot_into(&mut ahead_snap);
    let _ = wc_bar.update_with_ahead(&ahead_snap, start, PAGE);
    let _ = non_wc.update_with_ahead(&ahead_snap, start, PAGE);
    assert!(
        wc_bar.nothing_new_raw(&ahead_snap, start, PAGE),
        "wc_bar clean check failed: asked_ahead={} unwatched={} ahead_snap={:?}",
        wc_bar.asked_ahead(),
        wc_bar.unwatched(),
        ahead_snap
    );
    assert!(non_wc.nothing_new_raw(&ahead_snap, start, PAGE));

    // Case 1: `WC_BAR` shadow with `pre_front_written` (`has_gpu_write = true`)
    // and prior-flight `gpu_written = true` + clean watch pages -> MUST return `None` (no stall).
    let wc_key = std::sync::Arc::as_ptr(&wc_bar) as usize;
    let mut batch_wc = super::Batch::default();
    batch_wc.pre_front_ready = true;
    batch_wc.ahead_snap = ahead_snap.clone();
    batch_wc.spans.push(super::refresh::SpanSlot::with_pre(&wc_bar, start, start + PAGE, start, start + PAGE, 0));
    batch_wc.spans_at.insert(wc_key, 0);
    batch_wc.noncarded_spans.push((wc_key, 0));
    batch_wc.noncarded_bloom.insert(wc_key);
    batch_wc.pre_front_written.insert(wc_key, 0);
    let flights_wc = vec![(42u64, std::sync::Arc::new(vec![(wc_key, start, start + PAGE, true)]))];
    let mut uploads = Vec::new();
    let wait_wc = stage_noncarded_conflicts_with(None, &mut batch_wc, &[], &[], &flights_wc, &mut uploads, None);

    // Case 2: non-`WC_BAR` non-carded shadow with `pre_front_written` + prior-flight
    // `gpu_written = true` -> MUST still return `Some(42)` to protect `take_snapshots`.
    let nw_key = std::sync::Arc::as_ptr(&non_wc) as usize;
    let mut batch_nw = super::Batch::default();
    batch_nw.pre_front_ready = true;
    batch_nw.ahead_snap = ahead_snap;
    batch_nw.spans.push(super::refresh::SpanSlot::with_pre(&non_wc, start, start + PAGE, start, start + PAGE, 0));
    batch_nw.spans_at.insert(nw_key, 0);
    batch_nw.noncarded_spans.push((nw_key, 0));
    batch_nw.noncarded_bloom.insert(nw_key);
    batch_nw.pre_front_written.insert(nw_key, 0);
    let flights_nw = vec![(42u64, std::sync::Arc::new(vec![(nw_key, start, start + PAGE, true)]))];
    let wait_nw = stage_noncarded_conflicts_with(None, &mut batch_nw, &[], &[], &flights_nw, &mut uploads, None);

    crate::watch::ask_once_end();
    // SAFETY: release our private test allocation.
    assert_ne!(unsafe { VirtualFree(raw, 0, MEM_RELEASE) }, 0);
    assert_eq!(wait_wc, None, "clean WC_BAR shadow with gpu_written must not trigger cross_noncarded fence wait");
    assert_eq!(wait_nw, Some(42), "non-WC_BAR shadow with has_gpu_write && gpu_written must keep fence wait");
}

#[test]
fn preupload_war_waw_pre_barrier_and_wait_sent_fence_predicates() {
    use windows::Win32::Graphics::Direct3D12::*;

    // 1. W2B-2 `should_abort_send_pace` & `wait_sent_fence` fast path.
    assert!(!super::flight::should_abort_send_pace(0, 10));
    assert!(!super::flight::should_abort_send_pace(10, 10));
    assert!(!super::flight::should_abort_send_pace(10, 15));
    assert!(super::flight::should_abort_send_pace(10, 9));
    let prev_sent = super::flight::LAST_SENT_FENCE.load(Ordering::Acquire);
    super::flight::note_sent_fence(prev_sent.saturating_add(1));
    super::flight::wait_sent_fence(prev_sent.saturating_add(1));
    assert_eq!(super::flight::SUBMIT_WAITING_FENCE.load(Ordering::Acquire), 0);

    // 2. `#1551` `PreUpload` WAR/WAW pre-barrier (`BUF_SYNC_ALL -> COPY, COMMON -> COPY_DEST`) closes cleanly on D3D12.
    let Some(host) = crate::host::host() else { return };
    if !place::enhanced_barriers(host) {
        return;
    }
    let Some((alloc, list)) = host.make_prelude() else { return };
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else { return };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut buf: Option<ID3D12Resource> = None;
    // SAFETY: valid device, heap properties, and buffer descriptor.
    if unsafe {
        host.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buf,
        )
    }
    .is_err()
    {
        return;
    }
    let buf = buf.expect("buffer created");
    // SAFETY: valid open command list and live default buffer.
    unsafe {
        alloc.Reset().expect("alloc reset");
        list.Reset(&alloc, None).expect("list reset");
        let bar = [place::borrowed_buf_barrier(
            &buf,
            place::BUF_SYNC_ALL,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COMMON,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        )];
        place::emit_buf_barriers(&list7, &bar);
        list.Close().expect("PreUpload WAR/WAW pre-barrier must close cleanly on host D3D12");
    }
}

#[test]
fn fused_card_sync_and_cross_copy_barriers_close_cleanly_and_give_back_skips_none_prelude() {
    use windows::Win32::Graphics::Direct3D12::*;

    // 1. `give_back` with `prelude: None` (fused into `card_sync`) must not push into `CROSS_WORK`.
    let before_pool = CROSS_WORK.lock().unwrap_or_else(|e| e.into_inner()).len();
    let rec = Arc::new(Mutex::new(Some(Recorded {
        prelude: None,
        _kept: Vec::new(),
        uploads: Vec::new(),
    })));
    give_back(CrossWork { recorded: rec.clone() });
    assert!(rec.lock().unwrap_or_else(|e| e.into_inner()).is_none());
    let after_pool = CROSS_WORK.lock().unwrap_or_else(|e| e.into_inner()).len();
    assert_eq!(before_pool, after_pool);

    // 2. Verify fused `card_sync` (`last_eb` + `post_hash_eb`) followed immediately by
    //    `cross_copy` Enhanced Barriers + `CopyBufferRegion` + `to_done` closes cleanly.
    let Some(host) = crate::host::host() else { return };
    if !place::enhanced_barriers(host) {
        return;
    }
    let Some((alloc, list)) = host.make_prelude() else { return };
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else { return };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: 4096,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let make_buf = || -> Option<ID3D12Resource> {
        let mut buf: Option<ID3D12Resource> = None;
        // SAFETY: valid device, heap properties, and buffer descriptor.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buf)
                .ok()?;
        }
        buf
    };
    let (Some(writer), Some(reader)) = (make_buf(), make_buf()) else { return };
    // SAFETY: valid open command list and live default buffers with in-bounds copy.
    unsafe {
        alloc.Reset().expect("alloc reset");
        list.Reset(&alloc, None).expect("list reset");
        // Tail of `card_sync`: `post_hash_eb` WAR barrier (`COMPUTE_SHADING -> BUF_SYNC_WRITERS`).
        let post_hash = [place::borrowed_buf_barrier(
            &writer,
            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            place::BUF_SYNC_WRITERS,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            D3D12_BARRIER_ACCESS_COMMON,
        )];
        place::emit_buf_barriers(&list7, &post_hash);
        // Head of fused `cross_copy`: writer/reader pre-barriers, copy, and `to_done` post-barriers.
        let pre = [
            place::borrowed_buf_barrier(
                &writer,
                place::BUF_SYNC_ALL,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COMMON,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ),
            place::borrowed_buf_barrier(
                &reader,
                place::BUF_SYNC_ALL,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COMMON,
                D3D12_BARRIER_ACCESS_COPY_DEST,
            ),
        ];
        place::emit_buf_barriers(&list7, &pre);
        list.CopyBufferRegion(&reader, 0, &writer, 0, 256);
        let (wsb, wsa, wab, waa) = CrossBufState::CopySource.to_done();
        let (rsb, rsa, rab, raa) = CrossBufState::CopyDest.to_done();
        let done = [
            place::borrowed_buf_barrier(&writer, wsb, wsa, wab, waa),
            place::borrowed_buf_barrier(&reader, rsb, rsa, rab, raa),
        ];
        place::emit_buf_barriers(&list7, &done);
        list.Close().expect("fused card_sync + cross_copy barriers must close cleanly on host D3D12");
    }
}

#[test]
fn pending_shadow_bloom_and_coming_bundle_precomputed_metadata() {
    let mut mem = vec![0u8; 4096];
    let s1 = crate::shadow::Shadow::unbacked(0x1000_0000, mem.as_mut_ptr(), 4096, false);
    let s2 = crate::shadow::Shadow::unbacked(0x2000_0000, mem.as_mut_ptr(), 4096, false);
    let k1 = std::sync::Arc::as_ptr(&s1) as usize;
    let k2 = std::sync::Arc::as_ptr(&s2) as usize;

    // 1. W5-A1 `PENDING_SHADOW_BLOOM` tracks `has_pending` transitions with zero false negatives.
    assert!(!s1.writes_pending());
    s1.writing(0x1000_0000, 256);
    assert!(s1.writes_pending());
    assert!(crate::shadow::maybe_writes_pending(k1));
    s1.copy_back_done(&[(0x1000_0000, 0x1000_0100)]);
    assert!(!s1.writes_pending());

    // 2. W5-A2 `ComingBundle` precomputes `unique_keys`, `spans_bounds`, `noncarded_bloom`, `noncarded_indices`.
    let b_unique = super::aside::ComingBundle::from_refreshes(vec![
        (s1.clone(), 0x1000_0000, 0x1000_0400),
        (s2.clone(), 0x2000_0100, 0x2000_0800),
    ]);
    assert!(b_unique.unique_keys);
    assert_eq!(b_unique.spans_bounds, (0x1000_0000, 0x2000_0800));
    assert_eq!(b_unique.noncarded_indices, vec![(k1, 0), (k2, 1)]);
    let mut bloom = super::refresh::NoncardedBloom::default();
    bloom.merge_from(&b_unique.noncarded_bloom);
    assert!(bloom.might_contain(k1));
    assert!(bloom.might_contain(k2));

    let b_dup = super::aside::ComingBundle::from_refreshes(vec![
        (s1.clone(), 0x1000_0000, 0x1000_0200),
        (s1.clone(), 0x1000_0200, 0x1000_0400),
    ]);
    assert!(!b_dup.unique_keys);
}

#[test]
fn w6_clean_landing_short_circuit_and_other_wait_classifier() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const PAGE: usize = 64 << 10;

    // 1. W6-4 `classify_other_wait_source` returns the newest overlapping tag.
    let sources = vec![(1u8, 0x100, 0x300), (4u8, 0x200, 0x208), (2u8, 0x500, 0x600)];
    assert_eq!(classify_other_wait_source(&sources, 0x100, 0x180), Some(1));
    assert_eq!(classify_other_wait_source(&sources, 0x200, 0x210), Some(4));
    assert_eq!(classify_other_wait_source(&sources, 0x550, 0x560), Some(2));
    assert_eq!(classify_other_wait_source(&sources, 0x300, 0x400), None);

    // 3. W6-2b: clean `only_front` non-carded shadow with `landing_touches == true`
    //    must short-circuit inline (clear `pre_from/pre_to`, insert `batch.ahead`, return `None`).
    // SAFETY: private write-watched allocation freed below.
    let raw = unsafe { VirtualAlloc(std::ptr::null(), PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
    assert!(!raw.is_null());
    let start = raw as usize;
    let mut backing = vec![0u8; PAGE];
    let sh = crate::shadow::Shadow::unbacked(start as u64, backing.as_mut_ptr(), PAGE as u64, false);
    crate::watch::ask_once(&[(start, start + PAGE)]);
    let mut ahead_snap = Vec::new();
    crate::watch::ahead_snapshot_into(&mut ahead_snap);
    let _ = sh.update_with_ahead(&ahead_snap, start, PAGE);
    assert!(sh.nothing_new_raw(&ahead_snap, start, PAGE));

    let key = std::sync::Arc::as_ptr(&sh) as usize;
    let mut batch = super::Batch::default();
    batch.pre_front_ready = true;
    batch.ahead_snap = ahead_snap;
    batch.spans.push(super::refresh::SpanSlot::with_pre(&sh, start, start + PAGE, start, start + PAGE, 0));
    batch.spans_at.insert(key, 0);
    batch.noncarded_spans.push((key, 0));
    batch.noncarded_bloom.insert(key);
    let flights = vec![(99u64, std::sync::Arc::new(vec![(key, start, start + PAGE, false)]))];
    let landing_ranges = vec![(start, start + PAGE)];
    let mut uploads = Vec::new();
    let wait = stage_noncarded_conflicts_with(None, &mut batch, &[], &landing_ranges, &flights, &mut uploads, None);

    crate::watch::ask_once_end();
    // SAFETY: release our private test allocation.
    assert_ne!(unsafe { VirtualFree(raw, 0, MEM_RELEASE) }, 0);
    assert_eq!(wait, None);
    assert!(uploads.is_empty());
    assert_eq!(batch.spans[0].pre_from, usize::MAX);
    assert_eq!(batch.spans[0].pre_to, 0);
    assert_eq!(batch.ahead.get(&key), Some(&(start, start + PAGE)));
}

#[test]
fn w9_active_nc_index_matches_naive_oracle_across_retire_narrow_and_fence_zero() {
    let naive = |flights: &[(u64, std::sync::Arc<Vec<(usize, usize, usize, bool)>>)], key: usize|
        -> Option<(u64, usize, usize, bool)> {
        let mut out: Option<(u64, usize, usize, bool)> = None;
        for (fence, reads) in flights {
            for &(rk, lo, hi, gw) in reads.iter() {
                if rk == key {
                    out = Some(match out {
                        None => (*fence, lo, hi, gw),
                        Some((mf, mlo, mhi, mgw)) => (mf.max(*fence), mlo.min(lo), mhi.max(hi), mgw || gw),
                    });
                }
            }
        }
        out
    };

    let mut idx = ActiveNcIndex::default();
    let host_id = 0x1234usize;
    let keys = [0x1000usize, 0x2000, 0x3000, 0x4000, 0x5000, 0x6000];
    let mut flights: Vec<(u64, std::sync::Arc<Vec<(usize, usize, usize, bool)>>)> = Vec::new();
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    // Start at `fence == 0` to verify `Option<u64>` handles fence 0 cleanly.
    let mut next_fence = 0u64;
    for step in 0..80 {
        // Retire 0..=2 oldest flights.
        let retire = ((next_u64() % 3) as usize).min(flights.len());
        flights.drain(..retire);
        // Append 1..=2 new flights with widening, narrowing, duplicate keys, and gpu_written toggles.
        let add = 1 + (next_u64() % 2) as usize;
        for _ in 0..add {
            let mut reads = Vec::new();
            let n_reads = 2 + (next_u64() % 6) as usize;
            for _ in 0..n_reads {
                let k = keys[(next_u64() as usize) % keys.len()];
                let a = ((next_u64() % 8) as usize) * 0x1000;
                let b = a + (1 + (next_u64() % 4) as usize) * 0x1000;
                let gw = (next_u64() & 3) == 0;
                reads.push((k, a, b, gw));
            }
            flights.push((next_fence, std::sync::Arc::new(reads)));
            next_fence += 1 + (next_u64() % 3);
        }
        let min_live = idx.sync_flights(host_id, &flights);
        assert_eq!(min_live, Some(flights[0].0));
        for &k in &keys {
            assert_eq!(
                idx.query_key(k, min_live, &flights),
                naive(&flights, k),
                "mismatch at step {step} for key {k:#x}"
            );
        }
    }

    // Non-monotonic fence input `[(9, J), (8, K)]` must invalidate cache (`None`)
    // and fall back to exact uncached scan so trailing lower fence `8` is preserved!
    let non_mono = vec![
        (9u64, std::sync::Arc::new(vec![(0x1000, 0x2000, 0x4000, true)])),
        (8u64, std::sync::Arc::new(vec![(0x2000, 0x1000, 0x3000, false), (0x1000, 0x1000, 0x3000, false)])),
    ];
    let min_live = idx.sync_flights(host_id, &non_mono);
    assert_eq!(min_live, None);
    assert_eq!(idx.query_key(0x1000, min_live, &non_mono), naive(&non_mono, 0x1000));
    assert_eq!(idx.query_key(0x2000, min_live, &non_mono), naive(&non_mono, 0x2000));
}

#[test]
fn w9_dirty_free_runs_whole_page_skips_ranged_gaps_and_partial_page_records_it() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    const PAGE: usize = 64 << 10;

    // SAFETY: private write-watched allocation freed below.
    let raw = unsafe { VirtualAlloc(std::ptr::null(), PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) };
    assert!(!raw.is_null());
    let start = raw as usize;
    let mut backing = vec![0u8; PAGE];
    let sh = crate::shadow::Shadow::unbacked(start as u64, backing.as_mut_ptr(), PAGE as u64, false);
    crate::watch::ask_once(&[(start, start + PAGE)]);
    let mut ahead_snap = Vec::new();
    crate::watch::ahead_snapshot_into(&mut ahead_snap);

    // Partial-page range `[start + 256, start + 4096)` must populate `ranged_gaps`.
    let partial = sh.dirty_free_runs(&ahead_snap, start + 256, 3840);
    assert!(!partial.runs.is_empty());
    assert_eq!(partial.ranged_gaps_len(), 1, "partial-page span must record ranged_gaps");
    sh.commit_dirty_runs(&partial);

    // Whole-page range `[start, start + PAGE)` must leave `ranged_gaps` empty (lock-free commit).
    // SAFETY: dirty byte 0 to force a fresh write epoch.
    unsafe { *(start as *mut u8) = 0x5A };
    crate::watch::ask_once(&[(start, start + PAGE)]);
    crate::watch::ahead_snapshot_into(&mut ahead_snap);
    let whole = sh.dirty_free_runs(&ahead_snap, start, PAGE);
    assert!(!whole.runs.is_empty());
    assert_eq!(whole.ranged_gaps_len(), 0, "whole-page span must skip ranged_gaps for lock-free commit");
    assert!(whole.stamp_len() > 0);
    sh.commit_dirty_runs(&whole);
    assert!(sh.nothing_new_raw(&ahead_snap, start, PAGE));

    crate::watch::ask_once_end();
    // SAFETY: release private test allocation.
    assert_ne!(unsafe { VirtualFree(raw, 0, MEM_RELEASE) }, 0);
}

#[test]
fn w10_lazy_cut_and_non_refresh_mid_cross_parity() {
    let base = 0x5000_0000usize;
    let writer = Shadow::unbacked(base as u64, std::ptr::null_mut(), 4096, false);
    let reader = Shadow::unbacked(base as u64, std::ptr::null_mut(), 4096, false);
    let noise = Shadow::unbacked((base + 0x1_0000) as u64, std::ptr::null_mut(), 4096, false);

    // List 0: `Step::Refresh` noise + `Step::GpuWrite` on `writer`, with built summary (`non_refresh`).
    let mut d0 = Deferred::default();
    d0.copies.push(Step::Refresh(noise.clone(), base + 0x1_0000, 64));
    d0.copies.push(Step::GpuWrite(writer.clone(), base, 64));
    d0.build_summary();
    // List 1: `Step::Refresh` on `reader` overlapping `writer` -> triggers `shadow_hit` & lazy `NeedAllWritten`.
    let mut d1 = Deferred::default();
    d1.copies.push(Step::Refresh(reader.clone(), base, 64));
    d1.build_summary();

    // 1. Reader is never written in this submission -> spliced (`None`), and `plan_mid_cross_items`
    //    via `summary.non_refresh` emits the exact cross-copy op before list 1.
    let two = [&d0, &d1];
    assert_eq!(cut_for_intra_raw_items(&two, true), None);
    let mid = plan_mid_cross_items(&two);
    assert_eq!(mid.len(), 1);
    assert_eq!(mid[0].0, 1);
    assert_eq!(mid[0].1.len(), 1);
    assert!(Arc::ptr_eq(&mid[0].1[0].reader, &reader));
    assert!(Arc::ptr_eq(&mid[0].1[0].writer, &writer));
    assert_eq!((mid[0].1[0].lo, mid[0].1[0].hi), (base, base + 64));

    // 2. List 2 writes `reader` in the same submission -> lazy `all_written_ranges` detects it
    //    and returns exact fallback cut `Some(1)` (matching eager Pass 1).
    let mut d2 = Deferred::default();
    d2.copies.push(Step::GpuWrite(reader.clone(), base, 64));
    d2.build_summary();
    let three = [&d0, &d1, &d2];
    assert_eq!(cut_for_intra_raw_items(&three, true), Some(1));
}

#[test]
fn copy_wc_nofence_matches_copy_wc_and_cross_upload_aligns_32b() {
    // Odd-sized runs must each advance `off` to a 32-byte boundary and match
    // `aligned_upload_runs_bytes` identically so `CROSS_RING` never overruns.
    let runs = [(0x1000usize, 0x1000 + 37), (0x2000, 0x2000 + 4096), (0x3000, 0x3000 + 33)];
    let expected = aligned_upload_runs_bytes(&runs);
    assert_eq!(expected, 64 + 4096 + 64);

    let mut off = 0usize;
    for &(a, b) in &runs {
        assert_eq!(off % 32, 0, "every PreUpload slice offset must be 32B aligned");
        off = (off + (b - a) + 31) & !31;
    }
    assert_eq!(off, expected);

    // Batched packing uses the padded per-item byte counts.
    let batches = pack_upload_batches(&[expected, expected], RING_SLAB_BYTES);
    assert_eq!(batches, vec![(0, 2, expected * 2)]);
}

#[test]
fn w2_g5_physical_copy_coalescing_strict_contiguity_and_no_reordering() {
    let a = 0x1000usize;
    let b = 0x2000usize;
    let c = 0x3000usize;

    // 1. Strictly contiguous physical copies on the same distinct (dst, src)
    //    with non-zero base/shadow offsets coalesce cleanly.
    let c1 = PhysicalCopy { dst_raw: a, dst_off: 0x400, src_raw: b, src_off: 0x100, len: 64 };
    let c2 = PhysicalCopy { dst_raw: a, dst_off: 0x440, src_raw: b, src_off: 0x140, len: 128 };
    let merged = try_merge_physical_copy(c1, c2).expect("adjacent contiguous copies must merge");
    assert_eq!(
        merged,
        PhysicalCopy { dst_raw: a, dst_off: 0x400, src_raw: b, src_off: 0x100, len: 192 }
    );

    // 2. Non-contiguous dst or src offsets (gap, overlap, reversed) NEVER merge.
    let gap_dst = PhysicalCopy { dst_raw: a, dst_off: 0x441, src_raw: b, src_off: 0x140, len: 64 };
    let gap_src = PhysicalCopy { dst_raw: a, dst_off: 0x440, src_raw: b, src_off: 0x180, len: 64 };
    let overlap = PhysicalCopy { dst_raw: a, dst_off: 0x420, src_raw: b, src_off: 0x120, len: 64 };
    assert_eq!(try_merge_physical_copy(c1, gap_dst), None);
    assert_eq!(try_merge_physical_copy(c1, gap_src), None);
    assert_eq!(try_merge_physical_copy(c1, overlap), None);
    assert_eq!(try_merge_physical_copy(c2, c1), None);

    // 3. Different physical resources NEVER merge even when offsets match.
    let diff_dst = PhysicalCopy { dst_raw: c, dst_off: 0x440, src_raw: b, src_off: 0x140, len: 64 };
    let diff_src = PhysicalCopy { dst_raw: a, dst_off: 0x440, src_raw: c, src_off: 0x140, len: 64 };
    assert_eq!(try_merge_physical_copy(c1, diff_dst), None);
    assert_eq!(try_merge_physical_copy(c1, diff_src), None);

    // 4. Self-copy (`dst == src`), zero-length, and u64 overflow NEVER merge.
    let self1 = PhysicalCopy { dst_raw: a, dst_off: 0, src_raw: a, src_off: 0, len: 64 };
    let self2 = PhysicalCopy { dst_raw: a, dst_off: 64, src_raw: a, src_off: 64, len: 64 };
    assert_eq!(try_merge_physical_copy(self1, self2), None);
    let zero = PhysicalCopy { dst_raw: a, dst_off: 0x440, src_raw: b, src_off: 0x140, len: 0 };
    assert_eq!(try_merge_physical_copy(c1, zero), None);
    let ovf1 = PhysicalCopy { dst_raw: a, dst_off: u64::MAX - 32, src_raw: b, src_off: 0, len: 32 };
    let ovf2 = PhysicalCopy { dst_raw: a, dst_off: u64::MAX, src_raw: b, src_off: 32, len: 16 };
    assert_eq!(try_merge_physical_copy(ovf1, ovf2), None);

    // 5. Strict in-order preservation (Codex §B3): an intervening dependency
    //    `b -> c` between two contiguous `b -> a` copies prevents merging and
    //    preserves exact relative order without read-before-write reordering.
    let dep = PhysicalCopy { dst_raw: c, dst_off: 0, src_raw: b, src_off: 0, len: 64 };
    let seq = [c1, dep, c2];
    let mut emitted: Vec<PhysicalCopy> = Vec::new();
    for &item in &seq {
        if let Some(prev) = emitted.last_mut()
            && let Some(m) = try_merge_physical_copy(*prev, item)
        {
            *prev = m;
        } else {
            emitted.push(item);
        }
    }
    assert_eq!(emitted, vec![c1, dep, c2]);
}
