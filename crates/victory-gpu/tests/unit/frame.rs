use super::*;

#[test]
fn the_switch_reads_milliseconds() {
    assert_eq!(parse_ms("16.667"), Some(Duration::from_micros(16_667)));
    assert_eq!(parse_ms(" 8.333 "), Some(Duration::from_micros(8_333)));
    assert_eq!(parse_ms("0"), Some(Duration::ZERO));
    assert_eq!(parse_ms("-1"), None);
    assert_eq!(parse_ms("1001"), None);
    assert_eq!(parse_ms("NaN"), None);
    assert_eq!(parse_ms("fast"), None);
}

#[test]
fn waits_end_on_ticks_and_count_frames() {
    let null = std::ptr::null();
    assert_eq!(set_interval(null, null, 2_000, 1, 0), S_OK);
    let mut first = 0;
    assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut first), S_OK);
    let before = Instant::now();
    let mut second = 0;
    assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut second), S_OK);
    assert!(second > first);
    // At the tick, not at the time-out (a busy PC may wake it late).
    assert!(before.elapsed() <= Duration::from_millis(500));
    assert_eq!(wait(null, 0, 0, std::ptr::null(), 0, &mut second), TIMEOUT);
    // Tokens count frames, a frame started early on a time-out too.
    let mut early = 0;
    let flags = TOKEN_ON_TIMEOUT;
    assert_eq!(
        wait(null, 0, 0, std::ptr::null(), flags, &mut early),
        TIMEOUT
    );
    let mut next = 0;
    assert_eq!(wait(null, 0, 1_000, std::ptr::null(), 0, &mut next), S_OK);
    assert!(early == second + 1 && next == early + 1);
    assert!(LAST[0].load(Ordering::Relaxed) >= 2);

    // The title's loop (the clock is global, so in the same test): an
    // origin poll that times out (and starts the frame), then a
    // blocking flip wait. Each flip takes its own tick.
    const FLIP: u32 = 2;
    // (The ticks are far apart, and it may take a few tries: a busy PC
    // wakes a wait tens of milliseconds late at times.)
    assert_eq!(set_interval(null, null, 60_000, 3, 0), S_OK);
    let mut token = 0;
    let mut four = || -> Vec<u64> {
        (0..4)
            .map(|_| {
                let _ = wait(null, 0, 0, std::ptr::null(), TOKEN_ON_TIMEOUT, &mut token);
                assert_eq!(
                    wait(null, FLIP, u32::MAX, std::ptr::null(), 0, &mut token),
                    S_OK
                );
                LAST[2].load(Ordering::Relaxed)
            })
            .collect()
    };
    let mut flips = four();
    for _ in 0..10 {
        if flips.windows(2).all(|w| w[1] == w[0] + 1) {
            break;
        }
        flips = four();
    }
    assert!(flips.windows(2).all(|w| w[1] == w[0] + 1), "{flips:?}");
    // Even when a flip wait begins on the tick another just ended on.
    let (tick, _) = next_tick(FLIP);
    assert!(tick > flips[3]);
}


#[test]
fn timer_request_returns_negative_100ns_units_and_rejects_zero() {
    assert_eq!(timer_request(Duration::ZERO), None);
    let (due, timeout) = timer_request(Duration::from_micros(10_000)).unwrap();
    assert_eq!(due, -100_000);
    assert_eq!(timeout, 60);
    // Sub-100ns rounds up to 1 tick (-1), never 0 (absolute due time).
    let (due, timeout) = timer_request(Duration::from_nanos(1)).unwrap();
    assert_eq!(due, -1);
    assert_eq!(timeout, 50);
}

#[test]
fn sleep_spin_split_keeps_spin_tail_bounded() {
    assert_eq!(sleep_spin_split(Duration::ZERO), (Duration::ZERO, Duration::ZERO));
    assert_eq!(
        sleep_spin_split(Duration::from_micros(500)),
        (Duration::ZERO, Duration::from_micros(500))
    );
    assert_eq!(
        sleep_spin_split(Duration::from_millis(5)),
        (Duration::from_micros(3500), SPIN_MARGIN)
    );
}

#[test]
fn pacing_owns_cap_yields_whenever_frame_generation_is_active() {
    let was = generation_active();
    set_generation_active(true);
    assert!(!pacing_owns_cap());
    set_generation_active(false);
    assert_eq!(
        pacing_owns_cap(),
        framepace::enabled() || (cadence::enabled() && !async_present_pipeline())
    );
    set_generation_active(was);
}

#[test]
fn present_gate_is_disabled_under_async_present_pipeline() {
    assert!(should_arm_present_gate(true, false, false));
    assert!(!should_arm_present_gate(false, false, false));
    assert!(!should_arm_present_gate(true, true, false));
    assert!(!should_arm_present_gate(true, false, true));
}

#[cfg(windows)]
#[test]
fn waitable_timers_are_reused_per_thread_and_never_shared() {
    let first = waitable::handle_id();
    assert_eq!(first, waitable::handle_id());
    let other = std::thread::spawn(waitable::handle_id).join().unwrap();
    if let (Some(first), Some(other)) = (first, other) {
        assert_ne!(first, other);
    }
}
