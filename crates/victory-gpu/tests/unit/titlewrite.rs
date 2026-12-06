use super::*;

#[test]
fn sites_that_fill_blocks_are_told_from_others() {
    assert!(sparse(0) && sparse(1000) && sparse(3 << 32));
    assert!(!sparse(4 << 32 | 16) && sparse(4 << 32 | 60));
}

#[test]
fn copies_that_meet_are_left_to_the_runtime() {
    const B: usize = crate::watch::PAGE;
    assert!(overlap(10 * B + 5, 10 * B + 900, 8), "in one block");
    assert!(!overlap(10 * B + 5, 12 * B, 8) && !overlap(10 * B, 9 * B, B));
    assert!(overlap(10 * B, 9 * B, B + 1));
}
