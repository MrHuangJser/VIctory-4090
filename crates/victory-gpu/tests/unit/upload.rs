use super::*;

#[test]
fn a_failed_commit_can_retry_the_same_reservation() {
    let pieces = Mutex::new(vec![0x10000, 0x20000]);
    assert_eq!(
        commit_early_piece(&pieces, |at| {
            assert_eq!(at, 0x20000);
            false
        }),
        None,
    );
    assert_eq!(commit_early_piece(&pieces, |at| at == 0x20000), Some(0x20000));
    assert_eq!(commit_early_piece(&pieces, |_| true), Some(0x10000));
}

#[test]
fn an_unrepresentable_upload_returns_none() {
    assert!(Upload::new(usize::MAX).is_none());
}

#[test]
fn an_unrepresentable_pool_size_returns_none() {
    assert!(from_pool(usize::MAX).is_none());
}

#[test]
fn the_heap_fallback_allocates_zeroed_bytes_and_rejects_unrepresentable_capacity() {
    let upload = Upload::from_heap(100).unwrap();
    let Kind::Heap(bytes) = &upload.0 else {
        panic!("expected a heap upload");
    };
    assert_eq!(bytes.as_slice(), [0; 100]);
    assert!(Upload::from_heap(usize::MAX).is_none());
}

#[test]
fn an_upload_scan_stops_before_the_next_allocation() {
    let at = 1 << 32;
    let mut arena = Arena { at, ends: vec![0; 4] };
    arena.take(0, 2, 2 * BLOCK);
    arena.take(2, 1, BLOCK);

    assert_eq!(arena.block_at(at + BLOCK + 8), Some((at + BLOCK, BLOCK)));
}

#[test]
fn an_upload_scan_excludes_uninitialized_block_padding() {
    let at = 1 << 32;
    let mut arena = Arena { at, ends: vec![0; 2] };
    arena.take(0, 1, 24);

    assert_eq!(arena.block_at(at + 8), Some((at, 24)));
    assert_eq!(arena.block_at(at + 24), None);
}

#[test]
fn blocks_lie_below_40_bits_and_are_used_again_zeroed() {
    let mut a = Upload::new(100).unwrap();
    let mut b = Upload::new(BLOCK + 1).unwrap();
    let (pa, pb) = (a.start(), b.start());
    assert!((pa as usize) >= 1 << 32 && (pb as usize) + 2 * BLOCK <= 1 << 40);
    assert!((pa as usize).is_multiple_of(BLOCK) && pa != pb);
    // SAFETY: 100 bytes were handed out.
    unsafe { pa.write_bytes(0xab, 100) };
    drop(a);
    // The lowest free place (another test may have taken it meanwhile;
    // zeroed either way).
    let mut c = Upload::new(100).unwrap();
    // SAFETY: as above.
    assert!(unsafe { std::slice::from_raw_parts(c.start(), 100) }.iter().all(|&x| x == 0));
    // More than an arena.
    let mut d = Upload::new(ARENA + 1).unwrap();
    // SAFETY: the bytes were handed out.
    unsafe { d.start().add(ARENA).write(1) };
    drop(b);
}

#[test]
fn the_pool_is_reserved_in_the_window_and_handed_out_once() {
    reserve_space();
    assert!(!POOL.lock().unwrap().is_empty(), "the pool is reserved");
    let a = reserve(100).unwrap();
    let b = reserve(BLOCK).unwrap();
    // Larger than a piece: from the window.
    let c = reserve(EARLY_PIECE + BLOCK).unwrap();
    for at in [a, b, c] {
        assert!(at >= 1 << 32 && at + BLOCK <= 1 << 37 && at.is_multiple_of(BLOCK));
    }
    assert!(a != b);
    // SAFETY: committed, at least a block each.
    unsafe {
        assert_eq!(*(a as *const u8), 0);
        (b as *mut u8).add(BLOCK - 1).write(7);
    }
}

#[test]
fn a_gap_is_blocks_side_by_side() {
    assert_eq!(gap(&[1, 0, 1, 0, 0, 1], 1), Some(1));
    assert_eq!(gap(&[1, 0, 1, 0, 0, 1], 2), Some(3));
    assert_eq!(gap(&[1, 0, 1, 0, 0, 1], 3), None);
}
