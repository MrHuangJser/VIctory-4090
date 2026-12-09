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
