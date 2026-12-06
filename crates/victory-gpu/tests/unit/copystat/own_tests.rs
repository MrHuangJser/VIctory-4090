use super::{block_class, owned};
use std::sync::atomic::Ordering::Relaxed;

#[test]
fn blocks_count_in_their_size_class() {
    assert_eq!(block_class(0), 0);
    assert_eq!(block_class(4095), 0);
    assert_eq!(block_class(4096), 1);
    assert_eq!(block_class(65535), 1);
    assert_eq!(block_class(65536), 2);
    assert_eq!(block_class((1 << 20) - 1), 2);
    assert_eq!(block_class(1 << 20), 3);
}

/// A block of 32 MiB or more is listed by its size while it lives.
#[test]
fn big_blocks_are_listed_while_they_live() {
    let size = (48usize << 20) + 4096;
    let listed = |at: usize| {
        super::BIG_AT
            .iter()
            .zip(&super::BIG_BYTES)
            .any(|(place, bytes)| place.load(Relaxed) == at && bytes.load(Relaxed) == size as u64)
    };
    let block = vec![0u8; size];
    let at = block.as_ptr() as usize;
    assert!(listed(at));
    assert!(super::big_blocks().contains("48.00"));
    drop(block);
    assert!(!listed(at));
}

/// A big block shows in the counters while it lives (other tests
/// allocate small blocks meanwhile: only the big class is looked at,
/// and only for at least this block).
#[test]
fn a_block_is_counted_while_it_lives() {
    let block = std::hint::black_box(vec![1u8; 8 << 20]);
    assert!(owned(3) >= 8 << 20);
    assert!(owned(7) >= 1);
    drop(block);
    assert!(owned(7) < u64::MAX / 2, "no count below zero");
}
