use super::*;
use crate::frame::{TIMEOUT, Timer};

const PACED: Pacing = Pacing {
    rebase: true,
    catch_up: false,
    late_waits: false,
    adaptive: false,
};
const INDEX: usize = FLIP as usize;

fn at(start: Instant, fps: u32) -> FrameClock {
    FrameClock {
        timer: Some(Timer::new(start, interval_of(fps), 0)),
        last: [0; 3],
    }
}

#[test]
fn wake_tolerance_caps_recovery_at_three_percent_and_half_ms() {
    assert_eq!(
        wake_tolerance(Duration::from_micros(33_333)),
        Duration::from_micros(500)
    );
    assert_eq!(
        wake_tolerance(Duration::from_micros(16_667)),
        Duration::from_micros(500)
    );
    assert_eq!(
        wake_tolerance(Duration::from_micros(8_333)),
        Duration::from_nanos(249_990)
    );
}

#[test]
fn precise_period_refines_common_fps_caps() {
    assert_eq!(
        precise_period(Duration::from_micros(16_667)),
        Duration::from_nanos(16_666_667)
    );
    assert_eq!(
        precise_period(Duration::from_micros(33_333)),
        Duration::from_nanos(33_333_333)
    );
    assert_eq!(precise_period(Duration::ZERO), Duration::ZERO);
}

#[test]
fn cadence_begin_reserves_only_for_direct_valid_intervals() {
    let mut c = Cadence::default();
    let now = Instant::now();
    assert_eq!(c.begin(now, Duration::from_micros(16_667), false, 0), None);
    assert_eq!(c.begin(now, Duration::from_millis(2), true, 0), None);
    let r = c.begin(now, Duration::from_micros(16_667), true, 0).unwrap();
    assert!(r >= MIN && r <= MAX);
    assert_eq!(r, INITIAL + MARGIN);
}

#[test]
fn split_releases_early_and_anchors_within_wake_tolerance() {
    let start = Instant::now();
    let mut fc = at(start, 60);
    let interval = fc.timer.as_ref().unwrap().interval;
    let now = start + Duration::from_millis(2);
    let reserve = fc.timer.as_mut().unwrap().cadence.begin(now, interval, true, 0);
    let mut plan = fc.timer.as_mut().unwrap().clocks[INDEX].plan_gated(
        now,
        interval,
        0,
        Duration::from_secs(1),
        PACED,
    );
    assert_eq!(plan.hr, S_OK);
    let split = Split::new(start, &plan, reserve).unwrap();
    assert!(split.release_at < split.deadline);
    fc.complete(INDEX, 0, &plan, now);
    let gate = split.released(0, &mut plan);
    let deadline = gate.deadline();
    assert!(fc.arm_gate(gate));
    let gate = fc.timer.as_mut().unwrap().cadence.pending.take().unwrap();
    // Arrival on time with small jitter stays on grid.
    assert_eq!(
        gate.anchor(
            deadline - Duration::from_micros(200),
            deadline + Duration::from_micros(200),
            interval,
        ),
        deadline
    );
    // Late arrival re-anchors to actual entry.
    let late = deadline + Duration::from_millis(2);
    assert_eq!(gate.anchor(late, late, interval), late);
}

#[test]
fn split_ignores_polls_and_timeouts() {
    let start = Instant::now();
    let poll_plan = Plan {
        tick: 1,
        poll: true,
        hr: S_OK,
        target: Duration::from_millis(16),
        planned: Duration::from_millis(10),
        extra: Duration::ZERO,
    };
    assert!(Split::new(start, &poll_plan, Some(Duration::from_millis(4))).is_none());
    let timeout_plan = Plan {
        poll: false,
        hr: TIMEOUT,
        ..poll_plan
    };
    assert!(Split::new(start, &timeout_plan, Some(Duration::from_millis(4))).is_none());
}
