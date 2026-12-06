use super::take_under;
use std::sync::atomic::{AtomicU64, Ordering};

/// Arenas are counted in a counter of their own: they take none of the windows' room, and
/// what is over their most leaves their count as it was.
#[test]
fn arenas_do_not_use_the_windows_room() {
    let windows = AtomicU64::new(0);
    let arenas = AtomicU64::new(0);
    assert!(take_under(&arenas, 3 << 30, 4 << 30));
    assert_eq!(windows.load(Ordering::Relaxed), 0);
    assert!(take_under(&windows, 1 << 30, 1 << 30), "the windows' 1024 MB is whole");
    assert!(!take_under(&arenas, 2 << 30, 4 << 30));
    assert_eq!(arenas.load(Ordering::Relaxed), 3 << 30);
    assert!(take_under(&arenas, 1 << 30, 4 << 30), "exactly the most fits");
    assert!(!take_under(&windows, 1, 1 << 30));
}
