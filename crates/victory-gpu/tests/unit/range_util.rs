use super::*;

#[test]
fn merge_u64_ranges_sorts_merges_and_drops_empty() {
    let mut r = vec![(10, 20), (5, 5), (20, 25), (1, 4), (3, 12), (30, 28)];
    merge_u64_ranges(&mut r);
    assert_eq!(r, vec![(1, 25)]);
}

#[test]
fn merge_usize_ranges_respects_gap_threshold() {
    let mut r = vec![(100, 120), (0, 10), (14, 20), (200, 210)];
    merge_usize_ranges_with_gap(&mut r, 4);
    assert_eq!(r, vec![(0, 20), (100, 120), (200, 210)]);
}

#[test]
fn sorted_overlaps_u64_matches_boundaries() {
    let s = [(10, 20), (30, 40)];
    assert!(!sorted_overlaps_u64(&s, 0, 10));
    assert!(sorted_overlaps_u64(&s, 9, 11));
    assert!(!sorted_overlaps_u64(&s, 20, 30));
    assert!(sorted_overlaps_u64(&s, 39, 50));
    assert!(!sorted_overlaps_u64(&s, 40, 50));
}
