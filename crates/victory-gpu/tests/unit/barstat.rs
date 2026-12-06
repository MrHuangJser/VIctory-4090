use super::*;

fn touch(at: u64, write: bool) -> Option<Access> {
    let mut a = Access::default();
    a.range(at, 16, write);
    Some(a)
}

fn counter(slot: usize) -> u64 {
    COUNT[slot].load(Relaxed)
}

#[test]
fn a_wait_before_unrelated_dispatches_is_redundant_and_before_a_reader_of_a_write_needed() {
    let (r0, n0, u0) = (counter(REDUNDANT), counter(NEEDED), counter(UNKNOWN_BETWEEN));
    let mut t = Track::default();
    // The list's start is unknown: the first wait is not judged redundant.
    t.wait(true);
    t.dispatch(touch(0, true), false);
    assert_eq!(counter(UNKNOWN_BETWEEN) - u0, 1);
    // Reads of something else: redundant.
    t.wait(true);
    t.dispatch(touch(1000, false), false);
    assert_eq!(counter(REDUNDANT) - r0, 1);
    // Reads what the first dispatch wrote, with the redundant wait left out meanwhile: needed.
    t.wait(true);
    t.dispatch(touch(8, false), false);
    assert_eq!(counter(NEEDED) - n0, 1);
    // Two reads of one thing need no wait between them.
    t.wait(true);
    t.dispatch(touch(8, false), false);
    assert_eq!(counter(REDUNDANT) - r0, 2);
}
