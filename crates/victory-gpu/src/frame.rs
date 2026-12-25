//! Frame pacing: the title sets a frame interval and waits for each frame
//! to begin. Event clocks start together and share an interval, while a missed
//! blocking wait can rebase one event's clock. The token is the frame number.
//! Each event kind (origin, vblank, flip) happens once per tick, so two waits
//! for the same kind never end on the same tick: the title polls the origin
//! with "token on time-out" (starting its next frame at once) and is paced
//! by a blocking wait for the flip before each present.
//!
//! Single-authority pacing (Wave R1):
//! - Per-thread Windows high-resolution waitable timer (`VICTORY_FRAME_WAITABLE_TIMER`,
//!   default on) replaces coarse `std::thread::sleep` with a 600 us spin tail.
//! - Adaptive blocking-flip controller (`framepace`, `VICTORY_FRAME_PACING`, default on)
//!   eliminates unpaced sawtooth frame-time alternation without lowering ceilings.
//! - Two-stage present gate (`cadence`, `VICTORY_PRESENT_GATE`, default on) splits the
//!   blocking flip deadline between title release and final present entry.
//! - When DLSS-G or FSR-FG is active (`set_generation_active(true)`), both `framepace`
//!   and `cadence` automatically bypass so `VICTORY_ASYNC_PRESENT_FG` remains untouched.
//! - When non-FG single-authority pacing is active (`pacing_owns_cap() == true`),
//!   legacy `VICTORY_PRESENT_PACE` (`queue/behind.rs`) and `VICTORY_SEND_PRESENT_PACE`
//!   (`host/flight.rs`) automatically yield so sleep loops never stack.
//!
//! shortcut: event offsets are ignored (every event is at the tick); tie
//! the clock to presentation if a title paces by them.
//!
//! `VICTORY_FRAME_INTERVAL_MS=<ms>` ticks at that interval whatever the
//! title sets (16.667: 60 a second; 0: no wait at all, every wait ends at
//! once); unset, the title's interval as before. The loader gives the title
//! the matching frame rate too (`victory_loader::frame_rate`), as the title
//! would otherwise keep to its 30 with a limiter of its own.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::object::{HRESULT, S_FALSE, S_OK, This};

mod cadence;
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use cadence::{Gate, GateStats, take_gate};
mod framepace;

/// What a wait returns when its time is up first.
const TIMEOUT: HRESULT = S_FALSE;
/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// Only this event is the blocking flip before Present. Later kinds
/// share its clock slot but must never feed the adaptive controller.
const FLIP: u32 = 2;
const EVENT_KINDS: usize = 3;
/// Make the frame's token even if the wait times out (the title starts the
/// frame early).
const TOKEN_ON_TIMEOUT: u32 = 2;
const SIXTIETH: Duration = Duration::from_micros(16_667);
/// Final spin-wait margin before a frame-wait deadline (`1.5 ms`), absorbing
/// Windows `sleep()` timer overshoot (~0.5-1.5 ms).
const SPIN_MARGIN: Duration = Duration::from_micros(1500);
/// Final spin when reusing a Windows high-resolution waitable timer.
const TIMER_MARGIN: Duration = Duration::from_micros(600);

static TITLE_RATE_PATCH_FAILED: AtomicBool = AtomicBool::new(false);
/// True while DLSS-G or FSR-FG owns presentation cadence.
static GENERATION_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Whether the most recent `swap_chain.Present` succeeded.
static LAST_PRESENT_ACCEPTED: AtomicBool = AtomicBool::new(true);

