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

#[test]
fn w12_refresh_wide_guard_flushes_wc_dirty_once_on_outer_drop() {
    use super::{WC_WIDE_FLUSHES, enter_refresh_wide, in_refresh_wide, mark_refresh_wide_wc_dirty};
    let before = WC_WIDE_FLUSHES.load(Ordering::Relaxed);
    {
        // Clean scope (no WC dirty): outer drop must NOT flush.
        let _clean = enter_refresh_wide();
        assert!(in_refresh_wide());
    }
    assert!(!in_refresh_wide());
    assert_eq!(WC_WIDE_FLUSHES.load(Ordering::Relaxed), before);

    {
        let _outer = enter_refresh_wide();
        {
            let _inner = enter_refresh_wide();
            mark_refresh_wide_wc_dirty();
        }
        // Inner drop must preserve `wc_dirty` and NOT flush early.
        assert!(in_refresh_wide());
        assert_eq!(WC_WIDE_FLUSHES.load(Ordering::Relaxed), before);
    }
    // Outermost drop flushes exactly once and resets TLS state.
    assert!(!in_refresh_wide());
    assert_eq!(WC_WIDE_FLUSHES.load(Ordering::Relaxed), before + 1);
}

#[test]
fn w13_passes_hot_defaults_zero_and_subpool_never_spins() {
    use super::{hot, passes_hot_us, set_passes_hot, wide};
    set_passes_hot(None);
    if std::env::var_os("VICTORY_PASSES_HOT").is_none() {
        // Under `cfg!(test)` the default stays `0` (in prod `1` us keeps CCD1
        // warm for fast `GetWriteWatch` IPIs).
        assert_eq!(passes_hot_us(), 0);
    }
    // Even if `passes_hot_us > 0` and `_hot` is held, `SubPool::stay_awake()` must stay `false`.
    set_passes_hot(Some(150));
    let _hot = hot();
    assert!(!wide::sub_pool().stay_awake());
    set_passes_hot(None);
}
