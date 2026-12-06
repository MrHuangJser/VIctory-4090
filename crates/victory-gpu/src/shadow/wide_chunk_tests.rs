use super::{claim, shares, wide_each_from};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// The long pieces go one at a time, the others by the chunk, each
/// number once.
#[test]
fn numbers_are_claimed_once_each_the_single_ones_first() {
    let next = AtomicUsize::new(0);
    let mut got = Vec::new();
    while let Some(range) = claim(&next, 23, 3, 8) {
        got.push(range);
    }
    assert_eq!(got, [(0, 1), (1, 2), (2, 3), (3, 11), (11, 19), (19, 23)]);
    assert_eq!(shares(23, 3, 8), 6);
    // More single ones named than there are numbers.
    assert_eq!(shares(2, 5, 8), 2);
    assert_eq!(shares(0, 0, 8), 0);
    assert_eq!(shares(7, 0, 8), 1);
    assert!(claim(&AtomicUsize::new(0), 0, 0, 8).is_none());
    assert_eq!(claim(&AtomicUsize::new(0), 2, 5, 8), Some((0, 1)));
}

/// Every number is worked once, whatever the chunk and however few.
#[test]
fn every_number_is_worked_once_whatever_the_chunk() {
    for (n, single, chunk) in [(0, 0, 8), (1, 0, 8), (7, 0, 8), (100, 0, 8), (1000, 3, 16), (300, 300, 4), (257, 1, 1), (9, 2, 256)] {
        let worked: Arc<Vec<AtomicU32>> = Arc::new((0..n).map(|_| AtomicU32::new(0)).collect());
        let counted = worked.clone();
        wide_each_from(n, single, chunk, move |i| {
            counted[i].fetch_add(1, Ordering::Relaxed);
        });
        assert!(worked.iter().all(|w| w.load(Ordering::Relaxed) == 1), "n {n}, single {single}, chunk {chunk}");
    }
}
