#[test]
fn the_used_words_cover_the_heap_in_whole_parts() {
    use super::{PARTS, SAMPLED_MARKS, used_words_for};
    for null in [0, 999_999, (1 << 21) - 1, (1 << 22) - 1, 31] {
        let w = used_words_for(null);
        assert!(w.is_multiple_of(4 * PARTS) && w <= SAMPLED_MARKS as usize, "{null}");
        assert!(null == 0 || w * 32 > null as usize, "{null}");
    }
    assert_eq!(used_words_for(0), SAMPLED_MARKS as usize);
}

#[test]
fn a_stamp_counts_from_the_cutoff_on() {
    use super::seen_since;
    assert!(!seen_since(0, 0));
    assert!(seen_since(10, 10));
    assert!(seen_since(11, 10));
    assert!(!seen_since(9, 10));
    // Across the wrap of the low 32 bits.
    assert!(seen_since(3, u64::from(u32::MAX) - 2));
    assert!(!seen_since(u32::MAX - 3, (1u64 << 32) + 2));
}
