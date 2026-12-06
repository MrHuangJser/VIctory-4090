use super::DynamicSlots;

#[test]
fn alloc_wrap_and_release_preserve_invariants() {
    let mut s = DynamicSlots::new(10);
    assert_eq!(s.free(), 10);
    assert_eq!(s.alloc(0), None);
    assert_eq!(s.alloc(11), None);
    assert_eq!(s.alloc(6), Some(0));
    assert_eq!(s.alloc(4), Some(6));
    assert_eq!(s.free(), 0);
    assert_eq!(s.alloc(1), None);
    assert_eq!(s.release(2, 4), 4);
    assert_eq!(s.free(), 4);
    assert_eq!(s.is_taken(1), Some(true));
    assert_eq!(s.is_taken(2), Some(false));
    assert_eq!(s.is_taken(10), None);
    assert_eq!(s.alloc(4), Some(2));
    assert_eq!(s.free(), 0);
}

#[test]
fn noop_releases_preserve_too_long_watermark() {
    let mut s = DynamicSlots::new(64);
    for i in (0..64).step_by(8) {
        assert_eq!(s.alloc(4), Some(i));
        assert_eq!(s.alloc(4), Some(i + 4));
    }
    for i in (4..64).step_by(8) {
        assert_eq!(s.release(i, 4), 4);
    }
    assert_eq!(s.free(), 32);
    assert_eq!(s.alloc(16), None);
    assert_eq!(s.too_long, 16);

    assert_eq!(s.release(0, 0), 0);
    assert_eq!(s.release(64, 4), 0);
    assert_eq!(s.release(4, 4), 0);
    assert_eq!(s.release_batch([(0, 0), (4, 4), (64, 8)]), 0);
    assert_eq!(s.too_long, 16);

    assert_eq!(s.release(8, 4), 4);
    assert_eq!(s.too_long, u32::MAX);
}
