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

#[test]
fn alloc_back_packs_tail_without_fragmenting_contiguous_slabs() {
    let mut s = DynamicSlots::new(4096);
    // Interleave slab allocations and long-lived single-slot tail allocations.
    assert_eq!(s.alloc(1024), Some(0));
    let tail0 = s.alloc_back().unwrap();
    let tail1 = s.alloc_back().unwrap();
    assert_eq!(tail0, 4095);
    assert_eq!(tail1, 4094);
    assert_eq!(s.alloc(1024), Some(1024));
    let tail2 = s.alloc_back().unwrap();
    assert_eq!(tail2, 4093);
    assert_eq!(s.alloc(1024), Some(2048));
    // Releasing slabs leaves an unbroken 3072-slot contiguous region at the front.
    assert_eq!(s.release(0, 3072), 3072);
    assert_eq!(s.alloc(3072), Some(0));
    // Releasing a tail slot lets alloc_back reuse the tail immediately.
    assert_eq!(s.release(tail0, 1), 1);
    assert_eq!(s.alloc_back(), Some(4095));
}

#[test]
fn word_scan_matches_exact_alignment_and_wrap_boundaries() {
    let mut s = DynamicSlots::new(37);
    // Take scattered slots across 8-byte word boundaries (7, 8, 15, 24).
    assert_eq!(s.alloc(8), Some(0));
    assert_eq!(s.release(0, 7), 7); // slot 7 taken
    assert_eq!(s.alloc(9), Some(8)); // 8..17 taken, cursor = 17
    assert_eq!(s.alloc(19), Some(17)); // 17..36 taken, slot 36 free, cursor = 36
    assert_eq!(s.free(), 8); // 0..7 and 36
    // Run of 7 cannot wrap across slot 36 -> slot 0, so it must start at 0.
    assert_eq!(s.alloc(7), Some(0));
    assert_eq!(s.free(), 1);
    assert_eq!(s.alloc(1), Some(36));
    assert_eq!(s.free(), 0);
}