/// Returns `true` when `Present()` runs asynchronously on `victory-send`
/// (`host::late_free_present()`). Under async presentation, the title's next
/// `WaitFrameEventX(FLIP)` can fire before the previous frame reaches
/// `swap_chain.Present()`, so `cadence::Split` cannot defer `pacer.released()`
/// to `victory-send` without lagging `pacer.anchor` by two frames (~48 ms) and
/// driving `framepace` to its 50 ms ceiling.
#[inline]
fn async_present_pipeline() -> bool {
    #[cfg(windows)]
    {
        crate::host::late_free_present()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Pure policy helper deciding whether `cadence::Split` should arm a present
/// gate for a blocking `FLIP`.
#[inline]
pub(crate) const fn should_arm_present_gate(
    gate_enabled: bool,
    generating: bool,
    async_present: bool,
) -> bool {
    gate_enabled && !generating && !async_present
}

/// Updates whether frame generation (DLSS-G or FSR-FG) currently owns present
/// cadence. While active, adaptive flip holding and the present gate bypass
/// automatically so asynchronous FG presentation runs undisturbed.
pub(crate) fn set_generation_active(active: bool) {
    let prev = GENERATION_ACTIVE.swap(active, Ordering::Relaxed);
    if active && !prev {
        cadence::GATE_ARMED.store(false, Ordering::Relaxed);
        framepace::ADAPTIVE_HOLDING.store(false, Ordering::Relaxed);
    }
}

/// Whether frame generation currently owns presentation cadence.
#[inline]
pub(crate) fn generation_active() -> bool {
    GENERATION_ACTIVE.load(Ordering::Relaxed)
}

/// Records whether the most recent `swap_chain.Present` succeeded; while
/// occluded/refused, the present gate keeps zero reserve at the flip.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn note_last_present_accepted(accepted: bool) {
    LAST_PRESENT_ACCEPTED.store(accepted, Ordering::Relaxed);
}

/// Returns `true` when non-FG single-authority pacing (`VICTORY_FRAME_PACING`
/// or synchronous-submit `VICTORY_PRESENT_GATE`) owns the pacing budget so
/// legacy `VICTORY_PRESENT_PACE` (`queue/behind.rs`) and
/// `VICTORY_SEND_PRESENT_PACE` (`host/flight.rs`) bypass without stacking.
#[inline]
pub(crate) fn pacing_owns_cap() -> bool {
    !GENERATION_ACTIVE.load(Ordering::Relaxed)
        && (framepace::enabled() || (cadence::enabled() && !async_present_pipeline()))
}

/// Leave the coupled millisecond override off when the loader could not
/// patch all of the title's rate and simulation settings.
pub fn decline_coupled_interval() {
    TITLE_RATE_PATCH_FAILED.store(true, Ordering::Relaxed);
}

/// `VICTORY_FRAME_INTERVAL_MS`: the interval asked for in place of the
/// title's (zero: no wait). Read once.
fn asked() -> Option<Duration> {
    if TITLE_RATE_PATCH_FAILED.load(Ordering::Relaxed) {
        return None;
    }
    static ASKED: OnceLock<Option<Duration>> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let spec = std::env::var("VICTORY_FRAME_INTERVAL_MS").ok()?;
        let ms = parse_ms(&spec);
        match ms {
            Some(d) => tracing::info!(
                interval = ?d,
                "frame interval of ours in place of the title's (VICTORY_FRAME_INTERVAL_MS)"
            ),
            None => tracing::warn!(
                spec,
                "VICTORY_FRAME_INTERVAL_MS: expected milliseconds from 0 to 1000; the title's interval kept"
            ),
        }
        ms
    })
}

/// `16.667` -> 16,667 us; 0 -> zero; negative, more than a second or not a
/// number -> `None`.
fn parse_ms(spec: &str) -> Option<Duration> {
    let ms = spec
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|ms| ms.is_finite() && (0.0..=1000.0).contains(ms))?;
    Some(Duration::from_nanos((ms * 1e6).round() as u64))
}

/// `VICTORY_FRAME_INTERVAL_US=<n>`: frames begin every `n` microseconds
/// whatever interval the title sets (16667: 60 a second, 8333: 120, 1000:
/// as fast as frames are made). Values outside 1,000..=1,000,000 are ignored.
fn interval_override() -> Option<Duration> {
    static OVERRIDE: OnceLock<Option<Duration>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        let us = std::env::var("VICTORY_FRAME_INTERVAL_US")
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()?;
        let interval = (1_000..=1_000_000)
            .contains(&us)
            .then(|| Duration::from_micros(us));
        match interval {
            Some(interval) => {
                tracing::info!(?interval, "VICTORY_FRAME_INTERVAL_US: frame interval overridden")
            }
            None => tracing::warn!(us, "VICTORY_FRAME_INTERVAL_US outside 1000..=1000000: ignored"),
        }
        interval
    })
}

