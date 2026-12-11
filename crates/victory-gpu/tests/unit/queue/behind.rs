use super::*;
use std::sync::Arc;

type Log = Arc<Mutex<Vec<String>>>;

/// A job of a test: what it stands at, and what it does.
enum T {
    /// Stands until the fence has the value.
    Wait(usize, u64),
    Run(&'static str, Log),
    /// Runs once the gate is open: a submission that takes long.
    Slow(&'static str, Log, Arc<(Mutex<bool>, Condvar)>),
    Signal(usize, u64, Log),
    Present(&'static str, Log),
    /// Takes others of its kind, waits that are met, and signals along.
    Group(Vec<&'static str>, Log, Vec<(usize, u64)>),
    /// Stands for its parts, which are known once the fence has the value.
    Folded(usize, u64, Vec<T>),
}

impl Work for T {
    type Ask = (usize, u64);
    fn ask(&self) -> Option<(usize, u64)> {
        match self {
            &T::Wait(fence, value) | &T::Folded(fence, value, _) => Some((fence, value)),
            _ => None,
        }
    }
    fn reason(_: &Self::Ask) -> Reason { Reason::Fence }
    fn met(ask: &(usize, u64)) -> bool {
        crate::fence::completed(ask.0 as This) >= ask.1
    }
    fn shows(&self) -> bool {
        matches!(self, T::Present(..))
    }
    fn runs(&self) -> bool {
        matches!(self, T::Run(..) | T::Slow(..) | T::Group(..) | T::Folded(..))
    }
    fn folded(&self) -> bool {
        matches!(self, T::Folded(..))
    }
    fn unfold(self) -> Vec<T> {
        match self {
            T::Folded(_, _, parts) => parts,
            other => vec![other],
        }
    }
    fn take_along(&mut self, next: T) -> Result<bool, T> {
        let T::Group(names, _, signals) = self else {
            return Err(next);
        };
        match next {
            T::Group(more, ..) if names.len() < 3 => {
                names.extend(more);
                Ok(true)
            }
            T::Wait(f, v) if crate::fence::completed(f as This) >= v || signals.contains(&(f, v)) => Ok(false),
            T::Signal(f, v, _) => {
                signals.push((f, v));
                Ok(false)
            }
            other => Err(other),
        }
    }
    fn go(self, forced: bool) {
        match self {
            T::Folded(..) => unreachable!("a folded one is unfolded"),
            T::Wait(..) => {
                if forced {
                    FORCED_HERE.with(|f| f.set(f.get() + 1));
                }
            }
            T::Run(name, log) | T::Present(name, log) => log.lock().unwrap().push(name.into()),
            T::Slow(name, log, gate) => {
                let mut open = gate.0.lock().unwrap();
                while !*open {
                    open = gate.1.wait(open).unwrap();
                }
                log.lock().unwrap().push(name.into());
            }
            T::Signal(fence, value, log) => {
                log.lock().unwrap().push(format!("signal {value}"));
                crate::fence::set(fence as This, value);
            }
            T::Group(names, log, signals) => {
                log.lock().unwrap().push(names.join("+"));
                for (fence, value) in signals {
                    crate::fence::set(fence as This, value);
                }
            }
        }
    }
    fn mark_now() -> u64 {
        NOW.get()
    }
    fn mark_later() -> u64 {
        LATER.get()
    }
    fn marked(&mut self, mark: u64) {
        let name = match self {
            T::Run(name, _) | T::Slow(name, ..) => name.to_string(),
            T::Group(names, ..) => names.join("+"),
            _ => "?".into(),
        };
        MARKS.with(|m| m.borrow_mut().push((name, mark)));
    }
}

thread_local! {
    static FORCED_HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// What [`Work::mark_now`] and [`Work::mark_later`] give in a test.
    static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static LATER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The marks submissions were done with, by name.
    static MARKS: std::cell::RefCell<Vec<(String, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// (Ported from Belobug/VIctory-Belobug-AMD 673be0e.) A submission is
/// done with the mark taken when it was put in the line, or, behind a
/// wait of its queue, at least the one taken when that wait went (what
/// is behind a wait may be written only before it is met); one taken
/// along with others, the highest of all.
#[test]
fn a_submission_needs_what_was_written_before_it_and_its_queues_waits() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let run = |name| T::Run(name, log.clone());
    NOW.set(5);
    lane.push(1, [run("a")]);
    NOW.set(6);
    lane.push(1, [T::Wait(f, 1), run("b")]);
    look(&lane);
    assert_eq!(MARKS.take(), [("a".to_string(), 5)], "b stands at its wait");
    // The wait is met later; what b reads may have been written just
    // before that.
    LATER.set(9);
    crate::fence::set(f as This, 1);
    look(&lane);
    assert_eq!(MARKS.take(), [("b".to_string(), 9)]);
    // Another queue went past no wait; this one did, for good.
    NOW.set(7);
    lane.push(2, [run("c")]);
    NOW.set(3);
    lane.push(1, [run("d")]);
    look(&lane);
    assert_eq!(MARKS.take(), [("c".to_string(), 7), ("d".to_string(), 9)]);
    // Taken along: a met wait between two parts raises them both.
    let part = |name| T::Group(vec![name], log.clone(), Vec::new());
    NOW.set(10);
    LATER.set(12);
    lane.push(3, [part("x"), T::Wait(f, 1), part("y")]);
    look(&lane);
    assert_eq!(MARKS.take(), [("x+y".to_string(), 12)]);
    // A present is no submission: it is told no mark.
    lane.push(3, [T::Present("present", log.clone())]);
    look(&lane);
    assert!(MARKS.take().is_empty());
    assert_eq!(*log.lock().unwrap(), ["a", "b", "c", "d", "x+y", "present"]);
}

fn fence() -> usize {
    let mut f = std::ptr::null();
    assert_eq!(crate::fence::create(std::ptr::null(), 0, 0, &crate::fence::FENCE_IIDS[0], &mut f), super::super::S_OK);
    f as usize
}

fn value(f: usize) -> u64 {
    crate::fence::completed(f as This)
}

fn look(lane: &Lane<T>) {
    let limit = lane.lock().next;
    lane.look(limit);
}

#[test]
fn a_delayed_fence_reports_its_head_until_the_producer_finishes() {
    let lane = Lane::new();
    let f = fence();
    let log: Log = Default::default();
    lane.push(1, [T::Wait(f, 2), T::Run("after", log.clone())]);
    assert_eq!(lane.look(u64::MAX), Reason::Fence);
    assert!(log.lock().unwrap().is_empty());
    lane.push(2, [T::Signal(f, 2, log.clone())]);
    lane.look(u64::MAX);
    assert!(lane.lock().items.is_empty());
    assert_eq!(*log.lock().unwrap(), ["signal 2", "after"]);
}

/// A queue's order is kept, a wait for another queue's signal holds only
/// what is behind it on its own queue, and the oldest goes first.
#[test]
fn queues_keep_their_order_and_wait_for_each_others_fences() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let run = |name| T::Run(name, log.clone());
    // The compute queue waits for what the graphics queue signals later.
    lane.push(2, [T::Wait(f, 1), run("compute")]);
    lane.push(1, [run("draw 1")]);
    lane.push_behind(1, false, T::Signal(f, 1, log.clone()), || panic!("the queue is not empty"));
    lane.push(1, [run("draw 2")]);
    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["draw 1", "signal 1", "compute", "draw 2"]);
    assert_eq!(value(f), 1);
    // Nothing in the line: a signal is at once.
    let mut done = false;
    lane.push_behind(1, false, T::Signal(f, 2, log.clone()), || done = true);
    assert!(done);
}

/// A submission takes what follows it in its queue along, up to what it
/// cannot take, which stays at its place; the counts come out even.
#[test]
fn submissions_take_those_behind_them_along() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let part = |name| T::Group(vec![name], log.clone(), Vec::new());
    lane.push(1, [part("a"), T::Wait(f, 0), part("b")]);
    lane.push(2, [part("other queue"), T::Wait(f, 1), part("behind a's signal")]);
    lane.push(1, [T::Signal(f, 1, log.clone()), T::Wait(f, 1), part("c"), part("d")]);
    lane.push(1, [T::Wait(f, 9), part("held"), T::Present("present", log.clone()), part("next frame")]);
    // What came after the look was asked for is not touched.
    let limit = lane.lock().next;
    lane.push(1, [part("later")]);
    lane.look(limit);
    assert_eq!(
        *log.lock().unwrap(),
        ["a+b+c", "other queue+behind a's signal", "d", "held", "present", "next frame"],
        "{:?}",
        lane.lock().items.len()
    );
    look(&lane);
    assert_eq!(log.lock().unwrap().last().unwrap(), "later");
    let state = lane.lock();
    assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
}

/// A wait that nothing meets holds its queue until a present, which
/// comes behind everything given before it and before what comes after.
#[test]
fn a_present_goes_behind_everything_before_it_met_or_not() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let run = |name| T::Run(name, log.clone());
    lane.push(2, [T::Wait(f, 9), run("held")]);
    lane.push(1, [run("draw")]);
    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["draw"], "the wait holds its queue and no other");
    lane.push(1, [T::Present("present", log.clone())]);
    lane.push(1, [run("next frame")]);
    lane.push(2, [T::Wait(f, 10), run("held again")]);
    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["draw", "held", "present", "next frame"]);
    assert_eq!(FORCED_HERE.get(), 1);
    // The second wait is met by a signal of the CPU.
    crate::fence::set(f as This, 10);
    look(&lane);
    assert_eq!(log.lock().unwrap().last().unwrap(), "held again");
    assert_eq!(FORCED_HERE.get(), 1);
    let state = lane.lock();
    assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
}

