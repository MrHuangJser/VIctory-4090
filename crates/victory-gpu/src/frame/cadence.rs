//! Split one blocking flip deadline between the title and the direct presenter
//! (`VICTORY_PRESENT_GATE`, default on; `=0` disables).
//!
//! The FLIP clock remains the only phase anchor. A gate is consumed by one
//! present, even if that call subsequently skips the swap chain.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Clock, FLIP, FrameClock, Pacing, Plan, S_OK, clock, interval_of, wait_for_deadline};

const GAP: Duration = Duration::from_millis(250);
const MIN: Duration = Duration::from_millis(1);
const MAX: Duration = Duration::from_millis(6);
const MARGIN: Duration = Duration::from_micros(300);
const INITIAL: Duration = Duration::from_millis(4);
// Keep gate_overruns comparable across runs, even for recoverable jitter.
const REPORT_OVERRUN: Duration = Duration::from_micros(100);

fn wake_tolerance(interval: Duration) -> Duration {
    // Recover at most 3% of a frame, with a 32.833 ms floor at 30 FPS.
    (interval * 3 / 100).min(Duration::from_micros(500))
}

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = super::framepace::parse(std::env::var("VICTORY_PRESENT_GATE").ok().as_deref());
        tracing::info!(on, "frame pacing: present gate (VICTORY_PRESENT_GATE)");
        on
    })
}

// Preserve the title ABI in microseconds. Only refine known rounded periods
// on the blocking flip clock (under 0.5 ns of rounding per frame).
fn precise_period(period: Duration) -> Duration {
    if period.is_zero() {
        return period;
    }
    let fps = (1_000_000 + period.as_micros() / 2) / period.as_micros();
    if fps > 0 && interval_of(fps as u32) == period {
        Duration::from_nanos(((1_000_000_000 + fps / 2) / fps) as u64)
    } else {
        period
    }
}

impl Clock {
    pub(super) fn plan_gated(
        &mut self,
        now: Instant,
        interval: Duration,
        last: u64,
        limit: Duration,
        pacing: Pacing,
    ) -> Plan {
        // Restart uses the greatest tick across all events. If origin was
        // ahead, that tick is the new epoch, not a missed flip to pay out.
        self.plan_with_rebase(now, precise_period(interval), last.max(self.first), limit, pacing)
    }
}

#[derive(Default)]
pub(super) struct Cadence {
    pending: Option<Gate>,
    last: Option<Instant>,
    generated: u32,
    peak: Duration,
}

impl Cadence {
    pub(super) fn begin(
        &mut self,
        now: Instant,
        interval: Duration,
        direct: bool,
        generated: u32,
    ) -> Option<Duration> {
        if !direct || interval < Duration::from_millis(4) {
            *self = Self::default();
            return None;
        }
        if self.pending.take().is_some()
            || self.generated != generated
            || self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) > GAP)
        {
            self.peak = INITIAL;
            self.generated = generated;
        }
        // Allow a 4 ms copy at 120 FPS while keeping the reserve below one frame.
        Some((self.peak + MARGIN).clamp(MIN, MAX.min(interval * 55 / 100)))
    }

    fn observe(&mut self, work: Duration, at: Instant) {
        // Follow increases immediately but shed isolated spikes gradually.
        // Clamp the sample too, so a stall cannot pin the reserve for seconds.
        self.peak = work.max(self.peak - self.peak / 500).min(MAX - MARGIN);
        self.last = Some(at);
    }
}

pub(super) struct Split {
    pub(super) release_at: Instant,
    deadline: Instant,
    reserve: Duration,
}

impl Split {
    pub(super) fn new(start: Instant, plan: &Plan, reserve: Option<Duration>) -> Option<Self> {
        if plan.poll || plan.hr != S_OK {
            return None;
        }
        let reserve = reserve?;
        let deadline = start.checked_add(plan.target)?;
        let release_at = deadline.checked_sub(reserve.min(plan.planned))?;
        Some(Self {
            release_at,
            deadline,
            reserve,
        })
    }

    pub(super) fn released(self, generation: u64, flip: &mut Plan) -> Gate {
        let planned = self.deadline - self.release_at;
        let extra = flip.extra.min(planned);
        let plan = Plan {
            planned,
            extra,
            ..*flip
        };
        flip.extra -= extra;
        Gate {
            generation,
            plan,
            deadline: self.deadline,
            // Count coarse timer oversleep as part of the reserve needed
            // to reach the gate, along with the copy and submission work.
            released: self.release_at,
            reserve: self.reserve,
        }
    }
}

pub(crate) struct Gate {
    generation: u64,
    plan: Plan,
    deadline: Instant,
    released: Instant,
    reserve: Duration,
}

impl FrameClock {
    fn owns(&self, gate: &Gate) -> bool {
        self.timer.as_ref().is_some_and(|t| t.generation == gate.generation)
            && self.last[FLIP as usize] == gate.plan.tick
    }

