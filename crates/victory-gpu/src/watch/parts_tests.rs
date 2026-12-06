use super::*;

#[test]
fn part_runs_cover_exactly_the_written_parts() {
    for mask in 0..=u16::MAX {
        let mut reconstructed = 0u16;
        let mut previous_end = None;
        for (first, end) in part_runs(mask) {
            assert!(first < end && end <= PARTS);
            assert!(previous_end.is_none_or(|previous| previous < first));
            for part in first..end {
                reconstructed |= 1 << part;
            }
            previous_end = Some(end);
        }
        assert_eq!(reconstructed, mask);
    }
}

#[test]
fn the_parts_of_a_page_written_since_it_was_taken() {
    let mut j = Journal {
        written: BTreeMap::new(),
        parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
        ahead: Vec::new(),
        ahead_asked: 0,
        kept: false,
        sync_epochs: false,
    };
    assert_eq!(j.parts_since(7, 0), WHOLE);
    assert_eq!(j.note(7, WHOLE, 3), 0);
    // Parts 0 and 5 at 4, part 5 again at 6: at 2 the whole page is due.
    assert_eq!(j.note(7, 0b10_0001, 4), 3);
    assert_eq!(j.note(7, 0b10_0000, 6), 4);
    assert_eq!(j.parts_since(7, 2), WHOLE);
    assert_eq!(j.parts_since(7, 3), 0b10_0001);
    assert_eq!(j.parts_since(7, 4), 0b10_0000);
    assert_eq!(j.parts_since(7, 5), 0b10_0000);
    assert_eq!(j.parts_since(7, 6), 0);
    // Written whole: all of it, whoever took it before.
    assert_eq!(j.note(7, WHOLE, 8), 6);
    assert_eq!(j.parts_since(7, 7), WHOLE);
    // A page never written before: what was not named was never written.
    assert_eq!(j.note(9, 0b100, 9), 0);
    assert_eq!(j.parts_since(9, 5), 0b100);
}

#[test]
fn page_epochs_checks_single_and_multi_page_ranges() {
    use std::sync::atomic::AtomicU64;
    let table = PageEpochs::new();
    let taken = [AtomicU64::new(5), AtomicU64::new(5), AtomicU64::new(5), AtomicU64::new(5)];
    // Untouched region: all within when taken != 0.
    assert!(table.all_within(100, 101, &taken[..1], 0));
    assert!(table.all_within(100, 104, &taken, 0));
    // Untaken page (0) with ranged == 0 returns false; with ranged >= write returns true.
    let untaken = [AtomicU64::new(0)];
    assert!(!table.all_within(100, 101, &untaken, 0));
    assert!(table.all_within(100, 101, &untaken, 5));
    // Writing page 102 at epoch 6 invalidates [100, 104) and [102, 103), not [100, 102).
    table.swap_max(102, 6);
    assert!(table.all_within(100, 102, &taken[..2], 0));
    assert!(!table.all_within(102, 103, &taken[2..3], 0));
    assert!(!table.all_within(100, 104, &taken, 0));
    assert!(table.all_within(100, 104, &taken, 6));
    // Cross-L1 / L0 boundary page (beyond 64 MiB and 4 GiB) works cleanly.
    let high = (1usize << 16) + 1025;
    table.swap_max(high, 12);
    let one = [AtomicU64::new(11)];
    assert!(!table.all_within(high, high + 1, &one, 0));
    assert!(table.all_within(high, high + 1, &one, 12));
}