/// The interval of a cap of `fps` frames a second (> 0), rounded to the
/// nearest microsecond: 8_333 at 120.
fn interval_of(fps: u32) -> Duration {
    Duration::from_micros((1_000_000u64 + u64::from(fps) / 2) / u64::from(fps))
}

/// Relative due time in negative 100 ns units and a finite timeout in ms.
/// Never pass a zero (absolute) due time or INFINITE to the OS.
#[cfg(any(windows, test))]
fn timer_request(coarse: Duration) -> Option<(i64, u32)> {
    let ticks = i64::try_from(coarse.as_nanos().div_ceil(100)).ok()?;
    // A hang backstop only. Coalesced kernel ticks can outlast a short guard.
    let timeout = u32::try_from(coarse.as_millis()).ok()?.checked_add(50)?;
    (ticks != 0 && timeout != u32::MAX).then_some((-ticks, timeout))
}

#[cfg(windows)]
mod waitable {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SYNCHRONIZATION_SYNCHRONIZE,
        SetWaitableTimer, TIMER_MODIFY_STATE, WaitForSingleObject,
    };

    // Each caller reuses its own high-resolution waitable timer handle so
    // concurrent waits on different threads never reset each other's timer.
    thread_local! {
        static TIMER: Option<OwnedHandle> = open();
    }

    pub(super) fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            let enabled = crate::toggled!("VICTORY_FRAME_WAITABLE_TIMER");
            if enabled {
                tracing::info!(
                    spin_us = TIMER_MARGIN.as_micros() as u64,
                    "frame pacing: per-thread high-resolution waitable timers (VICTORY_FRAME_WAITABLE_TIMER)"
                );
            }
            enabled
        })
    }

    fn open() -> Option<OwnedHandle> {
        // SAFETY: unnamed, auto-reset high-resolution waitable timer with default security attributes.
        let raw = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: fresh handle has a single owner and closes at TLS teardown.
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    pub(super) fn sleep_until(wake: Instant) -> bool {
        let result = TIMER
            .try_with(|timer| {
                let Some(timer) = timer else {
                    return WAIT_FAILED;
                };
                let coarse = wake.saturating_duration_since(Instant::now());
                if coarse.is_zero() {
                    return WAIT_OBJECT_0;
                }
                let Some((due, timeout)) = timer_request(coarse) else {
                    return WAIT_FAILED;
                };
                let handle = timer.as_raw_handle();
                // SAFETY: timer stays live and private to this thread; kernel
                // copies `due` synchronously; no callback or repeat period.
                unsafe {
                    if SetWaitableTimer(handle, &due, 0, None, std::ptr::null(), 0) == 0 {
                        return WAIT_FAILED;
                    }
                    WaitForSingleObject(handle, timeout)
                }
            })
            .unwrap_or(WAIT_FAILED);
        if result == WAIT_TIMEOUT {
            static TIMEOUT_WARN: std::sync::Once = std::sync::Once::new();
            TIMEOUT_WARN.call_once(|| {
                tracing::warn!("frame pacing: waitable timer guard timed out, using fallback wait");
            });
        } else if result != WAIT_OBJECT_0 {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| {
                tracing::warn!(
                    "frame pacing: waitable timer unavailable or failed, using fallback wait"
                );
            });
        }
        result == WAIT_OBJECT_0
    }

    #[cfg(test)]
    pub(super) fn handle_id() -> Option<usize> {
        TIMER.with(|t| t.as_ref().map(|h| h.as_raw_handle() as usize))
    }
}

