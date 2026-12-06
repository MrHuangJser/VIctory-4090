use super::*;

#[test]
fn pages_never_taken_are_stale_written_or_not() {
    let base = 0x100;
    let copied = [5, 0, 5, 5];
    let at = |page: usize| page * PAGE;
    // Page 0x101 was never taken; page 0x102 was written after it was
    // taken, page 0x103 before.
    let written = [(0x102, 6), (0x103, 4)];
    assert_eq!(stale_pages_in(base, &copied, at(0x100), at(0x104), &written), [0x101, 0x102]);
    // Part of a page counts as the page; pages outside the copy do not.
    assert_eq!(stale_pages_in(base, &copied, at(0x101) + 8, at(0x101) + 16, &[]), [0x101]);
    assert!(stale_pages_in(base, &copied, at(0x104), at(0x106), &[(0x104, 9)]).is_empty());
    // Cursor skips entries below `lo`, gaps between written pages, and entries past `hi`.
    let copied6 = [5, 5, 0, 5, 5, 5];
    let sparse = [(0x0f0, 9), (0x0ff, 9), (0x100, 4), (0x103, 9), (0x105, 7), (0x110, 9)];
    assert_eq!(stale_pages_in(base, &copied6, at(0x100), at(0x106), &sparse), [0x102, 0x103, 0x105]);
}
