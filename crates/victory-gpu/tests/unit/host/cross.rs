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
