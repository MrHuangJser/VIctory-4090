use super::{PIECE, first_difference, last_difference, scan_boundary};

#[test]
fn unaligned_parallel_scan_covers_the_first_piece() {
    let span = 48 << 20;
    for start in [0, 1, 31, PIECE - 1] {
        for from in [0, 1, 31, PIECE - 1, PIECE + 3] {
            let end = from + span;
            let cuts = [
                scan_boundary(start, from, from),
                scan_boundary(start, from, from + span / 3),
                scan_boundary(start, from, from + 2 * span / 3),
                end,
            ];
            assert_eq!(cuts[0], from);
            assert!(cuts.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!((start + cuts[1]) % PIECE, 0);
            assert_eq!((start + cuts[2]) % PIECE, 0);
        }
    }
}

/// The chunk searches agree with a byte-wise scan across chunk boundaries.
#[test]
fn differences_are_found_as_byte_by_byte() {
    let base: Vec<u8> = (0..98u32).map(|i| (i * 7 + 3) as u8).collect();
    for len in [0, 1, 31, 32, 33, 63, 64, 65, 97] {
        let a = &base[1..1 + len];
        let same = a.to_vec();
        assert_eq!(first_difference(&same, a), None);
        assert_eq!(last_difference(&same, a), None);
        for at in 0..len {
            for other in at..len {
                let mut b = a.to_vec();
                b[at] ^= 0x80;
                b[other] ^= 0x01;
                let first = a.iter().zip(&b).position(|(x, y)| x != y);
                let last = a.iter().zip(&b).rposition(|(x, y)| x != y);
                assert_eq!(first_difference(a, &b), first, "{len} {at} {other}");
                assert_eq!(last_difference(a, &b), last, "{len} {at} {other}");
            }
        }
    }
}

#[test]
fn differences_ignore_bytes_past_the_shorter_slice() {
    let a = [0; 65];
    let mut b = [0; 67];
    b[65] = 1;
    assert_eq!(first_difference(&a, &b), None);
    assert_eq!(last_difference(&b, &a), None);
    b[32] = 1;
    b[64] = 1;
    assert_eq!(first_difference(&b, &a), Some(32));
    assert_eq!(last_difference(&a, &b), Some(64));
}
