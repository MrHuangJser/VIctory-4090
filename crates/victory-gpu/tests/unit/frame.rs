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