/// Splits a wait duration into `(coarse_sleep, spin_tail)`: sleeps up to
/// [`SPIN_MARGIN`] before the deadline and spins the remaining tail.
fn sleep_spin_split(wait: Duration) -> (Duration, Duration) {
    if wait.is_zero() {
        return (Duration::ZERO, Duration::ZERO);
    }
    if wait > SPIN_MARGIN {
        (wait - SPIN_MARGIN, SPIN_MARGIN)
    } else {
        (Duration::ZERO, wait)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitMode {
    Coarse,
    Precise,
}

/// Measure actual blocking against the original target, including coarse overshoot.
fn wait_with_timer(
    deadline: Instant,
    mode: WaitMode,
    mut now: impl FnMut() -> Instant,
    sleep: impl FnOnce(Duration),
    timer: Option<impl FnOnce(Instant) -> bool>,
) -> (Duration, Duration) {
    let began = now();
    let margin = if mode == WaitMode::Precise {
        TIMER_MARGIN
    } else {
        Duration::ZERO
    };
    let fallback = match timer {
        None => Some(began),
        Some(wait) => {
            if deadline.saturating_duration_since(began) <= margin || wait(deadline - margin) {
                None
            } else {
                // Never restart a relative sleep after a failed arm or wait.
                Some(now())
            }
        }
    };
    if let Some(start) = fallback {
        let remaining = deadline.saturating_duration_since(start);
        let coarse = if mode == WaitMode::Precise {
            sleep_spin_split(remaining).0
        } else {
            remaining
        };
        if !coarse.is_zero() {
            sleep(coarse);
        }
    }
    let mut end = began;
    if end < deadline {
        end = now();
        while mode == WaitMode::Precise && end < deadline {
            std::hint::spin_loop();
            end = now();
        }
    }
    (
        end.saturating_duration_since(began),
        end.saturating_duration_since(deadline),
    )
}

fn wait_for_deadline(deadline: Instant, mode: WaitMode) -> (Duration, Duration) {
    #[cfg(windows)]
    if waitable::enabled() {
        return wait_with_timer(
            deadline,
            mode,
            Instant::now,
            std::thread::sleep,
            Some(waitable::sleep_until),
        );
    }
    wait_with_timer(
        deadline,
        mode,
        Instant::now,
        std::thread::sleep,
        None::<fn(Instant) -> bool>,
    )
}

#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
    /// The tick number at `start` (ticks go on across interval changes).
    first: u64,
}

struct Timer {
    generation: u64,
    interval: Duration,
    clocks: [Clock; EVENT_KINDS],
    cadence: cadence::Cadence,
    // A restart drops the old history. A flip still waiting on that cap
    // can finish without publishing its release into the new controller.
    pacer: Option<Arc<Mutex<framepace::Pacer>>>,
}

impl Timer {
    fn new(start: Instant, interval: Duration, first: u64) -> Self {
        Self {
            generation: 0,
            interval,
            clocks: [Clock { start, first }; EVENT_KINDS],
            cadence: Default::default(),
            pacer: None,
        }
    }

    fn flip_pacer(
        &mut self,
        kind: u32,
        plan: &Plan,
        pacing: Pacing,
        generating: bool,
    ) -> Option<Arc<Mutex<framepace::Pacer>>> {
        // Generation owns presentation pacing. Discard the old controller
        // even on a poll, without disturbing any in-flight wait or native tick.
        if kind == FLIP && generating {
            self.pacer = None;
            return None;
        }
        if kind != FLIP || plan.poll || plan.hr != S_OK {
            return None;
        }
        if !pacing.adaptive {
            self.pacer = None;
            return None;
        }
        Some(Arc::clone(self.pacer.get_or_insert_with(Default::default)))
    }
}

#[derive(Default)]
struct FrameClock {
    timer: Option<Timer>,
    /// The last completed tick per event, serialized with cap changes by CLOCK.
    last: [u64; EVENT_KINDS],
}

static CLOCK: Mutex<FrameClock> = Mutex::new(FrameClock {
    timer: None,
    last: [0; EVENT_KINDS],
});
static FRAME: AtomicU64 = AtomicU64::new(0);
/// Per event kind (origin, vblank, flip and later kinds): mirror of the last
/// tick a wait ended on.
static LAST: [AtomicU64; EVENT_KINDS] = [const { AtomicU64::new(0) }; EVENT_KINDS];

fn clock() -> std::sync::MutexGuard<'static, FrameClock> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn last_atomic(kind: u32) -> &'static AtomicU64 {
    &LAST[(kind as usize).min(EVENT_KINDS - 1)]
}

impl FrameClock {
    fn timer_at(&mut self, now: Instant) -> &mut Timer {
        self.timer.get_or_insert_with(|| {
            let interval = asked().or_else(interval_override).unwrap_or(SIXTIETH);
            Timer::new(now, interval, 0)
        })
    }

    fn restart(&mut self, interval: Duration) {
        let first = self
            .last
            .iter()
            .copied()
            .chain(LAST.iter().map(|t| t.load(Ordering::Relaxed)))
            .max()
            .unwrap_or(0);
        let mut timer = Timer::new(Instant::now(), interval, first);
        timer.generation = self
            .timer
            .as_ref()
            .map_or(0, |old| old.generation.wrapping_add(1));
        self.timer = Some(timer);
        cadence::GATE_ARMED.store(false, Ordering::Relaxed);
        framepace::ADAPTIVE_HOLDING.store(false, Ordering::Relaxed);
    }

    fn publish_holding(&self, owner: &Arc<Mutex<framepace::Pacer>>, holding: bool) {
        if let Some(current) = self.timer.as_ref().and_then(|t| t.pacer.as_ref())
            && Arc::ptr_eq(current, owner)
        {
            framepace::ADAPTIVE_HOLDING.store(holding, Ordering::Relaxed);
        }
    }

    fn complete(&mut self, index: usize, generation: u64, plan: &Plan, arrival: Instant) {
        let Some(timer) = &mut self.timer else { return };
        if timer.generation != generation {
            return;
        }
        timer.clocks[index].finish_hold(plan, arrival);
        self.last[index] = self.last[index].max(plan.tick);
        LAST[index].fetch_max(plan.tick, Ordering::Relaxed);
    }
}

/// Device method: a frame every `length` microseconds. The period is how
/// many intervals a frame may take to reach the display (pipeline depth),
/// not part of the rate.
pub(crate) extern "system" fn set_interval(
    _: This,
    _output: This,
    length: u32,
    period: u32,
    flags: u32,
) -> HRESULT {
    let asked_by_title = match length {
        0 => SIXTIETH,
        us => Duration::from_micros(u64::from(us)),
    };
    // VICTORY_FRAME_INTERVAL_MS first, then VICTORY_FRAME_INTERVAL_US.
    // The loader patches the title's own rate to the same interval, so its
    // limiter does not keep a 33.3 ms tick under a 1 ms clock.
    let interval = asked().or_else(interval_override).unwrap_or(asked_by_title);
    tracing::info!(?interval, title = ?asked_by_title, period, flags, "frame interval");
    clock().restart(interval);
    S_OK
}

/// Device method: events are scheduled at every tick.
pub(crate) extern "system" fn schedule(
    _: This,
    _kind: u32,
    _offset: u32,
    _list: *const u8,
    _flags: u32,
) -> HRESULT {
    S_OK
}

/// Frames begun so far (frame waits that ended).
pub(crate) fn current() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

/// For tests of what is done once a frame.
#[cfg(test)]
pub(crate) fn test_advance() {
    FRAME.fetch_add(1, Ordering::Relaxed);
}

fn flip_rebase() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        framepace::parse(std::env::var("VICTORY_FLIP_REBASE").ok().as_deref())
    })
}

