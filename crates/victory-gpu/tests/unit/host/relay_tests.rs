use super::{flagged_pieces, landable};

/// Two flights and what follows each: nothing of the second lands
/// before the card has run it, and nothing behind a flight lands
/// before the flight.
#[test]
fn flights_land_in_the_order_they_were_sent() {
    // Flight (fence 5), its write, a signal, flight (fence 6), its write.
    let line = [Some(5), None, None, Some(6), None];
    assert_eq!(landable(&line, 4), 0);
    assert_eq!(landable(&line, 5), 3);
    assert_eq!(landable(&line, 6), 5);
    assert_eq!(landable(&line, u64::MAX), 5);
    // Signals with no flight ahead land at once; behind one they wait.
    assert_eq!(landable(&[None, None], 0), 2);
    assert_eq!(landable(&[None, Some(9), None], 8), 1);
    assert_eq!(landable(&[], 3), 0);
    // After the first three landed, the rest when its turn comes.
    assert_eq!(landable(&line[3..], 5), 0);
    assert_eq!(landable(&line[3..], 6), 2);
}

/// A piece flagged under one range of a plan is fetched under every
/// range that holds a part of it; pieces of other copies are not.
#[test]
fn a_piece_flagged_under_one_range_is_fetched_under_all() {
    let (a, b) = (0x1000usize, 0x2000usize);
    // Copy a: piece 3 under two ranges, flagged under the first only;
    // piece 4 not flagged; copy b: piece 3 not flagged, piece 9 flagged.
    let flags = [(a, 3, true), (a, 4, false), (a, 3, false), (b, 3, false), (b, 9, true)];
    let fetch = flagged_pieces(&flags);
    assert!(fetch.contains(&(a, 3)));
    assert!(!fetch.contains(&(a, 4)));
    assert!(!fetch.contains(&(b, 3)));
    assert!(fetch.contains(&(b, 9)));
    assert_eq!(fetch.len(), 2);
}

#[test]
fn collect_flagged_range_and_slice_lookup_match_flagged_pieces() {
    let (a, b) = (0x1000usize, 0x2000usize);
    let differs = [0u32, 1, 0, 3, 2, 1, 0];
    let mut collected = Vec::new();
    super::collect_flagged_range(
        &mut collected,
        super::FlaggedSpan { copy: a, id: 1, first: 10, pieces: 4, at: 0, compared: true },
        &differs,
        None,
    );
    super::collect_flagged_range(
        &mut collected,
        super::FlaggedSpan { copy: a, id: 1, first: 11, pieces: 3, at: 4, compared: true },
        &differs,
        None,
    );
    super::collect_flagged_range(
        &mut collected,
        super::FlaggedSpan { copy: b, id: 2, first: 0, pieces: 2, at: 99, compared: false },
        &differs,
        None,
    );
    collected.sort_unstable();
    collected.dedup();
    assert_eq!(collected, vec![(a, 11), (a, 12), (a, 13), (b, 0), (b, 1)]);
    assert_eq!(super::flagged_in_range(&collected, a, 10, 3), &[(a, 11), (a, 12)]);
    assert_eq!(super::flagged_in_range(&collected, a, 14, 5), &[]);
    assert_eq!(super::flagged_in_range(&collected, b, 0, 2), &[(b, 0), (b, 1)]);
}

#[test]
fn early_signal_prefix_unblocks_leading_signals_without_reordering_writebacks() {
    use super::early_signal_prefix;
    // Pure-read/present flight + write + signal ahead of a writeback flight:
    // prefix = 3 unblocks the fence before `relay_card_back` blocks on the writeback flight.
    assert_eq!(early_signal_prefix(&[Some(false), None, None, Some(true), None]), 3);
    // Standalone leading signal ahead of writeback flight: prefix = 1.
    assert_eq!(early_signal_prefix(&[None, Some(true), None]), 1);
    // Writeback flight first: NEVER reorder signals behind it (prefix = 0).
    assert_eq!(early_signal_prefix(&[Some(true), None, Some(false), None]), 0);
    // No writeback flights at all: nothing blocks anyway (prefix = 0).
    assert_eq!(early_signal_prefix(&[Some(false), None, Some(false), None]), 0);
    // Pure-read flight with no following signal/write before writeback: nothing to unblock (prefix = 0).
    assert_eq!(early_signal_prefix(&[Some(false), Some(true), None]), 0);
    assert_eq!(early_signal_prefix(&[]), 0);
}

