//! Submissions prepared and sent by a thread of ours, in order, instead of by
//! the thread of the title that submits them (`VICTORY_ASYNC_SUBMIT=1`).
//!
//! The idea and the argument are fxceless/victory-fork's, commit f85101b6
//! (GPL-3.0-or-later, as this): a profile had the title's render thread inside
//! `queue::execute` for 202 of 292 ms of a frame while its recording threads
//! and the card stood idle, and the title does nothing with the result of that
//! work: it only has to be done before the lists run, in order. (Here, at
//! 77-79 ms a frame: 58 ms of it in the submit calls, the card idle for 37 ms
//! behind them.) What differs from that commit: one line for all queues, kept
//! in the order of the title's calls; the present stands in it too; nobody but
//! our thread runs what is in it.
//!
//! With the switch a submission's lists are taken from the title's lists (as
//! they are for every flight, `crate::list::detach`) and put in the [`Lane`],
//! with what they wait for, the queues' fence waits and signals, and the
//! presents. [`Lane::serve`], on a thread of ours, takes from it whatever is
//! free to run, the oldest first; within a queue the order is the title's,
//! always. What tells the title that work is done (fence values,
//! bottom-of-pipe writes) is told by the flights as before, when the card has
//! run them: later than the title's call by more than before, never earlier.
//!
//! What the title may do between its submit call and the moment our thread
//! prepares the lists, and why that is all right:
//!
//! - Reset or release the lists and allocators: their host sides, upload
//!   memory and draw state were taken out of them.
//! - Write upload memory, descriptors, constants for later lists: those of
//!   lists submitted are the card's to read until a fence behind them is
//!   reached, on the console as here; no fence behind them is reached before
//!   the lists have run ([`signal`] goes into the line behind them).
//! - Signal, wait, present on the queue: in the line behind them.
//! - Write a fence or a value in memory by the CPU: at once; our thread looks
//!   at what it stands at again ([`wake`], and every millisecond).
//! - Map pages (`CopyPageMappingsBatchX`): at once, as before, where the lists
//!   on the card may be reading them too; the bytes of uploads were read when
//!   the lists were recorded.
//! - Ask for something that has to see earlier submissions done (a read-back,
//!   a fence waited for without an event): [`drain`] first.
//! - Release a texture or a view's memory: what is retired waits for what is
//!   in the line too ([`queued`]).
//!
//! The line is bounded: a present returns when the one before it was shown
//! ([`frames_most`]), and a submission when at most [`runs_most`] are in the
//! line.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::This;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    Unknown,
    Recording,
    Fence,
    Value,
}

impl Reason {
    fn heads(reasons: impl IntoIterator<Item = Reason>) -> Reason {
        let mut best = Reason::Unknown;
        for r in reasons {
            match (best, r) {
                (Reason::Recording, _) => break,
                (_, Reason::Recording) => best = Reason::Recording,
                (Reason::Unknown, other) => best = other,
                _ => {}
            }
        }
        best
    }
}

/// One thing in the line: what it stands at, if it does, and what it does.
pub(super) trait Work: Send {
    /// What has to be met before it goes.
    type Ask;
    fn ask(&self) -> Option<Self::Ask>;
    fn met(ask: &Self::Ask) -> bool;
    fn reason(_: &Self::Ask) -> Reason { Reason::Unknown }
    /// Whether it is a present: everything before it goes first, met or not.
    fn shows(&self) -> bool;
    /// Whether it is a submission.
    fn runs(&self) -> bool;
    /// Whether it stands for other work, which takes its place in the line
    /// once it is free to go ([`Work::unfold`]).
    fn folded(&self) -> bool {
        false
    }
    fn unfold(self) -> Vec<Self>
    where
        Self: Sized,
    {
        vec![self]
    }
    /// Waits until a folded one is free to go.
    fn settle(_: &Self::Ask) {}
    /// Optional work-helping when `victory-submit` is blocked on a folded
    /// entry and would otherwise sleep waiting for background workers.
    fn help_blocked(_: &Self::Ask) -> bool {
        false
    }
    /// Optional micro-wait budget (microseconds) when `take_along` hits a
    /// folded `Job::Lists` right behind a ready submission while the GPU still
    /// has queued flights, allowing the two submissions to coalesce cleanly.
    fn coalesce_folded_us() -> u64 {
        0
    }
    /// Optional minimum inter-present spacing floor (microseconds) for
    /// post-present damping when the `Lane` is nearly empty (`presents == 0 &&
    /// runs < 18`), preventing short pre-buffered frames from draining the queue
    /// dry and triggering un-coalesced Period-2 long frames.
    fn post_present_floor_us() -> u64 {
        0
    }
    /// Whether the host GPU currently has enough queued work that a brief
    /// coalescing pause cannot starve the card.
    fn gpu_has_backlog() -> bool {
        false
    }
    /// Whether `self` (e.g. a `Signal`) unblocks `other` (e.g. a `Wait` on another
    /// queue), so the join loop should break right after taking `self` to let the
    /// other queue launch in parallel.
    fn wakes_other(&self, _other: &Self) -> bool {
        false
    }

    /// Takes `next`, what its queue was given behind it, along to be done with
    /// it; or gives it back. Whether it is a submission that was taken.
    fn take_along(&mut self, next: Self) -> Result<bool, Self>
    where
        Self: Sized,
    {
        Err(next)
    }
    /// Does it. `forced`: its wait was not met.
    fn go(self, forced: bool);
    /// A mark taken when an entry that runs is put in the line (by the thread
    /// that puts it, before the line's lock): the round of the heaps' records
    /// begun after that (`crate::heap_marks`). 0: none.
    fn mark_now() -> u64 {
        0
    }
    /// A mark taken when a wait goes or is taken along (on our thread): a
    /// round that begins after.
    fn mark_later() -> u64 {
        0
    }
    /// Whether what its queue has behind this wait may have been written
    /// only just before the wait was met (by the CPU, which writes, then
    /// meets the wait): it was met in memory. A wait met by a bottom-of-pipe
    /// write of a flight or of the submission it is taken along with is the
    /// card's order, not the CPU's.
    fn raises(&self) -> bool {
        true
    }
    /// Told just before [`Work::go`] of a submission: the highest mark of
    /// what it is made of and of the waits its queue went past.
    fn marked(&mut self, _mark: u64) {}
    /// Optional `(max_parts, max_lists)` cap for the first submission batch of
    /// a fresh frame (immediately after a `Present`) so `victory-send` and the
    /// GPU receive Wave 1 early instead of stalling behind a monolithic
    /// full-frame join.
    fn first_wave_cap() -> Option<(usize, usize)> {
        None
    }
    /// Number of command lists currently carried by this submission (for
    /// [`Work::first_wave_cap`]).
    fn list_count(&self) -> usize {
        0
    }
    /// Optional `(min_us, max_us)` clamp for the Pre-`Job::Present` adaptive EMA
    /// pacer (`VICTORY_PRESENT_PACE`, default on: `(16_000, 48_000)`).
    fn pre_present_pace_bounds_us() -> Option<(u64, u64)> {
        None
    }
    /// Percentage of the EMA frame interval used as the Pre-`Job::Present`
    /// pacing floor (`VICTORY_PRESENT_PACE_RATIO_PCT`, default `97`, clamped
    /// `50..=98` so `1.00` ratcheting is structurally impossible).
    fn pre_present_pace_ratio_pct() -> u64 {
        97
    }
    /// Whether at least one GPU flight is currently in flight, gating the
    /// Pre-`Job::Present` pacer so the GPU is never starved.
    fn present_gpu_busy() -> bool {
        false
    }
}