fn catch_up() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("VICTORY_FRAME_CATCH_UP").is_ok_and(|v| v.trim() == "1")
    })
}

fn late_waits() -> bool {
    static SLEEP: OnceLock<bool> = OnceLock::new();
    *SLEEP.get_or_init(|| std::env::var_os("VICTORY_LATE_WAITS").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy)]
struct Pacing {
    rebase: bool,
    catch_up: bool,
    late_waits: bool,
    adaptive: bool,
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    tick: u64,
    poll: bool,
    hr: HRESULT,
    target: Duration,
    planned: Duration,
    /// Portion of the planned wait added by the adaptive pacer.
    extra: Duration,
}

impl Plan {
    fn sample<'a>(
        &mut self,
        pacer: Option<&'a Mutex<framepace::Pacer>>,
        now: Instant,
        interval_us: u32,
        limit: Duration,
    ) -> Option<std::sync::MutexGuard<'a, framepace::Pacer>> {
        let mut pacer = pacer?.try_lock().ok()?;
        if let Some(hold) = pacer.arrived(now, interval_us) {
            self.hold(hold, limit);
        }
        Some(pacer)
    }

    fn hold(&mut self, requested: Duration, limit: Duration) {
        let extra = requested.min(limit).saturating_sub(self.planned);
        if let Some(target) = self.target.checked_add(extra) {
            self.target = target;
            self.planned += extra;
            self.extra += extra;
        }
    }
}