#[test]
fn range_has_flagged_matches_collect_flagged_range_and_suspects() {
    use super::{FlaggedSpan, collect_flagged_range, range_has_flagged, torn};
    let clean = [0u32; 8];
    let dirty = [0u32, 0, 1, 0, 0, 0, 0, 0];
    let cases = [
        FlaggedSpan { copy: 0x1000, id: 1, first: 0, pieces: 4, at: 0, compared: true },
        FlaggedSpan { copy: 0x1000, id: 1, first: 4, pieces: 4, at: 4, compared: true },
        FlaggedSpan { copy: 0x2000, id: 2, first: 0, pieces: 2, at: 0, compared: false },
        FlaggedSpan { copy: 0x2000, id: 2, first: 0, pieces: 0, at: 0, compared: false },
        // Out-of-bounds compare slot must conservatively return true.
        FlaggedSpan { copy: 0x3000, id: 3, first: 0, pieces: 4, at: 6, compared: true },
    ];
    let mut suspects = torn::Suspects::default();
    suspects.fetched((1, 5), false);
    for differs in [&clean[..], &dirty[..]] {
        for susp in [None, Some(&suspects)] {
            for span in &cases {
                let mut collected = Vec::new();
                collect_flagged_range(
                    &mut collected,
                    FlaggedSpan {
                        copy: span.copy,
                        id: span.id,
                        first: span.first,
                        pieces: span.pieces,
                        at: span.at,
                        compared: span.compared,
                    },
                    differs,
                    susp,
                );
                let fast = range_has_flagged(
                    FlaggedSpan {
                        copy: span.copy,
                        id: span.id,
                        first: span.first,
                        pieces: span.pieces,
                        at: span.at,
                        compared: span.compared,
                    },
                    differs,
                    susp,
                );
                assert_eq!(fast, !collected.is_empty(), "mismatch for id={} first={} compared={}", span.id, span.first, span.compared);
            }
        }
    }
    // 0-changed CardPlan range returns false so `early_signal_prefix` unblocks leading fences.
    assert!(!range_has_flagged(
        FlaggedSpan { copy: 0x1000, id: 9, first: 0, pieces: 8, at: 0, compared: true },
        &clean,
        None,
    ));
}

#[test]
#[ignore = "perf-screen"]
fn perf_screen_wave10_p1_range_has_flagged() {
    use std::hint::black_box;
    use std::time::Instant;
    use super::{FlaggedSpan, collect_flagged_range, range_has_flagged};

    const WARMUP: usize = 6;
    const SAMPLES: usize = 25;
    const RANGES: usize = 128;
    const PIECES_PER_RANGE: u32 = 8;
    let differs = vec![0u32; RANGES * PIECES_PER_RANGE as usize];
    let spans: Vec<FlaggedSpan> = (0..RANGES)
        .map(|i| FlaggedSpan {
            copy: 0x10_0000 + i * 64,
            id: i as u64 + 1,
            first: 0,
            pieces: PIECES_PER_RANGE,
            at: (i as u32) * PIECES_PER_RANGE,
            compared: true,
        })
        .collect();

    let run_old = || -> bool {
        let mut out = Vec::new();
        for s in &spans {
            collect_flagged_range(
                &mut out,
                FlaggedSpan {
                    copy: s.copy,
                    id: s.id,
                    first: s.first,
                    pieces: s.pieces,
                    at: s.at,
                    compared: s.compared,
                },
                black_box(&differs),
                None,
            );
        }
        !out.is_empty()
    };
    let run_new = || -> bool {
        for s in &spans {
            if range_has_flagged(
                FlaggedSpan {
                    copy: s.copy,
                    id: s.id,
                    first: s.first,
                    pieces: s.pieces,
                    at: s.at,
                    compared: s.compared,
                },
                black_box(&differs),
                None,
            ) {
                return true;
            }
        }
        false
    };
    assert_eq!(run_old(), run_new());
    assert!(!run_new(), "0-changed CardPlan must NOT require writeback");

    for _ in 0..WARMUP {
        black_box(run_old());
        black_box(run_new());
    }
    let mut b_ns = Vec::with_capacity(SAMPLES);
    let mut o_ns = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let t0 = Instant::now();
        for _ in 0..100 {
            black_box(run_old());
        }
        b_ns.push(t0.elapsed().as_nanos() as f64 / 100.0);

        let t1 = Instant::now();
        for _ in 0..100 {
            black_box(run_new());
        }
        o_ns.push(t1.elapsed().as_nanos() as f64 / 100.0);
    }
    b_ns.sort_by(f64::total_cmp);
    o_ns.sort_by(f64::total_cmp);
    let (bm, bp95) = (b_ns[SAMPLES / 2], b_ns[SAMPLES * 95 / 100]);
    let (om, op95, oiqr) = (o_ns[SAMPLES / 2], o_ns[SAMPLES * 95 / 100], o_ns[SAMPLES * 3 / 4] - o_ns[SAMPLES / 4]);
    let pct = (bm - om) / bm * 100.0;
    println!(
        "perf_screen_wave10_p1_range_has_flagged (128 ranges x 8 pieces, 0-changed): collect med={bm:.1}ns (p95={bp95:.1}) -> range_has_flagged med={om:.1}ns (p95={op95:.1}, iqr={oiqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn lazy_cpu_eager_promotion_and_owner_tracking() {
    use super::{is_cpu_eager, is_gpu_resident_owner, materialize_gpu_resident_block, promote_cpu_eager};
    let shadow_id = 987_654_321u64;
    let piece = 42u32;
    assert!(!is_cpu_eager(shadow_id, piece));
    promote_cpu_eager(shadow_id, piece);
    assert!(is_cpu_eager(shadow_id, piece));
    assert!(!is_gpu_resident_owner(0x7777_0000, shadow_id));
    // Materializing an unknown block must be a clean no-op.
    materialize_gpu_resident_block(0x7777_0000);
    // Wave 11B-2: HWRT source ranges register all covered 64 KiB blocks.
    let base = 0x8888_0000usize;
    assert!(!super::is_hwrt_source_block(base));
    super::mark_hwrt_source_range(base + 0x100, base + 0x1_0200);
    assert!(super::is_hwrt_source_block(base));
    assert!(super::is_hwrt_source_block(base + 0x1_0000));
    assert!(!super::is_hwrt_source_block(base + 0x2_0000));
}