/// Updates the exponential moving average frame interval (`alpha = 0.10`,
/// clamped to `[4_000, 120_000]` us so loading pauses never poison the EMA).
fn update_present_ema_us(ema_us: u64, dt_us: u64) -> u64 {
    let clamped = dt_us.clamp(4_000, 120_000);
    if ema_us == 0 {
        clamped
    } else {
        (ema_us * 9 + clamped) / 10
    }
}

/// Computes the Pre-`Job::Present` adaptive pacing floor (`ratio_pct`% of EMA,
/// clamped to `[min_us, max_us]`, default `96%` in `[16_000, 48_000]` us).
fn present_pace_floor_us(ema_us: u64, min_us: u64, max_us: u64, ratio_pct: u64) -> u64 {
    if ema_us == 0 || max_us == 0 {
        return 0;
    }
    ((ema_us * ratio_pct) / 100).clamp(min_us, max_us)
}

struct Entry<W> {
    number: u64,
    queue: usize,
    what: W,
    /// [`Work::mark_now`] when it was put in the line.
    mark: u64,
}

struct State<W> {
    /// In the order of the title's calls, whatever queue they were made on.
    items: VecDeque<Entry<W>>,
    /// The number the next entry gets.
    next: u64,
    /// The queue whose entry is being done now (it is no longer in `items`;
    /// what that queue is given stays behind it all the same).
    running: Option<usize>,
    /// Times a look at the line was asked for, and the last of them that a
    /// whole look has followed.
    asked: u64,
    served: u64,
    /// Presents and submissions in the line or being done.
    presents: usize,
    runs: usize,
    /// Per queue, the highest [`Work::mark_later`] of the waits it went past:
    /// what is behind a wait may have been written only before the wait was
    /// met, not before it was put in the line.
    floors: Vec<(usize, u64)>,
    /// Since when a present has stood behind work whose parts are not known
    /// yet, with nothing going.
    stuck: Option<Instant>,
    /// Timestamp when the previous `Present` completed on `victory-submit`
    /// (for post-present anti-sawtooth damping).
    last_present: Option<Instant>,
    /// True after a `Present` completes until the first unfolded submission of
    /// the next frame begins, enabling the Early First-Wave Kick cap.
    fresh_frame: bool,
    /// Exponential moving average (`alpha = 0.10`) of inter-present intervals
    /// in microseconds, driving the Pre-`Job::Present` adaptive pacer.
    present_ema_us: u64,
}

impl<W> State<W> {
    fn floor(&self, queue: usize) -> u64 {
        self.floors.iter().find(|f| f.0 == queue).map_or(0, |f| f.1)
    }

    fn raise(&mut self, queue: usize, mark: u64) {
        match self.floors.iter_mut().find(|f| f.0 == queue) {
            Some(f) => f.1 = f.1.max(mark),
            None => self.floors.push((queue, mark)),
        }
    }
}

/// See the module's text.
pub(super) struct Lane<W: Work> {
    state: Mutex<State<W>>,
    /// Something to look at.
    work: Condvar,
    /// Something was done, or a look at the line ended.
    moved: Condvar,
    /// [`fold_force`] for this line.
    fold_force: OnceLock<Option<Duration>>,
}

