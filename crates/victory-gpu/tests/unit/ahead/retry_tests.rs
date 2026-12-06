use super::*;

#[test]
fn failed_refills_are_rate_limited_and_success_clears_the_gate() {
    let start = Instant::now();
    let mut gate = RetryGate::default();
    let mut calls = 0;
    // Deterministic virtual time; no sleeps or GPU needed.
    for ms in 0..1000 {
        let now = start + Duration::from_millis(ms);
        if gate.ready(true, now) {
            calls += 1;
            gate.completed(now, false);
        }
    }
    assert_eq!(calls, 20);
    let now = start + Duration::from_secs(1);
    assert!(gate.ready(true, now));
    gate.completed(now, true);
    assert!(gate.ready(true, now));
    assert!(!gate.ready(false, now));
}

#[test]
fn failing_one_refill_lane_does_not_throttle_the_other() {
    let start = Instant::now();
    let mut shared = RetryGate::default();
    let mut card = RetryGate::default();
    shared.completed(start, false);
    let before = start + RETRY_DELAY - Duration::from_millis(1);
    assert!(!shared.ready(true, before));
    for _ in 0..400 {
        assert!(card.ready(true, before));
        card.completed(before, true);
    }
    assert!(shared.ready(true, start + RETRY_DELAY));
    card.completed(start + RETRY_DELAY, false);
    assert!(!card.ready(true, start + RETRY_DELAY));
    assert!(shared.ready(true, start + RETRY_DELAY));
}