/// Work whose parts are not known holds a present, which is not forced
/// past it; with `VICTORY_FOLD_FORCE_MS` it is, after that long, and the
/// work keeps its place and goes once it is known.
#[test]
fn a_present_goes_past_folded_work_only_after_the_limit() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let run = |name| T::Run(name, log.clone());
    lane.push(1, [T::Folded(f, 1, vec![run("lists")])]);
    lane.push(1, [T::Present("present", log.clone())]);
    look(&lane);
    assert!(log.lock().unwrap().is_empty(), "without the switch it stands");
    let lane = Lane::new();
    lane.fold_force.set(Some(Duration::from_millis(30))).unwrap();
    lane.push(1, [T::Folded(f, 1, vec![run("lists")])]);
    lane.push(1, [T::Present("present", log.clone())]);
    lane.push(1, [run("next frame")]);
    look(&lane);
    assert!(log.lock().unwrap().is_empty(), "not before the limit");
    std::thread::sleep(Duration::from_millis(40));
    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["present"], "what is behind the folded work on its queue stays");
    assert_eq!(lane.lock().presents, 0);
    crate::fence::set(f as This, 1);
    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["present", "lists", "next frame"]);
    let state = lane.lock();
    assert_eq!((state.presents, state.runs, state.items.len(), state.stuck), (0, 0, 0, None));
}