fn plan(
    elapsed: Duration,
    interval: Duration,
    first: u64,
    last: u64,
    limit: Duration,
    pacing: Pacing,
) -> Option<Plan> {
    if interval.is_zero() {
        let tick = last.checked_add(1)?;
        return Some(Plan {
            tick,
            poll: false,
            hr: S_OK,
            target: elapsed,
            planned: Duration::ZERO,
            extra: Duration::ZERO,
        });
    }
    let period = interval.as_nanos().max(1);
    let poll = limit < interval;
    let after = last.checked_add(1)?;
    let next = first
        .checked_add(u64::try_from(elapsed.as_nanos() / period).ok()?)?
        .checked_add(1)?
        .max(after);
    let at = u128::from(next - first).checked_mul(period)?;
    let remaining = at.saturating_sub(elapsed.as_nanos());
    let (tick, hr, planned) = if !pacing.late_waits
        && next > after
        && (pacing.catch_up || limit.as_nanos() >= remaining)
    {
        (next - 1, S_OK, Duration::ZERO)
    } else if remaining > limit.as_nanos() {
        (next, TIMEOUT, limit)
    } else {
        (next, S_OK, Duration::from_nanos(u64::try_from(remaining).ok()?))
    };
    Some(Plan {
        tick,
        poll,
        hr,
        target: elapsed.checked_add(planned)?,
        planned,
        extra: Duration::ZERO,
    })
}

impl Clock {
    fn finish_hold(&mut self, plan: &Plan, arrival: Instant) {
        if !plan.extra.is_zero()
            && self.first == plan.tick
            && self.start == arrival
            && let Some(release) = arrival.checked_add(plan.extra)
        {
            self.start = release;
        }
    }

    fn plan_with_rebase(
        &mut self,
        now: Instant,
        interval: Duration,
        last: u64,
        limit: Duration,
        pacing: Pacing,
    ) -> Plan {
        let elapsed = now.saturating_duration_since(self.start);
        let Some(p) = plan(elapsed, interval, self.first, last, limit, pacing) else {
            return Plan {
                tick: last,
                poll: limit < interval,
                hr: TIMEOUT,
                target: elapsed,
                planned: Duration::ZERO,
                extra: Duration::ZERO,
            };
        };
        if pacing.rebase && !interval.is_zero() && !p.poll && p.hr == S_OK && p.planned.is_zero() {
            self.start = now;
            self.first = p.tick;
        }
        p
    }
}

/// The next tick after now and after the last one a wait for `kind` ended
/// on, and how long until it.
#[cfg(test)]
fn next_tick(kind: u32) -> (u64, Duration) {
    let mut clock = clock();
    let index = (kind as usize).min(EVENT_KINDS - 1);
    let last = clock.last[index].max(last_atomic(kind).load(Ordering::Relaxed));
    let now = Instant::now();
    let timer = clock.timer_at(now);
    if timer.interval.is_zero() {
        return (last + 1, Duration::ZERO);
    }
    let c = &timer.clocks[index];
    let elapsed = now.saturating_duration_since(c.start).as_nanos();
    let interval = timer.interval.as_nanos().max(1);
    let tick = (c.first + (elapsed / interval + 1) as u64).max(last + 1);
    let at = u128::from(tick - c.first) * interval;
    (
        tick,
        Duration::from_nanos(at.saturating_sub(elapsed) as u64),
    )
}

