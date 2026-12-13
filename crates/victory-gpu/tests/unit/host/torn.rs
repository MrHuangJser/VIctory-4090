use super::*;

#[test]
fn the_wide_hash_is_the_plain_one() {
    let bytes: Vec<u8> = (0..65_536u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    for n in [0usize, 16, 32, 1008, 1024, 1040, 5000 & !15, 65_536] {
        assert_eq!(hash(&bytes[..n]), hash_plain(&bytes[..n]), "{n} bytes");
    }
    let mut other = bytes.clone();
    other[40_000] ^= 1;
    assert_ne!(hash(&bytes), hash(&other));
}

/// A model of one piece. The card runs flights in order; each writes the
/// piece several times and its compare flags it if it ends otherwise
/// than the flight before. Each landing fetches what is wanted, on a
/// queue beside the drawing one: the fetch sees the piece as it is while
/// a later flight is at some step. Returns what the CPU's side holds in
/// the end, and the fetches.
fn landed(flights: &[&[u32]], seen: &[(usize, usize)], check: bool) -> (u32, u32) {
    let piece: Piece = (1, 0);
    let mut suspects = Suspects::default();
    let (mut held, mut ended, mut fetches) = (0, 0, 0);
    for (f, steps) in flights.iter().enumerate() {
        let before = ended;
        ended = *steps.last().expect("a step");
        let flagged = ended != before;
        if if check { !suspects.wanted(piece, flagged) } else { !flagged } {
            continue;
        }
        fetches += 1;
        // While flight `at` is after its step `step`.
        let (at, step) = seen[f];
        assert!(at >= f);
        held = flights[at][step];
        suspects.fetched(piece, held == ended);
    }
    (held, fetches)
}

/// A counter that each flight clears and counts up to the same: the
/// first flight's fetch sees it cleared by the second, whose compare
/// flags nothing.
#[test]
fn a_piece_caught_in_between_is_fetched_again() {
    let count: &[u32] = &[0, 3, 5];
    // The first is fetched while the second has cleared it.
    assert_eq!(landed(&[count, count], &[(1, 0), (1, 2)], false), (0, 1), "the CPU's side keeps what was in between");
    assert_eq!(landed(&[count, count], &[(1, 0), (1, 2)], true), (5, 2));
    // And again, while the third was at it; the fourth finds it whole.
    let four = [count; 4];
    assert_eq!(landed(&four, &[(1, 0), (2, 1), (3, 0), (3, 2)], true), (5, 4));
    // Fetched whole: no more fetches than without the check.
    assert_eq!(landed(&four, &[(0, 2), (1, 2), (2, 2), (3, 2)], true), (5, 1));
    assert_eq!(landed(&four, &[(0, 2), (1, 2), (2, 2), (3, 2)], false), (5, 1));
}

#[test]
fn torn_piece_is_flagged_in_suspects_until_clean_fetch() {
    // Untorn piece matches expected hash; torn piece (1 bit flipped mid-flight)
    // mismatches, is recorded in `Suspects`, and clears once a clean fetch lands.
    let clean: Vec<u8> = (0..65_536u32).map(|i| (i.wrapping_mul(1_664_525) >> 16) as u8).collect();
    let expected = hash(&clean);
    let mut torn_bytes = clean.clone();
    torn_bytes[12_345] ^= 0x80;
    assert_ne!(hash(&torn_bytes), expected);

    let piece: Piece = (42, 7);
    let mut suspects = Suspects::default();
    assert!(!suspects.wanted(piece, false));

    // Torn fetch: `same == false` inserts into `suspects` so later flights re-check it.
    suspects.fetched(piece, hash(&torn_bytes) == expected);
    assert!(suspects.wanted(piece, false));

    // Clean fetch: `same == true` clears `suspects`.
    suspects.fetched(piece, hash(&clean) == expected);
    assert!(!suspects.wanted(piece, false));
}

/// What the hash costs (ignored: a measurement): pieces that just came
/// down, hashed alone, compared with what the CPU's side holds (as the
/// merge begins), and both.
#[test]
#[ignore]
fn hash_costs() {
    let (bytes, held) = (vec![0x5Au8; 96 << 20], vec![0x5Au8; 96 << 20]);
    let pieces = || bytes.chunks(64 << 10).zip(held.chunks(64 << 10));
    let compare = |a: &[u8], b: &[u8]| a.chunks(4096).zip(b.chunks(4096)).filter(|(a, b)| a != b).count() as u32;
    for _ in 0..5 {
        let mut all = 0u32;
        let mut time = |f: &dyn Fn(&[u8], &[u8]) -> u32| {
            let t = std::time::Instant::now();
            for (a, b) in pieces() {
                all ^= f(a, b);
            }
            t.elapsed().as_secs_f64() * 1e3
        };
        let (hashed, compared, both) = (
            time(&|a, _| hash(a)),
            time(&compare),
            time(&|a, b| hash(a) ^ compare(a, b)),
        );
        println!("96 MB: hashed {hashed:.2} ms, compared {compared:.2} ms, both {both:.2} ms ({all:#x})");
    }
}
