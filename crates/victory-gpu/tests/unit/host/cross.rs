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
    batch.spans.push((shadow.clone(), start, start + 4096));
    batch.spans_at.insert(key, 0);
    batch.pre_front_spans.push((start, start + 4096));
    batch.front_given.push(0);
    batch.front_post_refresh.push(false);

    // Simulate `stage_noncarded_conflicts` claiming index 0 and clearing `pre_front_spans[0]`.
    assert_eq!(batch.pre_front_spans.first().copied(), Some((start, start + 4096)));
    batch.pre_front_spans[0] = (usize::MAX, 0);
    batch.ahead.insert(key, (start, start + 4096));

    batch.refresh_front(&[], &[]);
    assert_eq!(batch.ahead_spans[0], (usize::MAX, 0));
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