/// Device method: blocks until the next tick (or the time-out); an origin
/// wait then hands out the new frame's token. Other events keep the token
/// the title passes.
pub(crate) extern "system" fn wait(
    _: This,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    let origin = kind == ORIGIN;
    let limit = Duration::from_millis(u64::from(timeout_ms));
    let index = (kind as usize).min(EVENT_KINDS - 1);
    let pacing = Pacing {
        rebase: flip_rebase(),
        catch_up: catch_up(),
        late_waits: late_waits(),
        adaptive: kind == FLIP && framepace::enabled(),
    };
    let gate_enabled = kind == FLIP && cadence::enabled();
    let (start, interval_us, generation, mut plan, now, pacer, reserve) = {
        let mut clock = clock();
        let now = Instant::now();
        let previous = clock.last[index].max(last_atomic(kind).load(Ordering::Relaxed));
        let timer = clock.timer_at(now);
        let interval = timer.interval;
        let generating = kind == FLIP && generation_active();
        let interval_us = interval.as_micros() as u32;
        let reserve = if kind == FLIP && limit >= interval && !interval.is_zero() {
            cadence::GATE_ARMED.store(false, Ordering::Relaxed);
            let direct = should_arm_present_gate(gate_enabled, generating, async_present_pipeline());
            timer
                .cadence
                .begin(now, interval, direct, 0)
                .map(|reserve| {
                    if LAST_PRESENT_ACCEPTED.load(Ordering::Relaxed) {
                        reserve
                    } else {
                        Duration::ZERO
                    }
                })
        } else {
            None
        };
        let c = &mut timer.clocks[index];
        let start = c.start;
        let plan = if reserve.is_some() {
            c.plan_gated(now, interval, previous, limit, pacing)
        } else {
            c.plan_with_rebase(now, interval, previous, limit, pacing)
        };
        let pacer = timer.flip_pacer(kind, &plan, pacing, generating);
        if kind == FLIP && timer.pacer.is_none() {
            framepace::ADAPTIVE_HOLDING.store(false, Ordering::Relaxed);
        }
        (start, interval_us, timer.generation, plan, now, pacer, reserve)
    };
    let sample = plan.sample(pacer.as_deref(), now, interval_us, limit);
    if let (Some(sample), Some(owner)) = (&sample, &pacer)
        && sample.holding() != framepace::ADAPTIVE_HOLDING.load(Ordering::Relaxed)
    {
        clock().publish_holding(owner, sample.holding());
    }
    let split = cadence::Split::new(start, &plan, reserve);
    let _called = crate::timeline::span("the title's frame wait");
    let Plan {
        mut hr,
        target,
        planned,
        ..
    } = plan;
    let (blocked, _late) = if planned.is_zero() {
        (Duration::ZERO, Duration::ZERO)
    } else if let Some(deadline) = start.checked_add(target) {
        match &split {
            Some(s) if s.release_at < deadline => wait_for_deadline(s.release_at, WaitMode::Coarse),
            _ => wait_for_deadline(deadline, WaitMode::Precise),
        }
    } else {
        hr = TIMEOUT;
        (Duration::ZERO, Duration::ZERO)
    };
    if hr == S_OK {
        if split.is_none()
            && let Some(mut pacer) = sample
        {
            pacer.released(Instant::now());
        }
        let mut clock = clock();
        clock.complete(index, generation, &plan, now);
        if let Some(split) = split
            && clock.arm_gate(split.released(generation, &mut plan))
        {
            cadence::GATE_ARMED.store(true, Ordering::Relaxed);
        }
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    {
        use crate::copystat::{C, add};
        add(C::PaceWaits, 1);
        add(C::PaceUs, blocked.as_micros() as u64);
    }
    pace::waited(kind, timeout_ms, flags, hr, blocked);
    // A frame begun on a time-out takes no tick: its flip still does.
    if origin && (hr == S_OK || flags & TOKEN_ON_TIMEOUT != 0) {
        // Tokens count frames (consecutive), not ticks.
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        #[cfg(windows)]
        crate::streamline::reflex_sleep(frame as u32);
        pace::begun();
        if !token.is_null() {
            // SAFETY: checked non-null; the title passes its token.
            unsafe { token.write(frame) };
        }
    }
    #[cfg(feature = "diagnostics")]
    tracing::debug!(
        kind,
        timeout_ms,
        flags,
        hr,
        tick = plan.tick,
        wait_us = blocked.as_micros() as u64,
        frame = current(),
        "frame wait"
    );
    hr
}

/// How even the frames are (`VICTORY_TIMER_LOG=1`): the times between frame
/// beginnings, logged every 5 s by bands, with the pairs of a short frame
/// next to a long one (a 16/33 alternation shows as many of them), and
/// the frame waits by kind, time-out and how they ended.
mod pace {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Upper edges of the bands, in milliseconds (the last band is open).
    const BANDS: [f64; 6] = [12.0, 20.0, 28.0, 38.0, 55.0, 70.0];

    struct Stats {
        since: Instant,
        last: Option<Instant>,
        last_ms: f64,
        bands: [u32; 7],
        sum_ms: f64,
        max_ms: f64,
        n: u32,
        alternations: u32,
    }

    static STATS: Mutex<Option<Stats>> = Mutex::new(None);

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_TIMER_LOG").is_ok_and(|v| v.trim() == "1"))
    }

    /// Waits of the last 5 s by kind, time-out, flags and how they ended:
    /// (kind, timeout_ms, flags, ended) with their count and sleep.
    struct Waits {
        since: Instant,
        by: Vec<((u32, u32, u32, &'static str), u32, Duration)>,
    }

    static WAITS: Mutex<Option<Waits>> = Mutex::new(None);

    /// A frame wait ended (`slept`: how long it slept).
    pub(super) fn waited(
        kind: u32,
        timeout_ms: u32,
        flags: u32,
        hr: super::HRESULT,
        slept: Duration,
    ) {
        if !on() {
            return;
        }
        let ended = match (hr == super::TIMEOUT, slept.is_zero()) {
            (true, _) => "timed out",
            (false, true) => "at once",
            (false, false) => "slept to the tick",
        };
        let key = (kind, timeout_ms, flags, ended);
        let now = Instant::now();
        let mut waits = WAITS.lock().unwrap_or_else(|e| e.into_inner());
        let w = waits.get_or_insert_with(|| Waits {
            since: now,
            by: Vec::new(),
        });
        match w.by.iter_mut().find(|(k, ..)| *k == key) {
            Some((_, n, sum)) => {
                *n += 1;
                *sum += slept;
            }
            None => w.by.push((key, 1, slept)),
        }
        if now - w.since >= Duration::from_secs(5) {
            let list = w
                .by
                .iter()
                .map(|((kind, timeout_ms, flags, ended), n, sum)| {
                    format!(
                        "kind {kind} time-out {timeout_ms} ms flags {flags:#x} {ended}: {n}, {:.1} ms slept",
                        sum.as_secs_f64() * 1e3
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            tracing::info!("frame waits in the last 5 s: {list}");
            w.since = now;
            w.by.clear();
        }
    }

    pub(super) fn begun() {
        if !on() {
            return;
        }
        let now = Instant::now();
        let mut stats = STATS.lock().unwrap_or_else(|e| e.into_inner());
        let s = stats.get_or_insert_with(|| Stats {
            since: now,
            last: None,
            last_ms: 0.0,
            bands: [0; 7],
            sum_ms: 0.0,
            max_ms: 0.0,
            n: 0,
            alternations: 0,
        });
        if let Some(last) = s.last.replace(now) {
            let ms = (now - last).as_secs_f64() * 1e3;
            let band = BANDS
                .iter()
                .position(|&edge| ms < edge)
                .unwrap_or(BANDS.len());
            s.bands[band] += 1;
            s.sum_ms += ms;
            s.max_ms = s.max_ms.max(ms);
            if s.n > 0 && (ms < 20.0 && s.last_ms > 28.0 || ms > 28.0 && s.last_ms < 20.0) {
                s.alternations += 1;
            }
            s.last_ms = ms;
            s.n += 1;
        }
        if now - s.since >= Duration::from_secs(5) && s.n > 0 {
            tracing::info!(
                frames = s.n,
                mean_ms = format_args!("{:.2}", s.sum_ms / f64::from(s.n)),
                max_ms = format_args!("{:.1}", s.max_ms),
                bands = ?s.bands,
                alternations = s.alternations,
                "frame pacing: times between frame beginnings (bands <12, <20, <28, <38, <55, <70, more ms)"
            );
            s.since = now;
            s.bands = [0; 7];
            s.sum_ms = 0.0;
            s.max_ms = 0.0;
            s.n = 0;
            s.alternations = 0;
        }
    }
}

/// Device method: no statistics are kept, so none are returned.
pub(crate) extern "system" fn statistics(
    _: This,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    S_OK
}

#[cfg(test)]
#[path = "../tests/unit/frame.rs"]
mod tests;