    pub(super) fn arm_gate(&mut self, gate: Gate) -> bool {
        if !self.owns(&gate) {
            return false;
        }
        self.timer.as_mut().unwrap().cadence.pending = Some(gate);
        true
    }

    fn finish_gate(&mut self, gate: &Gate, ready: Instant, entry: Instant) {
        if !self.owns(gate) {
            return;
        }
        let timer = self.timer.as_mut().unwrap();
        timer.clocks[FLIP as usize] = Clock {
            start: gate.anchor(ready, entry, timer.interval),
            first: gate.plan.tick,
        };
        if entry.saturating_duration_since(gate.released) > GAP {
            timer.cadence = Cadence::default();
            // A pause inside preparation would otherwise be invisible to
            // the next adaptive arrival, whose anchor is this very entry.
            if timer.pacer.take().is_some() {
                super::framepace::ADAPTIVE_HOLDING.store(false, Ordering::Relaxed);
            }
            return;
        }
        timer
            .cadence
            .observe(ready.saturating_duration_since(gate.released), entry);
        // Pair the adaptive sample with the final release, never D - R.
        // A racing next flip can own this lock: never block under CLOCK.
        if let Some(owner) = &timer.pacer
            && let Ok(mut pacer) = owner.try_lock()
        {
            pacer.presented(timer.clocks[FLIP as usize].start);
        }
    }
}

// Only a fast negative check. CLOCK serializes all writes to this flag
// and owns the gate itself, including across live cap changes.
pub(super) static GATE_ARMED: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_gate() -> Option<Gate> {
    if !GATE_ARMED.load(Ordering::Relaxed) {
        return None;
    }
    let mut clock = clock();
    GATE_ARMED.store(false, Ordering::Relaxed);
    clock.timer.as_mut()?.cadence.pending.take()
}

impl Gate {
    /// Target presentation instant for this gate.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    fn anchor(&self, ready: Instant, entry: Instant, interval: Duration) -> Instant {
        // Bounded wake jitter stays on the original grid. Late work and
        // larger oversleeps start a fresh period with no catch-up credit.
        if ready <= self.deadline
            && entry.saturating_duration_since(self.deadline) <= wake_tolerance(interval)
        {
            self.deadline
        } else {
            entry
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn wait(self) -> Option<Arrival> {
        if !clock().owns(&self) {
            return None;
        }
        Some(self.wait_at(Instant::now(), |deadline| {
            wait_for_deadline(deadline, super::WaitMode::Precise)
        }))
    }

    fn wait_at(
        self,
        ready: Instant,
        wait_until: impl FnOnce(Instant) -> (Duration, Duration),
    ) -> Arrival {
        let mut wait = (Duration::ZERO, Duration::ZERO);
        if ready < self.deadline {
            wait = wait_until(self.deadline);
        }
        Arrival {
            gate: self,
            ready,
            wait,
        }
    }
}

pub(crate) struct Arrival {
    gate: Gate,
    ready: Instant,
    wait: (Duration, Duration),
}

impl Arrival {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn finish(self, entry: Instant, accepted: bool, stats: &mut GateStats) {
        let Self {
            gate,
            ready,
            wait: (blocked, _late),
        } = self;
        if accepted {
            clock().finish_gate(&gate, ready, entry);
        }
        #[cfg(all(windows, feature = "diagnostics"))]
        if !blocked.is_zero() {
            use crate::copystat::{C, add};
            add(C::PaceWaits, 1);
            add(C::PaceUs, blocked.as_micros() as u64);
        }
        let _ = blocked;
        stats
            .work_us
            .push(ready.saturating_duration_since(gate.released).as_micros() as u64);
        stats.held += usize::from(ready < gate.deadline);
        stats.late += usize::from(ready > gate.deadline);
        stats.overruns += usize::from(
            ready <= gate.deadline
                && entry.saturating_duration_since(gate.deadline) > REPORT_OVERRUN,
        );
        stats.reserve = gate.reserve;
    }
}

#[derive(Default)]
pub(crate) struct GateStats {
    work_us: Vec<u64>,
    held: usize,
    late: usize,
    overruns: usize,
    reserve: Duration,
}

impl GateStats {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn report(&mut self) {
        if self.work_us.is_empty() {
            return;
        }
        self.work_us.sort_unstable();
        let ms =
            |pct: usize| self.work_us[((self.work_us.len() - 1) * pct + 50) / 100] as f64 / 1000.0;
        tracing::info!(
            flip_to_present_ms = ms(50),
            flip_to_present_p95_ms = ms(95),
            gate_held = self.held,
            gate_late = self.late,
            gate_overruns = self.overruns,
            reserve_ms = self.reserve.as_secs_f64() * 1000.0,
            "frame pacing: flip release to gate arrival"
        );
        self.work_us.clear();
        self.held = 0;
        self.late = 0;
        self.overruns = 0;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/frame/cadence.rs"]
mod tests;
