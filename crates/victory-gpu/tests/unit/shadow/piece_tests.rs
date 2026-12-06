use super::{PIECE, piece_at, pieces_of};

/// The pieces cover a copy without gaps, each cut where the compare
/// cuts (at multiples of 64 KiB of title memory).
#[test]
fn pieces_cover_the_copy_as_the_compare_cuts_it() {
    for start in [0usize, 1, 4096, PIECE - 1, PIECE, PIECE + 77, 5 * PIECE + 12345] {
        for len in [1usize, 100, PIECE - 1, PIECE, PIECE + 1, 3 * PIECE + 500] {
            let count = pieces_of(start, 0, len).end;
            let mut at = 0;
            for piece in 0..count {
                let (lo, hi) = piece_at(start, len, piece);
                assert_eq!(lo, at, "{start} {len} {piece}");
                // As `Shadow::differing` cuts: to the next multiple.
                let n = (PIECE - (start + at) % PIECE).min(len - at);
                assert_eq!(hi, at + n, "{start} {len} {piece}");
                assert_eq!(pieces_of(start, lo, hi), piece..piece + 1);
                assert_eq!(pieces_of(start, hi - 1, hi), piece..piece + 1);
                at = hi;
            }
            assert_eq!(at, len, "{start} {len}");
            assert_eq!(pieces_of(start, 0, len), 0..count);
        }
    }
}