/// With the thread: a fence behind a submission is not reached before the
/// submission has been done, presents hold the title back a frame later,
/// and a drain comes back when everything was done.
#[test]
fn the_title_goes_on_and_is_told_in_order() {
    let lane: &'static Lane<T> = Box::leak(Box::new(Lane::new()));
    std::thread::spawn(|| lane.serve());
    let log: Log = Default::default();
    let f = fence();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    lane.push(1, [T::Slow("slow", log.clone(), gate.clone())]);
    lane.push_behind(1, false, T::Signal(f, 1, log.clone()), || panic!("behind the submission"));
    lane.push(1, [T::Present("present 1", log.clone())]);
    // One present may be in the line: this returns with it there.
    lane.wait_presents(1);
    assert_eq!(value(f), 0);
    assert!(log.lock().unwrap().is_empty());
    // A fence behind a submission being done (no longer in the line).
    while lane.lock().running.is_none() {
        std::thread::yield_now();
    }
    lane.push(1, [T::Run("second", log.clone())]);
    lane.push(1, [T::Present("present 2", log.clone())]);
    let opener = {
        let gate = gate.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            *gate.0.lock().unwrap() = true;
            gate.1.notify_all();
        })
    };
    lane.wait_presents(1);
    assert!(value(f) == 1, "the first frame was done");
    lane.drain();
    assert_eq!(*log.lock().unwrap(), ["slow", "signal 1", "present 1", "second", "present 2"]);
    opener.join().unwrap();
    // A wait the CPU meets without telling anybody; a drain does not
    // stand at it.
    lane.push(1, [T::Wait(f, 5), T::Run("after the wait", log.clone())]);
    lane.drain();
    assert_eq!(log.lock().unwrap().len(), 5);
    lane.wait_runs(0);
    crate::fence::set(f as This, 5);
    while log.lock().unwrap().len() < 6 {
        std::thread::yield_now();
    }
}

