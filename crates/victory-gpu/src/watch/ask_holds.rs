use super::{Askings, merged, overlaps};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

#[test]
fn ranges_are_merged_in_order_and_told_apart() {
    assert_eq!(merged(vec![(9, 12), (1, 3), (3, 5), (4, 4), (11, 20), (30, 31)]), [(1, 5), (9, 20), (30, 31)]);
    assert!(merged(vec![(5, 5)]).is_empty());
    let held = [(1, 5), (9, 20), (30, 31)];
    assert!(overlaps(&held, 0, 2));
    assert!(overlaps(&held, 4, 9));
    assert!(!overlaps(&held, 5, 9), "touching is not overlapping");
    assert!(!overlaps(&held, 20, 30));
    assert!(overlaps(&held, 19, 21));
    assert!(overlaps(&held, 0, usize::MAX));
    assert!(!overlaps(&held, 31, usize::MAX));
    assert!(!overlaps(&[], 0, usize::MAX));
}

/// Pages held by one asking hold up an asking of any of them, and of no
/// other page; several are taken all at once.
#[test]
fn an_asking_waits_only_for_the_pages_it_asks_about() {
    // Far above any page the other tests' memory has.
    const AT: usize = usize::MAX / 2;
    let held = Askings::hold(vec![(AT, AT + 4), (AT + 10, AT + 12)]);
    // Other pages: at once.
    drop(Askings::hold(vec![(AT + 4, AT + 10), (AT + 12, AT + 20)]));
    drop(super::Asking::hold(AT + 5, AT + 6));
    // One page in common: not before the first lets go.
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let _second = Askings::hold(vec![(AT + 6, AT + 8), (AT + 11, AT + 13)]);
            done.store(true, SeqCst);
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!done.load(SeqCst), "an asking of a held page went ahead");
        drop(held);
    });
    assert!(done.load(SeqCst));
    // And all of them are let go.
    drop(Askings::hold(vec![(AT, AT + 20)]));
}

#[test]
fn fault_again_caps_rapid_retries_and_resets_across_addresses_or_delay() {
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    let addr_a = 0x1000_0000usize;
    let addr_b = 0x1000_1000usize;
    // Same address within 1 ms is allowed up to `most` times, then asks Windows.
    assert!(super::again_at(addr_a, 2, t0));
    assert!(super::again_at(addr_a, 2, t0 + Duration::from_micros(200)));
    assert!(!super::again_at(addr_a, 2, t0 + Duration::from_micros(400)));
    // After >= 1 ms at the same address, the counter resets.
    assert!(super::again_at(addr_a, 2, t0 + Duration::from_millis(2)));
    // A different address resets the counter immediately.
    assert!(super::again_at(addr_b, 1, t0 + Duration::from_millis(2)));
    assert!(!super::again_at(addr_b, 1, t0 + Duration::from_millis(2)));
    // Another thread's `AGAIN` state is isolated from this thread's exhaustion.
    std::thread::spawn(move || {
        assert!(super::again_at(addr_b, 1, t0 + Duration::from_millis(2)));
        assert!(!super::again_at(addr_b, 1, t0 + Duration::from_millis(2)));
    })
    .join()
    .expect("spawned thread completes");
    assert!(!super::again_at(addr_b, 1, t0 + Duration::from_millis(2)));
}

#[test]
fn wait_open_done_covers_immediate_fast_spin_yield_cleared_and_timeout() {
    use super::{OpenWait, wait_open_done_with};

    // 1. Already cleared before any spin or clock read.
    assert_eq!(wait_open_done_with(8, 1_000, || false, || true), OpenWait::Cleared);

    // 2. Already done immediately on entry.
    assert_eq!(wait_open_done_with(8, 1_000, || true, || true), OpenWait::Done);

    // 3. Done during Phase 1 fast spin without entering Phase 2 yield.
    let mut checks = 0usize;
    let res = wait_open_done_with(
        8,
        1_000,
        || true,
        || {
            checks += 1;
            checks >= 4
        },
    );
    assert_eq!(res, OpenWait::Done);

    // 4. Done during Phase 2 cooperative yield after exhausting `fast_spins`.
    let mut polls = 0usize;
    let res = wait_open_done_with(
        2,
        10_000,
        || true,
        || {
            polls += 1;
            polls >= 6
        },
    );
    assert_eq!(res, OpenWait::Done);

    // 5. Opening bit cleared during Phase 2 without `OPEN_DONE` being set.
    let mut open_polls = 0usize;
    let res = wait_open_done_with(
        2,
        10_000,
        || {
            open_polls += 1;
            open_polls < 5
        },
        || false,
    );
    assert_eq!(res, OpenWait::Cleared);

    // 6. Times out once `longest_us` elapses while still opening.
    assert_eq!(wait_open_done_with(1, 500, || true, || false), OpenWait::TimedOut);
}
