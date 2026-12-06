use super::{CardSpan, PIECE, card_hashed_of, card_piece_of, card_piece_runs_of, card_span_of, joined, joined_piece_runs};

#[test]
fn card_piece_runs_bitset_matches_joined_piece_runs() {
    let check = |start: usize, len: usize, ranges: &[(usize, usize)]| {
        let want: Vec<(u32, u32)> = joined_piece_runs(
            ranges
                .iter()
                .filter_map(|&(a, b)| {
                    let to = b.min(len);
                    (to > 0).then(|| card_span_of(start, a.min(to - 1), to))
                })
                .collect(),
        )
        .into_iter()
        .map(|s| (s.first, s.pieces))
        .collect();
        let got: Vec<(u32, u32)> = card_piece_runs_of(start, len, ranges)
            .into_iter()
            .map(|s| (s.first, s.pieces))
            .collect();
        assert_eq!(got, want, "start={start:#x} len={len:#x} ranges={ranges:?}");
    };

    let start = 0x1000_1234usize;
    let len = PIECE * 200 + 777;
    check(
        start,
        len,
        &[
            (0, 16),
            (PIECE * 63 - 10, PIECE * 65 + 20),
            (PIECE * 66, PIECE * 135),
            (PIECE * 199, len + 1024),
            (PIECE * 3, PIECE * 3 + 4),
            (PIECE * 4, PIECE * 4 + 4),
            (PIECE * 3 + 12, PIECE * 3 + 16),
        ],
    );
    assert!(card_piece_runs_of(start, len, &[]).is_empty());
    assert!(card_piece_runs_of(start, 0, &[(0, 16)]).is_empty());
    assert!(card_piece_runs_of(start, len, &[(0, 0), (16, 0)]).is_empty());

    // `skew == 0`, `total_pieces % 64 == 0` with last bit set, full 64-bit
    // single-word run (`count == 64`), and odd `a >= b` / `a >= len` inputs.
    check(0x2000_0000, PIECE * 128, &[(0, PIECE * 64), (PIECE * 127, PIECE * 128)]);
    check(0x2000_0000, PIECE * 64, &[(0, PIECE * 64)]);
    check(0x2000_0000, PIECE * 64, &[(PIECE * 10, PIECE * 5), (PIECE * 90, PIECE * 99), (0, 0)]);

    // Fixed-seed randomized parity against `card_span_of` + `joined_piece_runs`.
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng as usize
    };
    for &(s, l) in &[
        (0x1000_0000usize, PIECE * 64),
        (0x1000_0000, PIECE * 128),
        (0x1000_1234, PIECE * 127 + 1),
        (0x1000_fff0, PIECE * 193 + 33),
        (0x0, PIECE * 3),
    ] {
        for _ in 0..32 {
            let n = next() % 24;
            let mut ranges = Vec::with_capacity(n);
            for _ in 0..n {
                let a = next() % (l + PIECE * 2);
                let b = match next() % 6 {
                    0 => a.saturating_add(next() % (PIECE * 80) + 1),
                    1 => next() % (l + PIECE * 2) + 1,
                    _ => a.saturating_add(next() % (PIECE * 3) + 1),
                };
                ranges.push((a, b));
            }
            check(s, l, &ranges);
        }
    }
}

/// Joined runs hold every piece of the runs given, once, and no other.
#[test]
fn piece_runs_join_without_losing_or_adding_pieces() {
    let run = |first: u32, pieces: u32| CardSpan {
        from: first * 65536,
        to: (first + pieces) * 65536,
        first,
        pieces,
        skew: 7,
    };
    let runs = vec![run(40, 1), run(3, 2), run(4, 1), run(5, 3), run(40, 1), run(9, 1), run(41, 2), run(100, 1)];
    let mut wanted: Vec<u32> = runs.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let joined = joined_piece_runs(runs);
    let got: Vec<u32> = joined.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
    assert_eq!(got, wanted);
    assert_eq!(joined.iter().map(|r| (r.first, r.pieces)).collect::<Vec<_>>(), [(3, 5), (9, 1), (40, 3), (100, 1)]);
    assert!(joined.iter().all(|r| r.skew == 7));
    assert!(joined_piece_runs(Vec::new()).is_empty());
}

#[test]
fn joined_in_place_handles_sorted_and_unsorted_ranges() {
    assert_eq!(joined(Vec::new()), Vec::new());
    assert_eq!(joined(vec![(4, 8)]), vec![(4, 8)]);
    assert_eq!(joined(vec![(0, 4), (4, 8), (12, 16), (14, 20)]), vec![(0, 8), (12, 20)]);
    assert_eq!(joined(vec![(20, 24), (4, 8), (6, 12), (24, 28), (0, 2)]), vec![(0, 2), (4, 12), (20, 28)]);
}

/// The offsets the compare's shader takes for a piece (`CARD_COMPARE`
/// in host.rs), before it widens them to 16 bytes.
fn shader_piece(span: &CardSpan, i: u32) -> (u32, u32) {
    let piece = span.first + i;
    let lo = piece * 65536;
    let lo = if lo > span.skew { lo - span.skew } else { 0 };
    let hi = (piece + 1) * 65536 - span.skew;
    (lo.max(span.from), hi.min(span.to))
}

/// The pieces of a span cover it without gaps, and the shader's
/// arithmetic names the same bytes as ours.
#[test]
fn the_shader_and_the_merge_cut_the_same_pieces() {
    for start in [0usize, 4096, PIECE - 16, PIECE, 3 * PIECE + 0x1f00, 0xd_b790_df00] {
        let len = 5 * PIECE + 4096;
        for (from, to) in [(0, len), (0, 1), (16, PIECE), (PIECE - 4, PIECE + 4), (2 * PIECE, len), (12345, 4 * PIECE + 7)] {
            let span = card_span_of(start, from, to);
            let mut at = from;
            for i in 0..span.pieces {
                let (lo, hi) = card_piece_of(start, len, &span, i);
                assert_eq!(lo, at, "{start:#x} {from} {to} piece {i}");
                assert!(hi > lo && hi - lo <= PIECE);
                assert_eq!(shader_piece(&span, i), (lo as u32, hi as u32), "{start:#x} {from} {to} piece {i}");
                at = hi;
            }
            assert_eq!(at, to, "{start:#x} {from} {to}");
        }
    }
}

/// Changed ranges are joined where they overlap or touch, and only there.
/// What is fetched of a piece to hash it is what the shader hashes.
#[test]
fn a_piece_is_hashed_here_as_on_the_card() {
    for start in [0usize, 0x10_0000, 0xd_5edb_c780, 0x12_3456_7008] {
        for size in [1usize << 16, 5 << 16, 0x20_0000] {
            let span = card_span_of(start, 0, size);
            for i in 0..span.pieces {
                // As `CARD_COMPARE` has it.
                let (piece, skew, size) = (span.first + i, span.skew, size as u32);
                let lo = (piece * 65536).saturating_sub(skew);
                let hi = ((piece + 1) * 65536 - skew).min(size);
                let shader = (lo & !15, (hi + 15) & !15);
                let here = card_hashed_of(start, size as usize, piece as usize);
                assert_eq!((here.0 as u32, here.1 as u32), shader, "start {start:#x} size {size:#x} piece {piece}");
            }
        }
    }
}

#[test]
fn ranges_join_where_they_touch() {
    assert_eq!(joined(vec![(8, 12), (0, 4), (4, 6), (10, 20), (30, 31)]), [(0, 6), (8, 20), (30, 31)]);
    assert!(joined(Vec::new()).is_empty());
}