/// A pending Present forms a frame-epoch barrier: ready next-frame entries
/// on other queues neither jump over Present while a current-frame list is
/// still translating nor coalesce into current-frame entries across Present.
#[test]
fn present_epoch_barrier_blocks_next_frame_jump_and_coalesce() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let group = |name| T::Group(vec![name], log.clone(), Vec::new());

    lane.push(2, [group("f1_q2")]);
    lane.push(1, [T::Folded(f, 1, vec![T::Run("f1_q1", log.clone())]), T::Present("present_1", log.clone())]);
    lane.push(2, [group("f2_q2")]);
    lane.push(3, [T::Run("f2_q3", log.clone())]);

    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["f1_q2"]);

    crate::fence::set(f as This, 1);
    look(&lane);
    assert_eq!(*log.lock().unwrap(), ["f1_q2", "f1_q1", "present_1", "f2_q2", "f2_q3"]);
    let state = lane.lock();
    assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
}

/// When Frame 1 has no translating folded lists and is blocked on an unmet
/// cross-queue fence `Wait`, a matching `Signal` queued after `Present(1)`
/// on another queue unblocks it cleanly with zero forced waits.
#[test]
fn pre_present_wait_unblocked_by_post_present_other_queue_signal() {
    let lane = Lane::new();
    let log: Log = Default::default();
    let f = fence();
    let run = |name| T::Run(name, log.clone());
    let forced_before = FORCED_HERE.get();

    lane.push(1, [T::Wait(f, 1), run("frame1_final"), T::Present("present_1", log.clone())]);
    lane.push(1, [run("frame2_q1")]);
    lane.push(2, [run("async_compute_n"), T::Signal(f, 1, log.clone())]);

    look(&lane);
    assert_eq!(
        *log.lock().unwrap(),
        ["async_compute_n", "signal 1", "frame1_final", "present_1", "frame2_q1"]
    );
    assert_eq!(FORCED_HERE.get(), forced_before, "cross-queue wait must be unblocked, not forced");
    let state = lane.lock();
    assert_eq!((state.presents, state.runs, state.items.len()), (0, 0, 0));
}

#[test]
fn first_wave_kick_caps_only_first_batch_after_present() {
    struct Waved {
        parts: Vec<u32>,
        present: bool,
        log: Arc<Mutex<Vec<Vec<u32>>>>,
    }
    impl Work for Waved {
        type Ask = ();
        fn ask(&self) -> Option<()> { None }
        fn reason(_: &()) -> Reason { Reason::Unknown }
        fn met(_: &()) -> bool { true }
        fn shows(&self) -> bool { self.present }
        fn runs(&self) -> bool { !self.present }
        fn first_wave_cap() -> Option<(usize, usize)> { Some((2, 0)) }
        fn take_along(&mut self, next: Self) -> Result<bool, Self> {
            if self.present || next.present || self.parts.len() >= 10 {
                return Err(next);
            }
            self.parts.extend(next.parts);
            Ok(true)
        }
        fn go(self, _forced: bool) {
            if !self.present {
                self.log.lock().unwrap().push(self.parts);
            }
        }
    }

    let lane: Lane<Waved> = Lane::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let part = |id| Waved { parts: vec![id], present: false, log: log.clone() };
    let present = || Waved { parts: Vec::new(), present: true, log: log.clone() };

    // Frame 0 (before any Present): no cap, all 5 coalesce into one batch.
    lane.push(1, [part(1), part(2), part(3), part(4), part(5), present()]);
    // Frame 1 (immediately after Present): first wave capped at 2 parts,
    // remaining 4 coalesce into one full Wave 2 batch.
    lane.push(1, [part(10), part(11), part(12), part(13), part(14), part(15), present()]);
    while lane.step(u64::MAX).is_ok() {}

    assert_eq!(
        *log.lock().unwrap(),
        vec![vec![1, 2, 3, 4, 5], vec![10, 11], vec![12, 13, 14, 15]]
    );
}