/// `VICTORY_FOLD_FORCE_MS=n`: a present that has stood n ms behind work
/// whose parts are not known yet goes on without it, as one goes past a
/// wait nobody meets. Off by default. A list thread held long (a driver
/// creating pipelines on a cold library takes 20 to 49 s) holds every
/// present behind it, and the title's watchdog writes to 0 once no frame
/// was shown for 30 s. A present that goes this way shows the image as the
/// card has it: the frame without the draws of what it went past.
fn fold_force() -> Option<Duration> {
    let ms: u64 = std::env::var("VICTORY_FOLD_FORCE_MS").ok()?.trim().parse().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

impl<W: Work> Lane<W> {
    pub(super) const fn new() -> Self {
        Lane {
            state: Mutex::new(State {
                items: VecDeque::new(),
                next: 0,
                running: None,
                asked: 0,
                served: 0,
                presents: 0,
                runs: 0,
                floors: Vec::new(),
                stuck: None,
                last_present: None,
                fresh_frame: false,
                present_ema_us: 0,
            }),
            work: Condvar::new(),
            moved: Condvar::new(),
            fold_force: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<W>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(state: &mut State<W>, queue: usize, what: W, mark: u64) {
        state.presents += usize::from(what.shows());
        state.runs += usize::from(what.runs());
        let number = state.next;
        state.next += 1;
        state.items.push_back(Entry { number, queue, what, mark });
    }

    /// Adds to the end of the line, and has it looked at.
    pub(super) fn push(&self, queue: usize, what: impl IntoIterator<Item = W>) {
        let what: Vec<W> = what.into_iter().collect();
        let mark = if what.iter().any(W::runs) { W::mark_now() } else { 0 };
        let mut state = self.lock();
        for what in what {
            Self::put(&mut state, queue, what, mark);
        }
        state.asked += 1;
        drop(state);
        self.work.notify_one();
    }

    /// Adds `what` if `queue` has anything in the line or being done (or
    /// `always`); else does `now`, with nothing of the queue's able to come
    /// in between.
    pub(super) fn push_behind(&self, queue: usize, always: bool, what: W, now: impl FnOnce()) {
        let mut state = self.lock();
        if always || state.running == Some(queue) || state.items.iter().any(|e| e.queue == queue) {
            Self::put(&mut state, queue, what, 0);
        } else {
            now();
        }
        state.asked += 1;
        drop(state);
        self.work.notify_one();
    }

    /// Has the line looked at: something an entry stands at may have moved.
    pub(super) fn wake(&self) {
        let mut state = self.lock();
        if state.items.is_empty() {
            return;
        }
        state.asked += 1;
        drop(state);
        self.work.notify_one();
    }

    /// Waits until everything in the line that is free to run has been done
    /// (what comes in after this call may not be).
    pub(super) fn drain(&self) {
        let folded: Vec<W::Ask> =
            self.lock().items.iter().filter(|e| e.what.folded()).filter_map(|e| e.what.ask()).collect();
        folded.iter().for_each(W::settle);
        let mut state = self.lock();
        if state.items.is_empty() && state.running.is_none() {
            return;
        }
        state.asked += 1;
        let ticket = state.asked;
        self.work.notify_one();
        crate::hang_watch::set_present(crate::hang_watch::PresentStage::WaitBehindDrain);
        while state.served < ticket {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        crate::hang_watch::set_present(crate::hang_watch::PresentStage::Idle);
    }

    /// Waits until at most `most` presents are in the line.
    pub(super) fn wait_presents(&self, most: usize) {
        let mut state = self.lock();
        while state.presents > most {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits until at most `most` submissions are in the line, or what is
    /// left of it stands at something.
    pub(super) fn wait_runs(&self, most: usize) {
        let mut state = self.lock();
        while state.runs > most && state.served < state.asked {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Looks at the line for as long as the process runs.
    fn serve(&self) -> ! {
        let mut last_reason = Reason::Unknown;
        loop {
            let prof = crate::watch::prof_refresh();
            let mut waited_empty = 0u64;
            let mut waited_reason = 0u64;
            let (asked, limit) = {
                crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::WaitQueue);
                let mut state = self.lock();
                while state.asked == state.served {
                    let t0 = prof.then(Instant::now);
                    if state.items.is_empty() {
                        state = self.work.wait(state).unwrap_or_else(|e| e.into_inner());
                        if let Some(t0) = t0 {
                            waited_empty += t0.elapsed().as_micros() as u64;
                        }
                    } else {
                        // It stands at something the CPU may write without
                        // a call of ours.
                        let (back, out) =
                            self.work.wait_timeout(state, Duration::from_millis(1)).unwrap_or_else(|e| e.into_inner());
                        state = back;
                        if let Some(t0) = t0 {
                            waited_reason += t0.elapsed().as_micros() as u64;
                        }
                        if out.timed_out() {
                            break;
                        }
                    }
                }
                (state.asked, state.next)
            };
            crate::hang_watch::set_submit(crate::hang_watch::SubmitStage::Idle);
            if waited_empty > 0 {
                IDLE_WAIT[0].fetch_add(waited_empty, Relaxed);
                TRACE_ACC[3].fetch_add(waited_empty, Relaxed);
            }
            if waited_reason > 0 {
                let idx = match last_reason {
                    Reason::Recording => 1,
                    Reason::Fence => 2,
                    Reason::Value => 3,
                    Reason::Unknown => 4,
                };
                IDLE_WAIT[idx].fetch_add(waited_reason, Relaxed);
                TRACE_ACC[if idx == 1 { 4 } else { 5 }].fetch_add(waited_reason, Relaxed);
            }
            last_reason = self.look(limit);
            let mut state = self.lock();
            state.served = state.served.max(asked);
            drop(state);
            self.moved.notify_all();
        }
    }

    /// Does what is free to run of the entries before number `limit`.
    fn look(&self, limit: u64) -> Reason {
        loop {
            if let Err(blocked) = self.step(limit) { return blocked; }
        }
    }

    /// Unfolds a folded `entry` *outside* the lane lock, then splices its parts
    /// back into `state` at `at` (behind everything with smaller `number` and
    /// before everything with larger `number`).
    fn unfold_outside(entry: Entry<W>) -> (u64, usize, usize, u64, Vec<W>) {
        let began = Instant::now();
        let (number, queue, runs, mark) = (entry.number, entry.queue, usize::from(entry.what.runs()), entry.mark);
        let parts = entry.what.unfold();
        let elapsed_us = began.elapsed().as_micros() as u64;
        STATS[UNFOLDING].fetch_add(elapsed_us, Relaxed);
        if crate::watch::prof_refresh() {
            TRACE_ACC[1].fetch_add(elapsed_us, Relaxed);
        }
        (number, queue, runs, mark, parts)
    }

    fn insert_unfolded(state: &mut State<W>, at: usize, (number, queue, runs, mark, parts): (u64, usize, usize, u64, Vec<W>)) {
        state.runs -= runs;
        state.runs += parts.iter().filter(|p| p.runs()).count();
        for (i, what) in parts.into_iter().enumerate() {
            state.items.insert(at + i, Entry { number, queue, what, mark });
        }
    }

    /// The number of the oldest present before `limit`, once it has stood
    /// [`fold_force`] behind work whose parts are not known yet.
    fn past_folded(&self, limit: u64) -> Option<u64> {
        let most = (*self.fold_force.get_or_init(fold_force))?;
        let mut state = self.lock();
        let present = state.items.iter().find(|e| e.number < limit && e.what.shows())?.number;
        let since = *state.stuck.get_or_insert_with(Instant::now);
        if since.elapsed() < most {
            return None;
        }
        tracing::warn!(
            ms = since.elapsed().as_millis() as u64,
            "a present went past work whose parts are not known yet: the frame is shown without its draws"
        );
        Some(present)
    }

    /// Does one entry: the oldest that is the first of its queue and free to
    /// run. Whether there was one. Only one thread calls this.
    fn step(&self, limit: u64) -> Result<(), Reason> {
        // Each queue's first entry up through the earliest pending Present,
        // oldest first.
        let mut heads: Vec<(u64, usize, Option<W::Ask>, bool)> = Vec::new();
        // Whether one of them stands for others not known yet.
        let mut folded = false;
        // Frame-epoch barrier (ported from VIctory-Nvidia-Linux 6b440b8): once
        // a Present is queued at `present_at`, do not dispatch or coalesce
        // later-frame entries (`e.number > present_at`) on other queues ahead
        // of it. Skipping over a Present while its frame's last list finishes
        // translating causes a Period-2 sawtooth (~1.6f / ~0.4f split, 100 ms+
        // alternating-second spikes).
        let mut present_at: Option<u64> = None;
        {
            let state = self.lock();
            for e in state.items.iter().take_while(|e| e.number < limit) {
                if let Some(p) = present_at
                    && e.number > p
                {
                    break;
                }
                if present_at.is_none() && e.what.shows() {
                    present_at = Some(e.number);
                }
                if !heads.iter().any(|h| h.1 == e.queue) {
                    heads.push((e.number, e.queue, e.what.ask(), e.what.shows()));
                    folded |= e.what.folded();
                }
            }
        }
        let Some(&(first, ..)) = heads.first() else {
            return Err(Reason::Unknown);
        };
        let ready = heads.iter().find(|(number, _, ask, shows)| match ask {
            Some(ask) => W::met(ask),
            // A present comes behind everything given before it.
            None => !shows || *number == first,
        });
        let (number, forced) = match ready {
            Some(head) => (head.0, false),
            None => {
                // Nothing before `present_at` is free to run. While any
                // current-frame folded list is still translating, wait for it
                // rather than jumping ahead to Frame N+1 or forcing waits
                // (unless `VICTORY_FOLD_FORCE_MS` expired).
                let blocked = || {
                    #[cfg(feature = "diagnostics")]
                    let tracing = crate::timeline::on();
                    #[cfg(not(feature = "diagnostics"))]
                    let tracing = false;
                    if cfg!(test) || tracing || crate::watch::prof_refresh() {
                        Reason::heads(heads.iter().map(|h| h.2.as_ref().map_or(Reason::Unknown, W::reason)))
                    } else {
                        Reason::Unknown
                    }
                };
                if folded {
                    let t_help = crate::watch::prof_refresh().then(Instant::now);
                    if heads.iter().filter_map(|h| h.2.as_ref()).any(W::help_blocked) {
                        if let Some(t) = t_help {
                            TRACE_ACC[2].fetch_add(t.elapsed().as_micros() as u64, Relaxed);
                        }
                        return Ok(());
                    }
                    let Some(present) = self.past_folded(limit) else {
                        return Err(blocked());
                    };
                    (present, true)
                } else {
                    let Some(p) = present_at else {
                        return Err(blocked());
                    };
                    // Frame N has no translating lists and is blocked on an
                    // unmet Wait/Value. Before forcing `first`, check other
                    // queues past `present_at` in case a sibling thread queued
                    // the matching cross-queue Signal after Present(N).
                    let mut after_heads: Vec<(u64, usize, Option<W::Ask>, bool)> = Vec::new();
                    let mut after_folded = false;
                    {
                        let state = self.lock();
                        for e in state.items.iter().take_while(|e| e.number < limit) {
                            if e.number <= p {
                                continue;
                            }
                            if !heads.iter().any(|h| h.1 == e.queue) && !after_heads.iter().any(|h| h.1 == e.queue) {
                                after_heads.push((e.number, e.queue, e.what.ask(), e.what.shows()));
                                after_folded |= e.what.folded();
                            }
                        }
                    }
                    if let Some(&(n, ..)) = after_heads.iter().find(|(_, _, ask, shows)| match ask {
                        Some(ask) => W::met(ask),
                        None => !shows,
                    }) {
                        (n, false)
                    } else if after_folded {
                        return Err(blocked());
                    } else {
                        (first, true)
                    }
                }
            }
        };
        let (mut entry, join_limit, first_wave) = {
            let mut state = self.lock();
            let Some(at) = state.items.iter().position(|e| e.number == number) else {
                return Err(Reason::Unknown);
            };
            let Some(entry) = state.items.remove(at) else {
                return Err(Reason::Unknown);
            };
            // Cap `take_along` strictly before the first pending Present after
            // `entry.number` so a queue never coalesces next-frame work into an
            // earlier frame.
            let join_limit = state
                .items
                .iter()
                .take_while(|e| e.number < limit)
                .find(|e| e.number > entry.number && e.what.shows())
                .map_or(limit, |e| e.number);
            let first_wave = if entry.what.runs() && !entry.what.folded() && state.fresh_frame {
                state.fresh_frame = false;
                true
            } else {
                false
            };
            state.stuck = None;
            state.running = Some(entry.queue);
            (entry, join_limit, first_wave)
        };
        let (shows, mut runs) = (entry.what.shows(), usize::from(entry.what.runs()));
        // The highest mark of what it is made of (`crate::heap_marks`).
        let mut mark = entry.mark;
        if entry.what.ask().is_some() && !entry.what.folded() && entry.what.raises() {
            // A wait that goes: what its queue has behind it was written
            // before it was met, which is now at the latest.
            let later = W::mark_later();
            self.lock().raise(entry.queue, later);
        }
        if entry.what.folded() {
            // Unfold outside `Lane.state` lock so title submit/signal/present
            // threads never stall behind `list::detach` (`state.running` stays
            // `Some(entry.queue)` so `push_behind`/`drain` preserve queue order).
            let unfolded = Self::unfold_outside(entry);
            let mut state = self.lock();
            state.running = None;
            let at = state.items.iter().position(|e| e.number > unfolded.0).unwrap_or(state.items.len());
            Self::insert_unfolded(&mut state, at, unfolded);
            drop(state);
            self.moved.notify_all();
            return Ok(());
        }
        // What follows it in its queue, strictly before any pending Present so
        // another queue never coalesces next-frame work into an earlier frame.
        let first_wave_cap = if first_wave { W::first_wave_cap() } else { None };
        while runs > 0 && !forced {
            if let Some((max_parts, max_lists)) = first_wave_cap
                && (runs >= max_parts || (max_lists > 0 && entry.what.list_count() >= max_lists))
            {
                crate::host::JOIN_STOP[5].fetch_add(1, Relaxed);
                break;
            }
            let next = {
                let mut state = self.lock();
                let at = state.items.iter().position(|e| e.queue == entry.queue && e.number < join_limit);
                at.and_then(|at| Some((at, state.items.remove(at)?)))
            };
            let Some((at, next)) = next else {
                crate::host::JOIN_STOP[0].fetch_add(1, Relaxed);
                break;
            };
            // (Back where it was: parts of one submission share a number.)
            if next.what.folded() {
                let mut free = next.what.ask().is_none_or(|ask| W::met(&ask));
                if !free
                    && runs < 12
                    && W::gpu_has_backlog()
                    && let Some(ask) = next.what.ask()
                {
                    let budget_us = W::coalesce_folded_us();
                    if budget_us > 0 {
                        let deadline = Instant::now() + Duration::from_micros(budget_us);
                        let mut state = self.lock();
                        while !W::met(&ask) {
                            let now = Instant::now();
                            if now >= deadline {
                                break;
                            }
                            let (back, out) = self
                                .work
                                .wait_timeout(state, deadline.saturating_duration_since(now))
                                .unwrap_or_else(|e| e.into_inner());
                            state = back;
                            if out.timed_out() {
                                break;
                            }
                        }
                        free = W::met(&ask);
                    }
                }
                if free {
                    let unfolded = Self::unfold_outside(next);
                    let mut state = self.lock();
                    let insert_at = state.items.iter().position(|e| e.number > unfolded.0).unwrap_or(state.items.len());
                    Self::insert_unfolded(&mut state, insert_at, unfolded);
                    continue;
                }
                self.lock().items.insert(at, next);
                crate::host::JOIN_STOP[1].fetch_add(1, Relaxed);
                break;
            }
            let Entry { number, queue, what, mark: theirs } = next;
            let waits = what.ask().is_some() && what.raises();
            let stop_after = {
                let state = self.lock();
                state.items.iter().any(|e| e.queue != entry.queue && what.wakes_other(&e.what))
            };
            match entry.what.take_along(what) {
                Ok(run) => {
                    runs += usize::from(run);
                    mark = mark.max(theirs);
                    if waits {
                        let later = W::mark_later();
                        self.lock().raise(queue, later);
                    }
                    if stop_after {
                        break;
                    }
                }
                Err(what) => {
                    self.lock().items.insert(at, Entry { number, queue, what, mark: theirs });
                    break;
                }
            }
        }
        if runs > 0 {
            let floor = self.lock().floor(entry.queue);
            entry.what.marked(mark.max(floor));
        }
        // Pre-`Job::Present` adaptive EMA pacer (`VICTORY_PRESENT_PACE`): runs
        // AFTER all pre-present command lists of this frame have already been
        // submitted to `victory-send`/GPU, and strictly ONLY while at least one
        // GPU flight is in flight (`present_gpu_busy()`), smoothing 9ms/63ms
        // twin-present sawtooths with 0% GPU starvation.
        if shows
            && let Some((min_us, max_us)) = W::pre_present_pace_bounds_us()
            && W::present_gpu_busy()
        {
            let (prev, ema_us) = {
                let state = self.lock();
                (state.last_present, state.present_ema_us)
            };
            if let Some(prev) = prev {
                let floor_us = present_pace_floor_us(ema_us, min_us, max_us, W::pre_present_pace_ratio_pct());
                if floor_us > 0 {
                    let deadline = prev + Duration::from_micros(floor_us);
                    while W::present_gpu_busy() {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let rem = deadline.saturating_duration_since(now);
                        if rem > Duration::from_micros(1_200) {
                            std::thread::sleep(Duration::from_micros(400));
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                }
            }
        }
        entry.what.go(forced);
        {
            let mut state = self.lock();
            state.running = None;
            state.presents -= usize::from(shows);
            state.runs -= runs;
            if shows {
                state.fresh_frame = true;
                let now = Instant::now();
                let prev = state.last_present.replace(now);
                if let Some(prev) = prev {
                    let dt_us = now.saturating_duration_since(prev).as_micros() as u64;
                    state.present_ema_us = update_present_ema_us(state.present_ema_us, dt_us);
                }
                let floor_us = if W::pre_present_pace_bounds_us().is_some()
                    || crate::host::send_present_pace_on()
                    || crate::frame::pacing_owns_cap()
                {
                    0
                } else {
                    W::post_present_floor_us()
                };
                if floor_us > 0
                    && let Some(prev) = prev
                    && state.presents == 0
                    && state.runs < 18
                    && W::gpu_has_backlog()
                {
                    let floor = Duration::from_micros(floor_us);
                    let elapsed = now.saturating_duration_since(prev);
                    if elapsed < floor {
                        let deadline = prev + floor;
                        self.moved.notify_all();
                        while state.presents == 0 && state.runs < 18 {
                            let cur = Instant::now();
                            if cur >= deadline {
                                break;
                            }
                            let (back, out) = self
                                .work
                                .wait_timeout(state, deadline.saturating_duration_since(cur))
                                .unwrap_or_else(|e| e.into_inner());
                            state = back;
                            if out.timed_out() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        self.moved.notify_all();
        Ok(())
    }
}

type Recordings = std::sync::Arc<[std::sync::Arc<crate::list::thin::Recording>]>;

/// What the title's queues put in the line.
enum Job {
    /// The queue waits for the fence to reach the value. The line holds a
    /// reference to the fence (the title may release it meanwhile), and drops
    /// it when the wait is passed or the job is thrown away.
    Wait(crate::fence::FenceRef, u64, bool),
    /// A part of a submission waits for a memory value.
    Value(crate::list::ValueWait),
    /// A submission, or a part of one: the lists' host sides and the order
    /// they run in.
    Run(usize, Vec<crate::list::Detached>, Vec<usize>),
    /// A submission whose lists are being translated ([`crate::list::thin`]):
    /// the parts of it are known when they are.
    Lists(usize, Recordings),
    /// Parts taken along with a submission ([`crate::host::joins`]): where they
    /// begin in the order, and the signals given behind them.
    Joined(usize, Vec<crate::list::Detached>, Vec<usize>, Vec<usize>, Vec<(crate::fence::FenceRef, u64)>),
    /// A signal of the queue's (the fence is held, as for a wait).
    Signal(crate::fence::FenceRef, u64),
    /// A frame is shown: the base texture (and optional overlay plane) and the states their lists leave them in.
    Present(
        Option<(std::sync::Arc<crate::resource::HostTexture>, u32)>,
        Option<(std::sync::Arc<crate::resource::HostTexture>, u32)>,
        super::Shown,
        Option<Instant>,
    ),
}

// SAFETY: D3D12 objects are free-threaded; a job is touched by whoever put it
// in the line and then, once it is taken out, by our thread alone (the flights
// it becomes are handed to other threads the same way).
unsafe impl Send for Job {}

enum Ask {
    Wait(crate::fence::FenceRef, u64),
    Value(crate::list::ValueWait),
    Lists(Recordings),
}

impl Work for Job {
    type Ask = Ask;

    fn ask(&self) -> Option<Ask> {
        match self {
            Job::Wait(fence, value, _) => Some(Ask::Wait(fence.clone(), *value)),
            Job::Value(wait) => Some(Ask::Value(*wait)),
            Job::Lists(_, lists) => Some(Ask::Lists(lists.clone())),
            _ => None,
        }
    }

    fn folded(&self) -> bool {
        matches!(self, Job::Lists(..))
    }

    fn unfold(self) -> Vec<Self> {
        let Job::Lists(queue, recordings) = self else {
            return vec![self];
        };
        let lists: Vec<This> = recordings.iter().map(|r| r.back()).collect();
        let jobs = jobs_of(queue as This, &lists);
        for r in recordings.iter() {
            r.return_back();
        }
        // It stood for one submission not begun.
        let runs = jobs.iter().filter(|j| j.runs()).count() as u64;
        QUEUED.fetch_add(runs, Relaxed);
        QUEUED.fetch_sub(1, Relaxed);
        STATS[RUNS].fetch_add(runs, Relaxed);
        jobs
    }

    fn settle(ask: &Ask) {
        if let Ask::Lists(recordings) = ask {
            recordings.iter().for_each(|r| r.wait());
        }
    }

    fn help_blocked(ask: &Ask) -> bool {
        match ask {
            Ask::Lists(recordings) => crate::list::thin::help_translate_one(recordings),
            _ => false,
        }
    }

    fn coalesce_folded_us() -> u64 {
        static US: OnceLock<u64> = OnceLock::new();
        *US.get_or_init(|| number("VICTORY_COALESCE_FOLDED_US").map_or(800, |v| v as u64))
    }

    fn post_present_floor_us() -> u64 {
        static US: OnceLock<u64> = OnceLock::new();
        *US.get_or_init(|| number("VICTORY_PACER_FLOOR_US").map_or(18_000, |v| v as u64))
    }

    fn gpu_has_backlog() -> bool {
        crate::host::flights_in_air() >= 2
    }

    fn first_wave_cap() -> Option<(usize, usize)> {
        static CAP: OnceLock<Option<(usize, usize)>> = OnceLock::new();
        *CAP.get_or_init(|| {
            let parts = number("VICTORY_FIRST_WAVE_PARTS").unwrap_or(6);
            if parts == 0 {
                return None;
            }
            let lists = number("VICTORY_FIRST_WAVE_LISTS").unwrap_or(32);
            Some((parts, lists))
        })
    }

    fn list_count(&self) -> usize {
        match self {
            Job::Run(_, _, order) | Job::Joined(_, _, order, _, _) => order.len(),
            _ => 0,
        }
    }

    fn pre_present_pace_bounds_us() -> Option<(u64, u64)> {
        if crate::frame::pacing_owns_cap() {
            return None;
        }
        static BOUNDS: OnceLock<Option<(u64, u64)>> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            // Wave 13 Rank #1: when `VICTORY_SEND_PRESENT_PACE` is ON (default),
            // pacing runs on `victory-send` right before `DXGI::Present` gated on
            // actual 3D GPU completion (`host.fence`), never sleeping `victory-submit`.
            if crate::host::send_present_pace_on() || !crate::toggled!("VICTORY_PRESENT_PACE") {
                return None;
            }
            let min_us = number("VICTORY_PRESENT_PACE_MIN_US").map_or(16_000, |v| v as u64);
            let max_us = number("VICTORY_PRESENT_PACE_MAX_US").map_or(48_000, |v| v as u64);
            (max_us > 0).then_some((min_us.min(max_us), max_us))
        })
    }

    fn pre_present_pace_ratio_pct() -> u64 {
        static RATIO: OnceLock<u64> = OnceLock::new();
        *RATIO.get_or_init(|| {
            number("VICTORY_PRESENT_PACE_RATIO_PCT")
                .map_or(97, |v| v as u64)
                .clamp(50, 98)
        })
    }

    fn present_gpu_busy() -> bool {
        crate::host::flights_in_air() >= 1
    }

    fn mark_now() -> u64 {
        if crate::heap_marks::on() { crate::descriptor::round_after_now() } else { 0 }
    }

    fn mark_later() -> u64 {
        // (Asked for now: the round runs while the line does what is before
        // the part behind the wait.)
        if crate::heap_marks::on() { crate::descriptor::round_after_now() } else { 0 }
    }

    fn raises(&self) -> bool {
        // (Without the switch no mark is taken: the memory is not read.)
        if !crate::heap_marks::on() {
            return true;
        }
        match self {
            Job::Value(wait) => wait.met(),
            _ => true,
        }
    }

    fn marked(&mut self, mark: u64) {
        crate::heap_marks::set_mark(mark);
    }

    fn reason(ask: &Ask) -> Reason {
        match ask {
            Ask::Lists(recordings) => {
                #[cfg(feature = "diagnostics")]
                if crate::timeline::on() {
                    for r in recordings.iter().filter(|r| !r.done()) {
                        crate::timeline::point("lane awaiting recording", std::sync::Arc::as_ptr(r) as u64);
                    }
                }
                let _ = recordings;
                Reason::Recording
            }
            Ask::Wait(..) => Reason::Fence,
            Ask::Value(..) => Reason::Value,
        }
    }

    fn met(ask: &Ask) -> bool {
        match ask {
            Ask::Wait(fence, value) => {
                crate::fence::completed(fence.as_this()) >= *value
                    || (crate::host::async_compute_enabled()
                        && crate::host::late_signal_queued(fence.as_this(), *value))
            }
            Ask::Value(wait) => super::value_met(wait),
            Ask::Lists(recordings) => recordings.iter().all(|r| r.done()),
        }
    }

    fn shows(&self) -> bool {
        matches!(self, Job::Present(..))
    }

    fn runs(&self) -> bool {
        matches!(self, Job::Run(..) | Job::Joined(..) | Job::Lists(..))
    }

    fn wakes_other(&self, other: &Self) -> bool {
        if !crate::host::async_compute_enabled() {
            return false;
        }
        matches!(
            (self, other),
            (Job::Signal(sf, sv), Job::Wait(wf, wv, _)) if sf.as_this() == wf.as_this() && *sv >= *wv
        )
    }

    fn take_along(&mut self, next: Job) -> Result<bool, Job> {
        let (most, most_lists) = crate::host::joins();
        if most < 2 {
            return Err(next);
        }
        // Nothing but waits and signals that a submission may follow.
        let (_queue, count, lists, signals) = match self {
            Job::Run(queue, lists, order) => (*queue, 1, (&*lists, &*order), &[][..]),
            Job::Joined(queue, lists, order, parts, signals) => (*queue, 1 + parts.len(), (&*lists, &*order), &signals[..]),
            _ => return Err(next),
        };
        let hosts = || lists.1.iter().map(|&i| lists.0[i].host());
        match &next {
            Job::Value(wait) => {
                let met = wait.met();
                let ahead = !met && crate::host::late_met_known(wait) == Some(true);
                if !met && !ahead && !hosts().any(|list| crate::host::will_meet(list, wait)) {
                    crate::host::JOIN_STOP[2].fetch_add(1, Relaxed);
                    return Err(next);
                }
            }
            Job::Wait(fence, value, _) => {
                let value = *value;
                if crate::fence::completed(fence.as_this()) < value
                    && !signals.iter().any(|(f, v)| f.as_this() == fence.as_this() && *v >= value)
                {
                    crate::host::JOIN_STOP[3].fetch_add(1, Relaxed);
                    return Err(next);
                }
            }
            Job::Signal(..) => {}
            Job::Run(_, more, order) => {
                let runs: Vec<&crate::host::HostList> = order.iter().map(|&i| more[i].host()).collect();
                if crate::host::async_compute_enabled() {
                    let self_compute = hosts().next().is_some_and(|h| h.is_compute);
                    let next_compute = runs.first().is_some_and(|h| h.is_compute);
                    if self_compute != next_compute {
                        return Err(next);
                    }
                }
                if count >= most || lists.1.len() + runs.len() > most_lists {
                    crate::host::JOIN_STOP[5].fetch_add(1, Relaxed);
                    return Err(next);
                }
                if !crate::host::joinable(hosts(), &runs) {
                    return Err(next);
                }
            }
            Job::Joined(..) | Job::Present(..) | Job::Lists(..) => {
                crate::host::JOIN_STOP[4].fetch_add(1, Relaxed);
                return Err(next);
            }
        }
        let taken = std::mem::replace(self, Job::Wait(crate::fence::FenceRef::none(), 0, false));
        let (queue, mut lists, mut order, mut parts, mut signals) = match taken {
            Job::Run(queue, lists, order) => (queue, lists, order, Vec::new(), Vec::new()),
            Job::Joined(queue, lists, order, parts, signals) => (queue, lists, order, parts, signals),
            other => {
                *self = other;
                return Err(next);
            }
        };
        let run = matches!(next, Job::Run(..));
        match next {
            Job::Run(_, more, then) => {
                parts.push(order.len());
                order.extend(then.into_iter().map(|i| i + lists.len()));
                lists.extend(more);
                STATS[JOINED].fetch_add(1, Relaxed);
            }
            Job::Signal(fence, value) => signals.push((fence, value)),
            _ => {}
        }
        *self = Job::Joined(queue, lists, order, parts, signals);
        Ok(run)
    }

    fn go(self, forced: bool) {
        let began = Instant::now();
        let operation = match self {
            Job::Run(..) => "the line: a submission",
            Job::Joined(..) => "the line: submissions joined",
            Job::Present(..) => "the line: a present",
            Job::Signal(..) => "the line: a signal",
            _ => "the line: a wait that is met",
        };
        let _doing = crate::timeline::span(operation);
        if forced {
            STATS[FORCED].fetch_add(1, Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Forced, 1);
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a queue still stood at a wait at a present: it was not met"));
        }
        match self {
            // (A folded one is unfolded, never done.)
            Job::Lists(..) | Job::Value(..) => {}
            Job::Wait(fence, value, waiting_is_compute) => {
                if !waiting_is_compute
                    && crate::host::async_compute_enabled()
                    && crate::fence::completed(fence.as_this()) < value
                {
                    crate::host::note_cross_queue_wait(fence.as_this(), value);
                }
            }
            Job::Run(_queue, lists, order) => {
                #[cfg(feature = "diagnostics")]
                crate::capture::op(_queue, || format!("RUN submission of {} lists (its thread's)", order.len()));
                match crate::host::host() {
                    Some(host) => host.execute_late(lists, order),
                    None => drop(lists),
                }
                QUEUED.fetch_sub(1, Relaxed);
                if crate::watch::prof_refresh() {
                    TRACE_ACC[6].fetch_add(1, Relaxed);
                }
            }
            Job::Joined(_queue, lists, order, parts, signals) => {
                #[cfg(feature = "diagnostics")]
                crate::capture::op(_queue, || {
                    format!("RUN {} parts of submissions in one, {} lists (its thread's)", 1 + parts.len(), order.len())
                });
                match crate::host::host() {
                    Some(host) => host.execute_parts(lists, order, &parts),
                    None => drop(lists),
                }
                // (A part that had no list is one all the same.)
                QUEUED.fetch_sub(1 + parts.len() as u64, Relaxed);
                if crate::watch::prof_refresh() {
                    TRACE_ACC[6].fetch_add(1 + parts.len() as u64, Relaxed);
                }
                for (fence, value) in signals {
                    if !crate::host::late_signal(fence.as_this(), value) {
                        crate::fence::set(fence.as_this(), value);
                    }
                }
            }
            Job::Signal(fence, value) => {
                let t = crate::watch::prof_refresh().then(Instant::now);
                if !crate::host::late_signal(fence.as_this(), value) {
                    crate::fence::set(fence.as_this(), value);
                }
                if let Some(t) = t {
                    crate::host::JOB_GAP_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
                }
            }
            Job::Present(texture, overlay, shown, title_at) => {
                let prof = crate::watch::prof_refresh();
                let t = prof.then(Instant::now);
                let trace_snap = t.map(|t_lane| {
                    let busy = TRACE_ACC[0].swap(0, Relaxed);
                    let unfold = TRACE_ACC[1].swap(0, Relaxed);
                    let help = TRACE_ACC[2].swap(0, Relaxed);
                    let w_emp = TRACE_ACC[3].swap(0, Relaxed);
                    let w_rec = TRACE_ACC[4].swap(0, Relaxed);
                    let w_oth = TRACE_ACC[5].swap(0, Relaxed);
                    let subs = TRACE_ACC[6].swap(0, Relaxed);
                    let mut st = TRACE_LAST.lock().unwrap_or_else(|e| e.into_inner());
                    let title_dt = title_at
                        .and_then(|ta| st.0.replace(ta).map(|prev| ta.saturating_duration_since(prev).as_micros() as u64))
                        .unwrap_or(0);
                    let lane_dt = st.1.replace(t_lane).map_or(0, |prev| t_lane.saturating_duration_since(prev).as_micros() as u64);
                    let lane_lat = title_at.map_or(0, |ta| t_lane.saturating_duration_since(ta).as_micros() as u64);
                    (t_lane, title_dt, lane_dt, lane_lat, busy, unfold, help, w_emp, w_rec, w_oth, subs, QUEUED.load(Relaxed))
                });
                if let Some((texture, state)) = texture {
                    // SAFETY: live texture resource.
                    let desc = unsafe { texture.texture.GetDesc() };
                    let placement_whole = shown.placement[0].is_whole(desc.Width, desc.Height);
                    let can_async = crate::host::async_present_enabled_for(
                        &texture.texture,
                        overlay.is_some(),
                        placement_whole,
                        shown.frame,
                    );
                    // Capture texture states synchronously on `victory-submit` before
                    // handing off to `victory-send` so Frame N+1 preparing cannot race
                    // against `texture.state` reads for Frame N's present copy.
                    let state = if state == u32::MAX { texture.state.load(Relaxed) } else { state };
                    let overlay = overlay.map(|(ov, ov_state)| {
                        let st = if ov_state == u32::MAX { ov.state.load(Relaxed) } else { ov_state };
                        (ov, st)
                    });
                    // For async DLSS-G Present (`VICTORY_ASYNC_PRESENT_FG=1`), snapshot
                    // ownership-bearing FG inputs (`Source::Host` + states + camera +
                    // reserved hudless slot + `wanted` + `video`) strictly here on
                    // `victory-submit` before publishing onto `victory-send` (`P0-A6`).
                    let fg_inputs = if can_async && crate::streamline::dlss_fg_active() {
                        crate::streamline::capture_present_inputs(
                            &texture.texture,
                            overlay.is_some(),
                            shown.video,
                        )
                    } else {
                        crate::streamline::PresentInputMode::SynchronousLookup
                    };
                    let opts = crate::host::PresentOptions {
                        async_published: can_async,
                        fg_inputs,
                    };
                    let run_present = move || {
                        let t_s0 = trace_snap.map(|_| Instant::now());
                        let over = overlay.as_ref().map(|(ov, st)| (&ov.texture, *st));
                        super::show_planes_with(&texture.texture, state, over, shown, opts);
                        QUEUED.fetch_sub(1, Relaxed);
                        if let (
                            Some((t_lane, title_dt, lane_dt, lane_lat, busy, unfold, help, w_emp, w_rec, w_oth, subs, q_at)),
                            Some(t_s0),
                        ) = (trace_snap, t_s0)
                        {
                            let t_s1 = Instant::now();
                            let send_dt = {
                                let mut last = TRACE_SEND_LAST.lock().unwrap_or_else(|e| e.into_inner());
                                last.replace(t_s1).map_or(0, |p| t_s1.saturating_duration_since(p).as_micros() as u64)
                            };
                            let send_q = t_s0.saturating_duration_since(t_lane).as_micros() as u64;
                            let pres_ms = t_s1.saturating_duration_since(t_s0).as_micros() as u64;
                            let dxgi_us = crate::host::LAST_DXGI_PRESENT_US.load(Relaxed);
                            tracing::info!(
                                "p2_trace f={} dt={:.1} title_dt={:.1} lane_dt={:.1} lat={:.1} busy={:.1} unf={:.1} help={:.1} w_emp={:.1} w_rec={:.1} w_oth={:.1} sq={:.1} pres={:.1} dxgi={:.1} subs={} q={} async={}",
                                shown.frame,
                                send_dt as f64 / 1000.0,
                                title_dt as f64 / 1000.0,
                                lane_dt as f64 / 1000.0,
                                lane_lat as f64 / 1000.0,
                                busy as f64 / 1000.0,
                                unfold as f64 / 1000.0,
                                help as f64 / 1000.0,
                                w_emp as f64 / 1000.0,
                                w_rec as f64 / 1000.0,
                                w_oth as f64 / 1000.0,
                                send_q as f64 / 1000.0,
                                pres_ms as f64 / 1000.0,
                                dxgi_us as f64 / 1000.0,
                                subs,
                                q_at,
                                u8::from(can_async),
                            );
                        }
                    };
                    if can_async {
                        crate::host::publish_present(run_present);
                    } else {
                        // `P0-A2`: drain `victory-send` BEFORE synchronous Present
                        // acquires `self.presenter` to prevent ABBA deadlock.
                        crate::host::wait_published_sent();
                        run_present();
                    }
                } else {
                    QUEUED.fetch_sub(1, Relaxed);
                }
                if let Some(t) = t {
                    crate::host::JOB_GAP_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
                }
            }
        }
        // (The mark was this submission's alone.)
        crate::heap_marks::set_mark(0);
        let elapsed_us = began.elapsed().as_micros() as u64;
        STATS[BUSY].fetch_add(elapsed_us, Relaxed);
        if crate::watch::prof_refresh() {
            TRACE_ACC[0].fetch_add(elapsed_us, Relaxed);
        }
        if elapsed_us >= 10_000 && crate::host::submission_timing() {
            tracing::info!(operation, elapsed_us, queued = QUEUED.load(Relaxed), forced, "slow submission worker job");
        }
    }
}

static LANE: Lane<Job> = Lane::new();

/// Submissions and presents in the line that have not been given to the host
/// yet.
static QUEUED: AtomicU64 = AtomicU64::new(0);

/// Since the last frame-rate line: submissions put in the line, presents, the
/// times they found things in it (the sum of their numbers) and the most; what
/// threads of the title waited, in microseconds, for room in the line, at a
/// present, and for a drain, and the drains; what our thread worked; waits
/// not met at a present; parts joined; what our thread spent taking the
/// lists of submissions whose translation was done out of the line.
static STATS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// Microseconds `victory-submit` spent asleep in `Lane::serve` when
/// `VICTORY_PROF_REFRESH=1`: `[0]` empty lane, `[1]` `Reason::Recording`,
/// `[2]` `Reason::Fence`, `[3]` `Reason::Value`, `[4]` `Reason::Unknown`.
static IDLE_WAIT: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Per-frame Period-2 trace accumulators (only populated under `VICTORY_PROF_REFRESH=1`):
/// `[0]` busy, `[1]` unfold, `[2]` help, `[3]` wait_empty, `[4]` wait_rec, `[5]` wait_other, `[6]` subs.
static TRACE_ACC: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static TRACE_LAST: Mutex<(Option<Instant>, Option<Instant>)> = Mutex::new((None, None));
static TRACE_SEND_LAST: Mutex<Option<Instant>> = Mutex::new(None);
const RUNS: usize = 0;
const PRESENTS: usize = 1;
const DEPTH: usize = 2;
const DEEPEST: usize = 3;
const ROOM: usize = 4;
const AT_PRESENT: usize = 5;
const DRAINING: usize = 6;
const DRAINS: usize = 7;
const BUSY: usize = 8;
const FORCED: usize = 9;
/// Parts prepared together with the one before them.
const JOINED: usize = 10;
/// Microseconds of [`Lane::unfold`] (the lists detached, new host lists
/// given to the title's lists), under the line's lock and not in [`BUSY`].
const UNFOLDING: usize = 11;

/// How many submissions may be in the line when a submit call returns
/// (`VICTORY_SUBMIT_DEPTH`; 64: about two frames of the title's).
fn runs_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| number("VICTORY_SUBMIT_DEPTH").unwrap_or(64).max(1))
}

/// How many presents may be in the line when a present call returns
/// (`VICTORY_SUBMIT_FRAMES`; 2 by default so the title overlaps recording the
/// next frame while the submit thread finishes the previous one; 1: the frame
/// before is sent, this one may not be; 0: both are).
fn frames_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| number("VICTORY_SUBMIT_FRAMES").unwrap_or(2))
}

fn number(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse().ok()
}

thread_local! {
    /// This is the thread that does what is in the line.
    static OURS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether submissions are prepared by a thread of ours
/// (`VICTORY_ASYNC_SUBMIT=1`; needs flights with the present sent ahead, as
/// the relay has them, and lists cut at their waits).
pub(super) fn on() -> bool {
    // Diagnostics: on and off while the title runs (`crate::ab`).
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_ASYNC_SUBMIT") {
        return on && started();
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        (std::env::var_os("VICTORY_ASYNC_SUBMIT").is_some_and(|v| v == "1") || crate::list::thin::wanted()) && started()
    })
}

/// The line is about to be left for the way without it: everything in it is
/// done first. (At a present, by the title's thread that submits.)
#[cfg(any(feature = "diagnostics", feature = "ab"))]
pub(super) fn leave() {
    LANE.wait_presents(0);
    LANE.drain();
    // `P0-A2`: also wait for `victory-send` to finish every published Present
    // before the title's thread resumes synchronous presenting.
    crate::host::wait_published_sent();
}

/// Starts the thread, once: whether there is one.
fn started() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !crate::host::late_free_present() {
            tracing::warn!("VICTORY_ASYNC_SUBMIT=1 needs the relay: submissions are prepared by the thread that makes them");
            return false;
        }
        let worker = || {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
            // SAFETY: this thread's own priority.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
            crate::cores::keep_submit_core("victory-submit");
            OURS.set(true);
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| LANE.serve()));
            let Err(payload) = ended;
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            // Nothing would ever be sent again, and the title's thread
            // would stand at its next present for good.
            crate::host::fail(format_args!(
                "the thread that prepares and sends submissions panicked: {msg}"
            ));
        };
        match std::thread::Builder::new().name("victory-submit".into()).spawn(worker) {
            Ok(_) => {
                tracing::info!(
                    frames = frames_most(),
                    runs = runs_most(),
                    "submissions are prepared and sent by a thread of ours, not by the thread that submits (VICTORY_ASYNC_SUBMIT=1)"
                );
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "no thread to prepare submissions: the threads that make them do");
                false
            }
        }
    })
}

/// Submissions in the line that the host has not begun
/// (`crate::host::retire` waits for them too).
pub(super) fn queued() -> u64 {
    QUEUED.load(Relaxed)
}

/// Something a queue may stand at moved.
pub(super) fn wake() {
    LANE.wake();
}

/// This thread does work the line waits for.
pub(super) fn no_drain_here() {
    OURS.set(true);
}

/// Before something that has to see the submissions made so far sent: they
/// are, as far as they are free to run. Not on our own thread, which is
/// inside one of them.
pub(super) fn drain() {
    if OURS.get() {
        return;
    }
    let began = Instant::now();
    LANE.drain();
    crate::host::wait_published_sent();
    STATS[DRAINING].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    STATS[DRAINS].fetch_add(1, Relaxed);
}

/// A submission of `lists` to queue `this`.
pub(super) fn submit(this: This, lists: &[This]) {
    let queue = this as usize;
    if crate::list::thin::on() {
        let recordings = crate::list::thin::submitted(lists);
        if recordings.is_empty() {
            return;
        }
        let before = QUEUED.fetch_add(1, Relaxed);
        STATS[DEPTH].fetch_add(before, Relaxed);
        STATS[DEEPEST].fetch_max(before + 1, Relaxed);
        LANE.push(queue, [Job::Lists(queue, recordings)]);
        room(before + 1);
        return;
    }
    let jobs = jobs_of(this, lists);
    let runs = jobs.iter().filter(|j| j.runs()).count() as u64;
    let before = QUEUED.fetch_add(runs, Relaxed);
    STATS[RUNS].fetch_add(runs, Relaxed);
    STATS[DEPTH].fetch_add(before, Relaxed);
    STATS[DEEPEST].fetch_max(before + runs, Relaxed);
    LANE.push(queue, jobs);
    room(before + runs);
}

/// Waits for room in the line, with `queued` submissions in it.
fn room(queued: u64) {
    if queued > runs_most() as u64 {
        let began = Instant::now();
        let _waiting = crate::timeline::span("a submission waits for room in the line");
        LANE.wait_runs(runs_most());
        STATS[ROOM].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    }
}

/// What a submission of `lists` is in the line.
fn jobs_of(this: This, lists: &[This]) -> Vec<Job> {
    let queue = this as usize;
    // In one piece up to the first list that waits for a memory value, as
    // `super::submit_cut` runs them; the rest part by part.
    let first = lists.iter().position(|&l| crate::list::cut_list(l)).unwrap_or(lists.len());
    #[cfg(feature = "diagnostics")]
    crate::capture::op(queue, || {
        let named: Vec<String> = lists
            .iter()
            .map(|&l| match crate::list::host_list(l) {
                Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                None => format!("title {l:?}"),
            })
            .collect();
        format!(
            "SUBMIT queue {queue:#x} lists {named:?} to the line (the first {first} in one piece)"
        )
    });
    let mut jobs: Vec<Job> = Vec::new();
    if first > 0 {
        let (taken, order) = crate::list::detach(&lists[..first]);
        jobs.push(Job::Run(queue, taken, order));
    }
    if first < lists.len() {
        for (waits, taken, order) in crate::list::detach_parts(&lists[first..]) {
            jobs.extend(waits.into_iter().map(Job::Value));
            jobs.push(Job::Run(queue, taken, order));
        }
    }
    jobs
}

/// A signal of queue `this`: behind what it has in the line; if that is
/// nothing, behind the flights in the air, or now.
pub(super) fn signal(this: This, fence: This, value: u64) {
    LANE.push_behind(this as usize, false, Job::Signal(crate::fence::FenceRef::retain(fence), value), || {
        if !crate::host::late_signal(fence, value) {
            crate::fence::set(fence, value);
        }
    });
}

/// Queue `this` waits for `fence`: nothing if it has nothing in the line and
/// the fence is there already.
pub(super) fn wait(this: This, fence: This, value: u64) {
    let always = crate::fence::completed(fence) < value;
    // SAFETY: `this` is one of our `super::Queue` objects.
    let waiting_is_compute = !this.is_null() && unsafe { (*this.cast::<super::Queue>()).kind == 2 };
    LANE.push_behind(
        this as usize,
        always,
        Job::Wait(crate::fence::FenceRef::retain(fence), value, waiting_is_compute),
        || {},
    );
}

/// A present on queue `this` of `texture`, in the state the lists recorded so
/// far leave it in.
pub(super) fn present(
    this: This,
    texture: Option<(std::sync::Arc<crate::resource::HostTexture>, u32)>,
    overlay: Option<(std::sync::Arc<crate::resource::HostTexture>, u32)>,
    shown: super::Shown,
) {
    QUEUED.fetch_add(1, Relaxed);
    STATS[PRESENTS].fetch_add(1, Relaxed);
    let title_at = crate::watch::prof_refresh().then(Instant::now);
    LANE.push(this as usize, [Job::Present(texture, overlay, shown, title_at)]);
    let began = Instant::now();
    let _waiting = crate::timeline::span("a present waits for the one before it to be sent");
    LANE.wait_presents(frames_most());
    STATS[AT_PRESENT].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
}

/// For the frame-rate line.
pub(super) fn line(frames: f64) {
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64).collect();
    let ms = |i: usize| s[i] / 1000.0 / frames;
    tracing::info!(
        "submissions prepared by a thread of ours, per frame (VICTORY_ASYNC_SUBMIT): {:.1} in {:.1} presents, {:.1} in the line \
         when one was added (at most {:.0}); that thread worked {:.1} ms, and {:.2} ms more taking translated lists out of the \
         line (under its lock); threads of the title waited {:.1} ms for room in the \
         line, {:.1} ms at presents, {:.1} ms in {:.1} drains; waits not met at a present {:.2}; {:.1} of the \
         submissions were prepared together with the one before them (VICTORY_JOIN_PARTS)",
        s[RUNS] / frames,
        s[PRESENTS] / frames,
        s[DEPTH] / s[RUNS].max(1.0),
        s[DEEPEST],
        ms(BUSY),
        ms(UNFOLDING),
        ms(ROOM),
        ms(AT_PRESENT),
        ms(DRAINING),
        s[DRAINS] / frames,
        s[FORCED] / frames,
        s[JOINED] / frames
    );
    if crate::watch::prof_refresh() {
        let js: [f64; 9] = std::array::from_fn(|i| crate::host::JOIN_STOP[i].swap(0, Relaxed) as f64 / frames);
        let iw: [f64; 5] = std::array::from_fn(|i| IDLE_WAIT[i].swap(0, Relaxed) as f64 / 1000.0 / frames);
        let [h_blk, h_ahd, h_us] = crate::list::thin::helped_stats_take();
        tracing::info!(
            "join_stop/f: empty={:.1} folded={:.1} val={:.1} fence={:.1} pres={:.1} cap={:.1} copy={:.1} run={:.1} blocked={:.1} | lane_wait/f: empty={:.2} rec={:.2} fence={:.2} val={:.2} other={:.2} ms | submit_help/f: blk={:.1} ahd={:.1} {:.2}ms",
            js[0], js[1], js[2], js[3], js[4], js[5], js[6], js[7], js[8],
            iw[0], iw[1], iw[2], iw[3], iw[4],
            h_blk as f64 / frames, h_ahd as f64 / frames, h_us as f64 / 1000.0 / frames,
        );
    }
}

#[cfg(test)]
#[path = "../../tests/unit/queue/behind.rs"]
mod tests;