#[test]
fn present_ema_and_floor_clamp_smooth_oscillation_without_poisoning() {
    // First sample seeds the EMA; extreme loading pauses clamp at 120ms.
    let mut ema = update_present_ema_us(0, 34_000);
    assert_eq!(ema, 34_000);
    assert_eq!(present_pace_floor_us(ema, 16_000, 48_000, 97), 32_980);
    // Steady 22ms frames -> 97% = 21.34ms (inside [16, 48]ms).
    for _ in 0..40 {
        ema = update_present_ema_us(ema, 22_000);
    }
    let floor_32 = present_pace_floor_us(32_300, 16_000, 48_000, 97);
    assert_eq!(floor_32, 31_331, "32.3ms driving EMA must pace at ~31.3ms (not 28ms clamp)");
    let floor_40 = present_pace_floor_us(40_300, 16_000, 48_000, 97);
    assert_eq!(floor_40, 39_091, "40.3ms heavy scene EMA must pace at ~39.1ms");
    let floor_22 = present_pace_floor_us(ema, 16_000, 48_000, 97);
    assert!((21_000..=22_000).contains(&floor_22), "floor_22={floor_22}");
    // 5-second loading hitch is clamped to 120ms so EMA stays bounded.
    let after_hitch = update_present_ema_us(ema, 5_000_000);
    assert!(after_hitch < 35_000, "hitch must not poison EMA: {after_hitch}");
    // Fast 10ms frames clamp at min floor 16ms.
    assert_eq!(present_pace_floor_us(10_000, 16_000, 48_000, 97), 16_000);
    assert_eq!(present_pace_floor_us(0, 16_000, 48_000, 97), 0);
}

#[test]
fn pre_present_pacer_spaces_presents_while_gpu_busy_and_breaks_when_idle() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(true);
    struct PacedPresent(Arc<Mutex<Vec<Instant>>>);
    impl Work for PacedPresent {
        type Ask = ();
        fn ask(&self) -> Option<()> { None }
        fn reason(_: &()) -> Reason { Reason::Unknown }
        fn met(_: &()) -> bool { true }
        fn shows(&self) -> bool { true }
        fn runs(&self) -> bool { false }
        fn pre_present_pace_bounds_us() -> Option<(u64, u64)> { Some((6_000, 6_000)) }
        fn present_gpu_busy() -> bool { BUSY.load(Ordering::Relaxed) }
        fn go(self, _forced: bool) {
            self.0.lock().unwrap().push(Instant::now());
        }
    }

    let lane: Lane<PacedPresent> = Lane::new();
    let times = Arc::new(Mutex::new(Vec::new()));
    // Seed EMA so pacing is active immediately for the 2nd present.
    lane.lock().present_ema_us = 10_000;
    BUSY.store(true, Ordering::Relaxed);
    lane.push(1, [PacedPresent(times.clone()), PacedPresent(times.clone())]);
    assert!(lane.step(u64::MAX).is_ok());
    assert!(lane.step(u64::MAX).is_ok());
    let dt_busy = {
        let t = times.lock().unwrap();
        t[1].saturating_duration_since(t[0])
    };
    assert!(
        dt_busy >= Duration::from_millis(5),
        "pacer must space back-to-back presents while GPU is busy (got {dt_busy:?})"
    );

    // When GPU is idle (`present_gpu_busy() == false`), pacer must NOT stall.
    BUSY.store(false, Ordering::Relaxed);
    lane.push(1, [PacedPresent(times.clone())]);
    let t_idle0 = Instant::now();
    assert!(lane.step(u64::MAX).is_ok());
    let dt_idle = t_idle0.elapsed();
    assert!(
        dt_idle < Duration::from_millis(4),
        "pacer must break immediately when GPU is idle (got {dt_idle:?})"
    );
}
