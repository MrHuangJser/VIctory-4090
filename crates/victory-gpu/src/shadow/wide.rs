//! Multi-threaded wide snapshot/compare workers (`victory-wide` / `victory-wide-sub`) and beside-guard helpers.

use super::*;

/// The unit shader writes are looked for and put back in.
pub(super) const PIECE: usize = 64 << 10;

/// Calls `f` with `[from, to)` cut at multiples of [`PIECE`].
pub(super) fn for_pieces_of(from: usize, to: usize, mut f: impl FnMut(usize, usize)) {
    let mut at = from;
    while at < to {
        let next = ((at / PIECE + 1) * PIECE).min(to);
        f(at, next);
        at = next;
    }
}

/// Copies `len` bytes, on several threads if they are many: a snapshot of
/// the world's big heap is 100-170 MB per submission, 2-4 GB a frame, and
/// one thread copies some 8 GB/s.
///
/// # Safety
/// Both ranges are valid for `len` bytes and do not overlap.
pub(super) unsafe fn copy_wide(src: *const u8, dst: *mut u8, len: usize) {
    const PER_THREAD: usize = 16 << 20;
    let threads = (len / PER_THREAD).clamp(1, 6);
    if threads == 1 {
        // SAFETY: the caller's.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
        return;
    }
    let (src, dst, each) = (src as usize, dst as usize, len.div_ceil(threads));
    std::thread::scope(|s| {
        for i in 0..threads {
            let at = (i * each).min(len);
            let n = each.min(len - at);
            s.spawn(move || {
                // SAFETY: a part of the caller's ranges.
                unsafe { std::ptr::copy_nonoverlapping((src + at) as *const u8, (dst + at) as *mut u8, n) };
            });
        }
    });
}

/// Whether the snapshots of a submission's shader-written ranges, and the
/// compare that finds what the shaders wrote, run on several threads
/// across ranges (`VICTORY_WIDE_BACK`; on by default, `0` turns it off).
///
/// Both ran range by range on the submitting thread, a range on several
/// threads only if it was 16 MiB or more. The ranges left on the CPU's side
/// since the big buffers went to the card are small and many: in run 86,
/// 7,024 declared ranges a frame, 375 MB of them compared after the card
/// ran in 563 pieces of work, none of 16 MiB: 51 ms a frame of snapshots
/// and 35 ms of comparing, one thread, bound by one core's memory speed.
///
/// With the switch a submission's snapshots are noted as it is prepared
/// and taken together when its refreshes are done, just before it goes to
/// the card ([`take_snapshots`]), and the compares of everything declared
/// run together after the card ([`find_all`]), both cut into pieces of
/// work of about 1 MiB for a few threads that are kept ([`wide`]). The
/// bytes taken and the bytes compared are the same ones: a range's bytes
/// cannot change between the moment it is declared and the end of the
/// preparing (a declared range is left alone by every refresh, the title's
/// own copies write title memory and not the copy, and the card runs the
/// lists only afterwards).
pub(crate) fn wide_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default; `VICTORY_WIDE_BACK=0` turns it off.
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_BACK").is_none_or(|v| v != "0"))
}

pub(super) type Job = Box<dyn FnOnce() + Send>;

#[derive(Clone, Copy)]
pub(super) struct ScopedWork(*const (dyn Fn(usize, usize) + Sync));

// SAFETY: `wide_each_scoped` keeps the borrowed closure alive until every
// helper has left `help_scoped` (`running == 0`) and `work` is `None`.
unsafe impl Send for ScopedWork {}

pub(super) struct ScopedTask {
    pub(super) work: ScopedWork,
    pub(super) len: usize,
    pub(super) grain: usize,
    pub(super) chunks: usize,
    pub(super) panicked: bool,
}

pub(super) struct WorkQueue {
    pub(super) jobs: std::collections::VecDeque<Job>,
    pub(super) scoped: Option<ScopedTask>,
    pub(super) scoped_waiting: bool,
}

/// Threads kept for [`wide`]: what they are to do, and the word that there
/// is something.
pub(super) struct Workers {
    pub(super) queue: Mutex<WorkQueue>,
    pub(super) more: std::sync::Condvar,
    pub(super) idle: std::sync::Condvar,
    /// How many queued `Job`s there are, for [`spin`].
    pub(super) there: std::sync::atomic::AtomicUsize,
    /// Unclaimed chunks of the active scoped task (> 0 while work remains).
    pub(super) scoped_rem: std::sync::atomic::AtomicIsize,
    /// Helpers currently executing the active scoped task.
    pub(super) scoped_running: AtomicUsize,
    /// How many [`Hot`] stand: while one does, an idle helper waits awake
    /// ([`passes_hot_us`]).
    pub(super) hot: AtomicUsize,
    /// [`now_us`] of the last job begun or ended, or of the last [`hot`].
    pub(super) busy_at: AtomicU64,
}

/// Microseconds since the first call (for [`Workers::busy_at`]).
pub(super) fn now_us() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

pub(super) static HOT_US: AtomicU64 = AtomicU64::new(u64::MAX);

/// `VICTORY_PASSES_HOT` (read here; microseconds, `0` by default: off, as
/// before): while a submission is prepared ([`hot`], from its start to its
/// end) the helpers are woken at its start, and an idle one waits awake for
/// the next pass instead of sleeping, up to this long after the last work
/// or the start, giving way to other threads of its core now and then
/// (`yield_now`). A pass then finds them awake, and the waking at the start
/// overlaps the submission's asking and planning. Only when work starts
/// changes, not what is done nor by whom it may be done.
///
/// Measured in the title with `1` (the helpers woken at each submission's
/// start, back asleep soon after; RTX 4090, Ryzen 9 7950X3D, DLSS Quality,
/// the walking route through the first boat mission at the 30 fps cap): the
/// longest frame walking went from 525 to 145 ms, 29.1 to 29.3 fps. Longer
/// values keep cores spinning: in `wide_tests::pass_overhead` 2000 (with the
/// submitting thread also waiting awake at the join) cut a pass's cost
/// beyond its work from 18 to 3 us on an idle machine, but with more
/// threads busy than cores (40 on 32) it grew from 28 to 119 us, the
/// spinning helpers taking the cores the submitting thread and the title
/// need.
pub(crate) fn passes_hot_us() -> u64 {
    let v = HOT_US.load(Ordering::Relaxed);
    if v != u64::MAX {
        return v;
    }
    let default_us = if cfg!(test) { 0 } else { 1 };
    let v = std::env::var("VICTORY_PASSES_HOT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default_us);
    HOT_US.store(v, Ordering::Relaxed);
    v
}

/// Tests and benchmarks: [`passes_hot_us`] (`None`: as the environment
/// says).
#[cfg(test)]
pub(crate) fn set_passes_hot(hot: Option<u64>) {
    HOT_US.store(hot.unwrap_or(u64::MAX), Ordering::Relaxed);
}

/// While held, the helpers of [`wide`] are kept awake ([`passes_hot_us`]).
pub(crate) struct Hot(bool);

/// Keeps the helpers awake for a while ([`passes_hot_us`]): taken where a
/// submission's preparing begins, dropped where it ends.
pub(crate) fn hot() -> Hot {
    if passes_hot_us() == 0 {
        return Hot(false);
    }
    let workers = workers();
    workers.busy_at.store(now_us(), Ordering::Relaxed);
    if workers.hot.fetch_add(1, Ordering::AcqRel) == 0 {
        // Woken now, they are awake when the first pass comes.
        let _queue = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
        workers.more.notify_all();
    }
    Hot(true)
}

impl Drop for Hot {
    fn drop(&mut self) {
        if self.0 {
            workers().hot.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// With [`hot`]: whether an idle helper is to stay awake.
pub(super) fn stay_awake(workers: &Workers) -> bool {
    let most = passes_hot_us();
    most != 0
        && workers.hot.load(Ordering::Acquire) > 0
        && now_us().saturating_sub(workers.busy_at.load(Ordering::Relaxed)) < most
}

/// Waits awake until `there` says so, `VICTORY_WIDE_SPIN` microseconds at
/// most (0, the default: not at all): asleep, a thread is woken in 50 us and
/// more, 95 times a frame.
pub(super) fn spin(there: impl Fn() -> bool) {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| std::env::var("VICTORY_WIDE_SPIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0));
    spin_for(most, there);
}

/// Waits awake until `there` says so, `most` microseconds at most (0: not at
/// all).
pub(crate) fn spin_for(most: u64, there: impl Fn() -> bool) {
    if most == 0 {
        return;
    }
    let began = std::time::Instant::now();
    while !there() && (began.elapsed().as_micros() as u64) < most {
        for _ in 0..16 {
            std::hint::spin_loop();
        }
    }
}

/// `VICTORY_WAIT_SPIN=<microseconds>` (0, the default: not at all): how long
/// the thread that spread work over helpers ([`wide`], `crate::land`'s
/// pools) waits awake for the last of it before it sleeps.
///
/// Why: that thread is the one a frame waits for (the submitting thread, 50
/// to 54 ms of a 57 ms frame in session 2026-11-28 00:45). It does its own
/// share, and then sleeps until a helper is done with its last piece, which
/// is microseconds away more often than not; woken, it is not running for 50
/// us and more (2 to 4 ms a frame of "woken, not running yet" on the frame's
/// chain, timeline of 2026-11-27). `VICTORY_WIDE_SPIN` keeps the helpers awake
/// too, after every job, on cores the title's threads want; this is the one
/// waiting thread, for a bounded time, and only while helpers are at work.
pub(crate) fn wait_spin() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let default_spin = if cfg!(test) { 0u64 } else { 250u64 };
        let most = std::env::var("VICTORY_WAIT_SPIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default_spin).min(2000);
        if most > 0 {
            tracing::info!(
                micros = most,
                "the thread that spreads work over helpers waits awake for the last of it (VICTORY_WAIT_SPIN)"
            );
        }
        most
    })
}

/// How many threads are kept for [`wide`]: three eighths of the logical processors, 2 to 8
/// (`VICTORY_WIDE_THREADS=<n>`, 1 to 32, in its place). A quarter of them, 2 to 6, until
/// 2026-11-27: on 16 logical processors 4 threads; with 8, the opening's cutscenes had 13
/// seconds of 256 at 40 ms a frame or more in place of 28, and the stretch in which a scene
/// streams in 38.9 ms a frame in place of 41.6 (runs v5q, v6q; gameplay not measured, the
/// title's own threads want processors there, hence 6 of 16).
pub(super) fn wide_threads() -> usize {
    static ASKED: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        let n = std::env::var("VICTORY_WIDE_THREADS").ok()?.trim().parse::<usize>().ok()?.clamp(1, 32);
        tracing::info!(n, "threads kept for refreshes on several threads (VICTORY_WIDE_THREADS)");
        Some(n)
    });
    asked.unwrap_or_else(|| {
        if let Some(worker_cores) = crate::cores::worker_physical_cores() {
            return worker_cores.clamp(2, 8);
        }
        std::thread::available_parallelism().map_or(4, |n| n.get() * 3 / 8).clamp(2, 8)
    })
}

pub(super) fn run_scoped_helper(workers: &Workers, work: ScopedWork, len: usize, grain: usize, chunks: usize) {
    workers.busy_at.store(now_us(), Ordering::Relaxed);
    let _working = crate::timeline::span("a scoped job for another thread");
    let mut panicked = false;
    loop {
        let prev = workers.scoped_rem.fetch_sub(1, Ordering::Relaxed);
        if prev <= 0 {
            break;
        }
        let chunk_idx = chunks - prev as usize;
        let lo = chunk_idx * grain;
        let hi = (lo + grain).min(len);
        // SAFETY: counted in `scoped_running`, so `wide_each_scoped` has not returned.
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { (*work.0)(lo, hi) }));
        if ran.is_err() {
            panicked = true;
            break;
        }
    }
    workers.busy_at.store(now_us(), Ordering::Relaxed);
    if panicked {
        let mut q = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = q.scoped.as_mut() {
            s.panicked = true;
        }
    }
    if workers.scoped_running.fetch_sub(1, Ordering::AcqRel) == 1 {
        let q = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.scoped_waiting {
            workers.idle.notify_all();
        }
    }
}

pub(super) fn make_workers(name: &'static str, count: usize) -> &'static Workers {
    let workers: &'static Workers = Box::leak(Box::new(Workers {
        queue: Mutex::new(WorkQueue {
            jobs: std::collections::VecDeque::new(),
            scoped: None,
            scoped_waiting: false,
        }),
        more: std::sync::Condvar::new(),
        idle: std::sync::Condvar::new(),
        there: std::sync::atomic::AtomicUsize::new(0),
        scoped_rem: std::sync::atomic::AtomicIsize::new(0),
        scoped_running: AtomicUsize::new(0),
        hot: AtomicUsize::new(0),
        busy_at: AtomicU64::new(0),
    }));
    for i in 0..count {
        let _ = std::thread::Builder::new().name(format!("{name}-{i}")).spawn(move || {
            crate::cores::keep_helper_on_fast_cores(name);
            let mut priority = crate::cores::Priority::new();
            enum Pick {
                Job(Job),
                Scoped(ScopedWork, usize, usize, usize),
            }
            loop {
                priority.keep();
                let pick = 'found: loop {
                    spin(|| workers.there.load(Ordering::Acquire) > 0 || workers.scoped_rem.load(Ordering::Acquire) > 0);
                    let mut turns = 0u32;
                    while workers.there.load(Ordering::Acquire) == 0
                        && workers.scoped_rem.load(Ordering::Acquire) <= 0
                        && stay_awake(workers)
                    {
                        if help_sub_pool(i) {
                            turns = 0;
                            continue;
                        }
                        for _ in 0..32 {
                            std::hint::spin_loop();
                        }
                        turns = turns.wrapping_add(1);
                        if turns.is_multiple_of(16) {
                            std::thread::yield_now();
                        }
                    }
                    let mut q = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(ref s) = q.scoped
                            && workers.scoped_rem.load(Ordering::Relaxed) > 0
                        {
                            let pick = Pick::Scoped(s.work, s.len, s.grain, s.chunks);
                            workers.scoped_running.fetch_add(1, Ordering::AcqRel);
                            break 'found pick;
                        }
                        if let Some(job) = q.jobs.pop_front() {
                            workers.there.fetch_sub(1, Ordering::AcqRel);
                            break 'found Pick::Job(job);
                        }
                        if stay_awake(workers) {
                            break;
                        }
                        q = workers.more.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                match pick {
                    Pick::Scoped(work, len, grain, chunks) => run_scoped_helper(workers, work, len, grain, chunks),
                    Pick::Job(job) => {
                        workers.busy_at.store(now_us(), Ordering::Relaxed);
                        let _working = crate::timeline::span("a job for another thread");
                        job();
                        workers.busy_at.store(now_us(), Ordering::Relaxed);
                    }
                }
            }
        });
    }
    workers
}

pub(super) fn workers() -> &'static Workers {
    static WORKERS: std::sync::OnceLock<&'static Workers> = std::sync::OnceLock::new();
    WORKERS.get_or_init(|| make_workers("victory-wide", wide_threads()))
}

pub(super) fn sub_wide_threads() -> usize {
    wide_threads().clamp(2, 4)
}

pub(super) const SUB_SLOTS: usize = 8;

pub(super) struct SubSlotState {
    pub(super) task: Option<ScopedTask>,
    pub(super) waiting: bool,
}

pub(super) struct SubSlot {
    pub(super) state: Mutex<SubSlotState>,
    pub(super) idle: std::sync::Condvar,
    pub(super) rem: std::sync::atomic::AtomicIsize,
    pub(super) running: AtomicUsize,
}

/// Multi-slot nested worker pool (`victory-wide-sub`) supporting up to
/// [`SUB_SLOTS`] concurrent nested `wide_each_scoped` batches (e.g. multiple
/// large `Shadow::take_all` buffers running simultaneously inside `refresh_front`),
/// with lock-free work stealing by both dedicated sub-workers and idle outer
/// `victory-wide` / `victory-submit` threads.
pub(super) struct SubPool {
    pub(super) slots: [SubSlot; SUB_SLOTS],
    pub(super) active_mask: AtomicUsize,
    pub(super) wake_lock: Mutex<()>,
    pub(super) wake_cv: std::sync::Condvar,
    pub(super) sleeping: AtomicUsize,
    pub(super) busy_at: AtomicU64,
}

impl SubPool {
    pub(super) fn new(count: usize) -> &'static Self {
        let pool: &'static Self = Box::leak(Box::new(Self {
            slots: std::array::from_fn(|_| SubSlot {
                state: Mutex::new(SubSlotState { task: None, waiting: false }),
                idle: std::sync::Condvar::new(),
                rem: std::sync::atomic::AtomicIsize::new(0),
                running: AtomicUsize::new(0),
            }),
            active_mask: AtomicUsize::new(0),
            wake_lock: Mutex::new(()),
            wake_cv: std::sync::Condvar::new(),
            sleeping: AtomicUsize::new(0),
            busy_at: AtomicU64::new(0),
        }));
        for i in 0..count {
            let _ = std::thread::Builder::new()
                .name(format!("victory-wide-sub-{i}"))
                .spawn(move || {
                    crate::cores::keep_helper_on_fast_cores("victory-wide-sub");
                    let mut priority = crate::cores::Priority::new();
                    loop {
                        priority.keep();
                        if pool.help_once(i) {
                            continue;
                        }
                        let mut turns = 0u32;
                        let mut helped = false;
                        while pool.active_mask.load(Ordering::Acquire) == 0 && pool.stay_awake() {
                            for _ in 0..32 {
                                std::hint::spin_loop();
                            }
                            turns = turns.wrapping_add(1);
                            if turns.is_multiple_of(16) {
                                std::thread::yield_now();
                            }
                        }
                        if pool.active_mask.load(Ordering::Acquire) != 0 && pool.help_once(i) {
                            helped = true;
                        }
                        if helped {
                            continue;
                        }
                        let mut guard = pool.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
                        pool.sleeping.fetch_add(1, Ordering::SeqCst);
                        while pool.active_mask.load(Ordering::SeqCst) == 0 && !pool.stay_awake() {
                            guard = pool.wake_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        pool.sleeping.fetch_sub(1, Ordering::SeqCst);
                    }
                });
        }
        pool
    }

    #[inline]
    pub(super) fn stay_awake(&self) -> bool {
        // Never spin `victory-wide-sub-0..3` at `ABOVE_NORMAL` on CCD1:
        // measured in Wave 12 (`22516.log`) to peg CCD1 cores to 88-100% RED
        // and inflate `GetWriteWatch` `KeFlushTb` IPIs by 4.5x.
        false
    }

    pub(super) fn help_once(&self, start_slot: usize) -> bool {
        let mask = self.active_mask.load(Ordering::Acquire);
        if mask == 0 {
            return false;
        }
        for step in 0..SUB_SLOTS {
            let idx = (start_slot + step) & (SUB_SLOTS - 1);
            if mask & (1usize << idx) == 0 {
                continue;
            }
            let slot = &self.slots[idx];
            if slot.rem.load(Ordering::Relaxed) <= 0 {
                continue;
            }
            let picked = {
                let Ok(g) = slot.state.try_lock() else {
                    continue;
                };
                if let Some(ref s) = g.task
                    && slot.rem.load(Ordering::Relaxed) > 0
                {
                    slot.running.fetch_add(1, Ordering::AcqRel);
                    Some((s.work, s.len, s.grain, s.chunks))
                } else {
                    None
                }
            };
            let Some((work, len, grain, chunks)) = picked else {
                continue;
            };
            self.busy_at.store(now_us(), Ordering::Relaxed);
            let mut panicked = false;
            loop {
                let prev = slot.rem.fetch_sub(1, Ordering::Relaxed);
                if prev <= 0 {
                    break;
                }
                let chunk_idx = chunks - prev as usize;
                let lo = chunk_idx * grain;
                let hi = (lo + grain).min(len);
                // SAFETY: `slot.running` was incremented under `slot.state` while `g.task`
                // was `Some`, so the publisher will not clear `g.task` or return until
                // `slot.running` returns to zero below.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { (*work.0)(lo, hi) }));
                if ran.is_err() {
                    panicked = true;
                    break;
                }
            }
            self.busy_at.store(now_us(), Ordering::Relaxed);
            if panicked {
                let mut g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(s) = g.task.as_mut() {
                    s.panicked = true;
                }
            }
            if slot.running.fetch_sub(1, Ordering::AcqRel) == 1 {
                let g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if g.waiting {
                    slot.idle.notify_all();
                }
            }
            return true;
        }
        false
    }

    pub(super) fn try_run(&self, len: usize, grain: usize, f: &(dyn Fn(usize, usize) + Sync)) -> bool {
        let _wide = crate::timeline::span("work spread over sub threads");
        // SAFETY: erased lifetime is strictly bounded by `g.task = None` after
        // `slot.running == 0` below before this function returns or unwinds.
        let work = ScopedWork(unsafe {
            std::mem::transmute::<*const (dyn Fn(usize, usize) + Sync + '_), *const (dyn Fn(usize, usize) + Sync + 'static)>(f)
        });
        let chunks = len.div_ceil(grain);
        let mut claimed_idx = None;
        for idx in 0..SUB_SLOTS {
            let Ok(mut g) = self.slots[idx].state.try_lock() else {
                continue;
            };
            if g.task.is_none() {
                g.task = Some(ScopedTask {
                    work,
                    len,
                    grain,
                    chunks,
                    panicked: false,
                });
                g.waiting = false;
                self.slots[idx].rem.store(chunks as isize, Ordering::Release);
                claimed_idx = Some(idx);
                break;
            }
        }
        let Some(idx) = claimed_idx else {
            return false;
        };
        let slot = &self.slots[idx];
        self.busy_at.store(now_us(), Ordering::Relaxed);
        self.active_mask.fetch_or(1usize << idx, Ordering::SeqCst);
        if chunks > 1 && self.sleeping.load(Ordering::SeqCst) > 0 {
            let _wake = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.wake_cv.notify_all();
        }
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loop {
                let prev = slot.rem.fetch_sub(1, Ordering::Relaxed);
                if prev <= 0 {
                    break;
                }
                let chunk_idx = chunks - prev as usize;
                let lo = chunk_idx * grain;
                f(lo, (lo + grain).min(len));
            }
        }));
        slot.rem.store(0, Ordering::Release);
        self.active_mask.fetch_and(!(1usize << idx), Ordering::AcqRel);
        self.busy_at.store(now_us(), Ordering::Relaxed);
        spin_for(wait_spin().max(50), || slot.running.load(Ordering::Acquire) == 0);
        let panicked = {
            let mut g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            if slot.running.load(Ordering::Acquire) > 0 {
                g.waiting = true;
                while slot.running.load(Ordering::Acquire) > 0 {
                    g = slot.idle.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                g.waiting = false;
            }
            g.task.take().is_some_and(|s| s.panicked)
        };
        if let Err(panic) = ran {
            std::panic::resume_unwind(panic);
        }
        assert!(!panicked, "a nested scoped wide job panicked");
        true
    }
}

pub(super) static SUB_POOL: std::sync::OnceLock<&'static SubPool> = std::sync::OnceLock::new();

pub(super) fn sub_pool() -> &'static SubPool {
    SUB_POOL.get_or_init(|| SubPool::new(sub_wide_threads()))
}

#[inline]
pub(super) fn help_sub_pool(start_slot: usize) -> bool {
    SUB_POOL.get().is_some_and(|pool| pool.help_once(start_slot))
}

/// Runs `jobs` on the kept threads and on this one, and returns when all
/// of them are done. The jobs copy and compare memory; they do not panic.
pub(super) fn wide(jobs: Vec<Job>) {
    if jobs.len() < 2 {
        for job in jobs {
            job();
        }
        return;
    }
    let _wide = crate::timeline::span("work spread over threads");
    drop(Beside(Some(queued(jobs, 1))));
}

/// Jobs left of those [`queued`] put on the kept threads' queue: under the
/// lock, the count waited on, and the same count read without it.
pub(super) type Left = (Arc<(Mutex<usize>, std::sync::Condvar)>, Arc<std::sync::atomic::AtomicUsize>);

/// Puts `jobs` on the kept threads' queue and wakes them, `here` of them
/// left for this thread to take first.
pub(super) fn queued(jobs: Vec<Job>, here: usize) -> Left {
    let workers = workers();
    // Helpers woken: one for each job beyond the one this thread takes
    // first, at most all of them. All were woken for every call (4 for 2
    // jobs), and those that found nothing went back to sleep; a helper busy
    // meanwhile looks at the queue before it sleeps again, and this thread
    // takes what nobody took.
    let wake = jobs.len().saturating_sub(here).min(wide_threads());
    let left = Arc::new((Mutex::new(jobs.len()), std::sync::Condvar::new()));
    // Jobs not done yet, for [`wait_spin`]: read without the lock the helpers
    // take when they are done (the count under the lock is the one waited on).
    let undone = Arc::new(std::sync::atomic::AtomicUsize::new(jobs.len()));
    {
        let mut q = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
        for job in jobs {
            let left = left.clone();
            let undone = undone.clone();
            workers.there.fetch_add(1, Ordering::AcqRel);
            q.jobs.push_back(Box::new(move || {
                job();
                undone.fetch_sub(1, Ordering::Release);
                let mut n = left.0.lock().unwrap_or_else(|e| e.into_inner());
                *n -= 1;
                if *n == 0 {
                    left.1.notify_all();
                }
            }));
        }
    }
    if wake >= wide_threads() {
        workers.more.notify_all();
    } else {
        (0..wake).for_each(|_| workers.more.notify_one());
    }
    (left, undone)
}

/// Copies going on on the kept threads while this one does other work.
/// Dropping it waits for them, this thread taking jobs off the queue
/// meanwhile.
pub(crate) struct Beside(Option<Left>);

impl Beside {
    /// Waits for the copies.
    pub(crate) fn join(self) {}
}

impl Drop for Beside {
    fn drop(&mut self) {
        let Some((left, undone)) = self.0.take() else {
            return;
        };
        let workers = workers();
        loop {
            let job = workers.queue.lock().unwrap_or_else(|e| e.into_inner()).jobs.pop_front();
            match job {
                Some(job) => {
                    workers.there.fetch_sub(1, Ordering::AcqRel);
                    job()
                }
                None => break,
            }
        }
        spin_for(wait_spin(), || undone.load(Ordering::Acquire) == 0);
        spin(|| left.0.try_lock().is_ok_and(|n| *n == 0));
        let mut n = left.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n > 0 {
            n = left.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// `copies` (from, to, bytes: apart) begun on the kept threads; the copies
/// are done when the result is dropped.
pub(crate) fn copy_beside(copies: Vec<(usize, usize, usize)>) -> Beside {
    if copies.is_empty() {
        return Beside(None);
    }
    Beside(Some(queued(copy_jobs(copies, false), 0)))
}

/// Isolated parallel chunked iteration over `0..len` on `SubPool` only: never
/// steals foreign tasks (unlike [`wide_each_scoped`]), making it safe to call
/// while holding thread-local `RefCell` borrows such as `texture::with_read`.
pub(crate) fn sub_pool_each_isolated(len: usize, grain: usize, f: &(dyn Fn(usize, usize) + Sync)) {
    let grain = grain.max(1);
    if len == 0 {
        return;
    }
    if len <= grain || wide_threads() == 0 || !sub_pool().try_run(len, grain, f) {
        let mut lo = 0;
        while lo < len {
            let hi = (lo + grain).min(len);
            f(lo, hi);
            lo = hi;
        }
    }
}

/// Zero-allocation scoped parallel chunked iteration over `0..len` in steps
/// of `grain`, running on the persistent `victory-wide` helpers and this thread.
/// Shares `workers.queue` directly (1 lock on entry, 0 locks on exit for
/// non-last helpers, 0 heap allocations). Nested calls (e.g. `Shadow::take_all`
/// inside `refresh_front`) automatically use `victory-wide-sub` instead of
/// serializing on a single worker thread.
pub(crate) fn wide_each_scoped(len: usize, grain: usize, f: &(dyn Fn(usize, usize) + Sync)) {
    let grain = grain.max(1);
    if len == 0 {
        return;
    }
    if len <= grain || wide_threads() == 0 {
        f(0, len);
        return;
    }
    if !try_wide_each_scoped(workers(), wide_threads(), len, grain, f)
        && !sub_pool().try_run(len, grain, f)
    {
        if crate::watch::prof_refresh() {
            WIDE_SUB_FALLBACK.fetch_add(1, Ordering::Relaxed);
        }
        let mut lo = 0;
        while lo < len {
            let hi = (lo + grain).min(len);
            f(lo, hi);
            lo = hi;
        }
    }
}

pub(super) fn try_wide_each_scoped(
    workers: &'static Workers,
    n_threads: usize,
    len: usize,
    grain: usize,
    f: &(dyn Fn(usize, usize) + Sync),
) -> bool {
    let _wide = crate::timeline::span("work spread over threads");
    // SAFETY: erased lifetime is strictly bounded by `q.scoped = None` after
    // `scoped_running == 0` below before this function returns or unwinds.
    let work = ScopedWork(unsafe {
        std::mem::transmute::<*const (dyn Fn(usize, usize) + Sync + '_), *const (dyn Fn(usize, usize) + Sync + 'static)>(f)
    });
    let chunks = len.div_ceil(grain);
    let claimed = {
        let mut q = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.scoped.is_some() {
            false
        } else {
            q.scoped = Some(ScopedTask {
                work,
                len,
                grain,
                chunks,
                panicked: false,
            });
            q.scoped_waiting = false;
            workers.scoped_rem.store(chunks as isize, Ordering::Release);
            true
        }
    };
    if !claimed {
        return false;
    }
    let wake = (chunks - 1).min(n_threads);
    if wake >= n_threads {
        workers.more.notify_all();
    } else {
        (0..wake).for_each(|_| workers.more.notify_one());
    }
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let prev = workers.scoped_rem.fetch_sub(1, Ordering::Relaxed);
            if prev <= 0 {
                break;
            }
            let chunk_idx = chunks - prev as usize;
            let lo = chunk_idx * grain;
            f(lo, (lo + grain).min(len));
        }
    }));
    workers.scoped_rem.store(0, Ordering::Release);
    workers.busy_at.store(now_us(), Ordering::Relaxed);
    while workers.scoped_running.load(Ordering::Acquire) > 0 && help_sub_pool(0) {
        std::hint::spin_loop();
    }
    spin_for(wait_spin(), || {
        if workers.scoped_running.load(Ordering::Acquire) == 0 {
            return true;
        }
        help_sub_pool(0);
        workers.scoped_running.load(Ordering::Acquire) == 0
    });
    let panicked = {
        let mut q = workers.queue.lock().unwrap_or_else(|e| e.into_inner());
        if workers.scoped_running.load(Ordering::Acquire) > 0 {
            q.scoped_waiting = true;
            while workers.scoped_running.load(Ordering::Acquire) > 0 {
                q = workers.idle.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            q.scoped_waiting = false;
        }
        q.scoped.take().is_some_and(|s| s.panicked)
    };
    if let Err(panic) = ran {
        std::panic::resume_unwind(panic);
    }
    assert!(!panicked, "a scoped wide job panicked");
    true
}

/// Calls `work` with every number under `n`, on the kept threads and on
/// this one, the next number to whichever is free: for thousands of small
/// pieces of work, where a job each ([`wide`]) is mostly the jobs' queue.
pub(crate) fn wide_each(n: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    if n == 0 {
        return;
    }
    if n == 1 {
        work(0);
        return;
    }
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = Arc::new(work);
    let threads = (wide_threads() + 1).min(n);
    // Claim small chunks per atomic fetch to avoid cross-core cache-line
    // bouncing on `next` when dispatching hundreds/thousands of tiny spans.
    let chunk = (n / (threads * 8)).clamp(1, 16);
    let jobs = (0..threads)
        .map(|_| {
            let (next, work) = (next.clone(), work.clone());
            Box::new(move || {
                loop {
                    let start = next.fetch_add(chunk, Ordering::Relaxed);
                    if start >= n {
                        break;
                    }
                    let end = (start + chunk).min(n);
                    for i in start..end {
                        work(i);
                    }
                }
            }) as Job
        })
        .collect();
    wide(jobs);
}

/// `VICTORY_WIDE_CHUNK=<n>` (1, the default: as before): a submission's
/// refreshes of copies go to the kept threads `n` at a time, and a thread is
/// woken for every `n` of them ([`wide_each_from`]).
///
/// Why: 9,584 refreshes a frame in 38 flushes, 8,438 of them known to copy
/// nothing and 9,086 of them told so on the threads (session 2026-11-28
/// 00:45): each took its number from one counter all the threads share, and
/// a flush of a few small ones woke as many threads as it had pieces.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn wide_chunk() -> usize {
    static CHUNK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CHUNK.get_or_init(|| {
        let chunk =
            std::env::var("VICTORY_WIDE_CHUNK").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1usize).clamp(1, 256);
        if chunk > 1 {
            tracing::info!(chunk, "refreshes of copies go to the kept threads several at a time (VICTORY_WIDE_CHUNK)");
        }
        chunk
    })
}

/// [`wide_each`] for many small pieces behind a few long ones: the numbers
/// under `single` go one at a time (the long pieces: each may be a thread's
/// whole share), the others `chunk` at a time, and no more threads take part
/// than there are such shares. With `chunk` 1 it is [`wide_each`].
#[cfg(test)]
pub(crate) fn wide_each_from(n: usize, single: usize, chunk: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    let (single, chunk) = (single.min(n), chunk.max(1));
    if chunk == 1 {
        return wide_each(n, work);
    }
    let threads = (wide_threads() + 1).min(shares(n, single, chunk));
    if threads < 2 {
        (0..n).for_each(work);
        return;
    }
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = Arc::new(work);
    let jobs = (0..threads)
        .map(|_| {
            let (next, work) = (next.clone(), work.clone());
            Box::new(move || {
                while let Some((from, to)) = claim(&next, n, single, chunk) {
                    (from..to).for_each(|i| work(i));
                }
            }) as Job
        })
        .collect();
    wide(jobs);
}

/// How many shares [`claim`] cuts `n` numbers into.
#[cfg(test)]
pub(super) fn shares(n: usize, single: usize, chunk: usize) -> usize {
    let single = single.min(n);
    single + (n - single).div_ceil(chunk.max(1))
}

/// The next numbers under `n` for one thread, counted on in `next`: one while
/// they are under `single`, then up to `chunk`. `None`: all are taken.
#[cfg(test)]
pub(super) fn claim(next: &std::sync::atomic::AtomicUsize, n: usize, single: usize, chunk: usize) -> Option<(usize, usize)> {
    let mut from = next.load(Ordering::Relaxed);
    loop {
        if from >= n {
            return None;
        }
        let to = if from < single { from + 1 } else { (from + chunk).min(n) };
        match next.compare_exchange_weak(from, to, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some((from, to)),
            Err(now) => from = now,
        }
    }
}

/// About this many bytes to a piece of work for [`wide`].
pub(super) const WIDE_JOB: usize = 1 << 20;

/// With [`wide_back`]: the snapshots noted while a submission is prepared
/// (from, to, bytes), taken by [`take_snapshots`].
pub(super) static SNAPS: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// With [`wide_back`], when a submission's refreshes are done and before
/// its lists go to the card: takes the snapshots [`Shadow::writing`] noted.
/// Nothing to do without the switch.
pub(crate) fn take_snapshots() {
    let snaps = std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner()));
    if snaps.is_empty() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    let stream = crate::prod_default!("VICTORY_RYZEN_PREP") && std::is_x86_feature_detected!("avx");
    #[cfg(not(target_arch = "x86_64"))]
    let stream = false;
    wide(copy_jobs(snaps, stream));
}

/// A snapshot is read back after the GPU submission. Stream its complete
/// cache lines into system memory without first fetching their old contents.
///
/// # Safety
/// AVX must be available. The ranges are valid for `len` and do not overlap.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx")]
pub(super) unsafe fn stream_snapshot(src: *const u8, dst: *mut u8, len: usize) {
    use std::arch::x86_64::{_mm_sfence, _mm256_loadu_si256, _mm256_stream_si256};
    let head = dst.align_offset(64).min(len);
    // SAFETY: only full aligned lines receive streaming stores. The ordinary
    // copies cover the edges, including any bytes shared with another job's line.
    unsafe {
        std::ptr::copy_nonoverlapping(src, dst, head);
        let mut at = head;
        while len - at >= 128 {
            for offset in [0, 32, 64, 96] {
                let bytes = _mm256_loadu_si256(src.add(at + offset).cast());
                _mm256_stream_si256(dst.add(at + offset).cast(), bytes);
            }
            at += 128;
        }
        std::ptr::copy_nonoverlapping(src.add(at), dst.add(at), len - at);
        // Publish the weakly ordered stores before this worker reports completion.
        _mm_sfence();
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(super) unsafe fn copy_snapshot_avx2(src: *const u8, dst: *mut u8, len: usize) {
    use std::arch::x86_64::{__m256i, _mm_sfence, _mm256_loadu_si256, _mm256_stream_si256};
    let mut s = src;
    let mut d = dst;
    let mut rem = len;
    let misalign = (d as usize) & 31;
    if misalign != 0 {
        let head = 32 - misalign;
        // SAFETY: `head < 32 <= len` and ranges do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(s, d, head) };
        // SAFETY: advancing within bounds.
        unsafe {
            s = s.add(head);
            d = d.add(head);
        }
        rem -= head;
    }
    while rem >= 128 {
        // SAFETY: `d` is 32-byte aligned and `rem >= 128`.
        unsafe {
            let v0 = _mm256_loadu_si256(s as *const __m256i);
            let v1 = _mm256_loadu_si256(s.add(32) as *const __m256i);
            let v2 = _mm256_loadu_si256(s.add(64) as *const __m256i);
            let v3 = _mm256_loadu_si256(s.add(96) as *const __m256i);
            _mm256_stream_si256(d as *mut __m256i, v0);
            _mm256_stream_si256(d.add(32) as *mut __m256i, v1);
            _mm256_stream_si256(d.add(64) as *mut __m256i, v2);
            _mm256_stream_si256(d.add(96) as *mut __m256i, v3);
            s = s.add(128);
            d = d.add(128);
        }
        rem -= 128;
    }
    if rem > 0 {
        // SAFETY: remaining tail within bounds.
        unsafe { std::ptr::copy_nonoverlapping(s, d, rem) };
    }
    // SAFETY: ensure non-temporal stores are globally visible before job returns.
    _mm_sfence();
}

/// Copies `len` bytes from `src` to `dst`, using AVX2 non-temporal stores
/// (`VMOVNTDQ`) for large ranges (>= 64 KiB) so snapshot writes do not pollute
/// L2/L3 cache or incur read-for-ownership DRAM traffic.
///
/// # Safety
/// `src` and `dst` must be valid for `len` bytes and must not overlap.
#[inline]
pub(super) unsafe fn copy_snapshot(src: *const u8, dst: *mut u8, len: usize) {
    #[cfg(target_arch = "x86_64")]
    if len >= 64 * 1024 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified at runtime; caller guarantees valid non-overlapping ranges.
        unsafe { copy_snapshot_avx2(src, dst, len) };
        return;
    }
    // SAFETY: caller guarantees valid non-overlapping `src` and `dst`.
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
}

/// [`take_snapshots`] begun on the kept threads: the snapshots noted so far
/// are taken by the time the result is dropped. Snapshots noted after this
/// call are the next call's.
pub(crate) fn snapshots_beside() -> Beside {
    copy_beside(std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner())))
}

/// `copies` (from, to, bytes) as pieces of work of about [`WIDE_JOB`]
/// bytes each: long ones cut, short ones together.
pub(super) fn copy_jobs(copies: Vec<(usize, usize, usize)>, stream: bool) -> Vec<Job> {
    // A small submission's mapping and snapshot can both stay in cache.
    // On a 3700X ordinary copies won up to 8 MiB, streaming from 10 MiB.
    let stream = stream && copies.iter().map(|c| c.2).sum::<usize>() >= 10 << 20;
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<(usize, usize, usize)> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<(usize, usize, usize)>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if !group.is_empty() {
            jobs.push(Box::new(move || {
                for (src, dst, len) in group {
                    // Small ranges are often reused from cache. Leave them
                    // on the native copy path, as well as non-snapshot copies.
                    #[cfg(target_arch = "x86_64")]
                    if stream && len >= 64 << 10 {
                        // SAFETY: take_snapshots checked AVX, and these are
                        // disjoint ranges of the mapping and its snapshot.
                        unsafe { stream_snapshot(src as *const u8, dst as *mut u8, len) };
                        continue;
                    }
                    // SAFETY: the caller's ranges: a host copy's mapping and
                    // its snapshot, which do not overlap.
                    unsafe { copy_snapshot(src as *const u8, dst as *mut u8, len) };
                }
            }));
        }
    };
    for (src, dst, len) in copies {
        let mut at = 0;
        while at < len {
            let n = (WIDE_JOB - bytes).min(len - at);
            group.push((src + at, dst + at, n));
            at += n;
            bytes += n;
            if bytes >= WIDE_JOB {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    jobs
}

/// With [`wide_back`]: for each of `work` (a copy not in the card's memory
/// and a range `[address, end)` its shaders may have written, declared and
/// not yet done), the 64 KiB pieces that differ from the snapshot, as
/// [`Shadow::copy_back_with`] takes them; found on several threads.
pub(crate) fn find_all(work: &[(Arc<Shadow>, usize, usize)]) -> Vec<Vec<(usize, usize)>> {
    type Found = Vec<(usize, usize, Vec<(usize, usize)>)>;
    type PieceScan = (usize, usize, usize, usize, usize, usize);
    let found: Arc<Mutex<Found>> = Arc::default();
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<PieceScan> = Vec::new();
    let mut bytes = 0usize;
    let flush = |group: &mut Vec<PieceScan>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if group.is_empty() {
            return;
        }
        let found = found.clone();
        jobs.push(Box::new(move || {
            let mut mine: Found = Vec::with_capacity(group.len());
            for (data_at, before_at, at, n, which, place) in group {
                // SAFETY: inside the copy's mapping and its stable `Chunk64K`
                // snapshot (kept alive until `copy_back_done`); nothing writes
                // either while a submission's results are compared.
                let (now, old) = unsafe {
                    (
                        std::slice::from_raw_parts(data_at as *const u8, n),
                        std::slice::from_raw_parts(before_at as *const u8, n),
                    )
                };
                if now != old {
                    mine.push((which, place, vec![(at, n)]));
                }
            }
            if !mine.is_empty() {
                found.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
            }
        }));
    };
    for (which, (shadow, address, end)) in work.iter().enumerate() {
        let (from, to) = shadow.inside(*address, end.saturating_sub(*address));
        if from >= to {
            continue;
        }
        let start = shadow.start as usize;
        let data = shadow.data as usize;
        // The snapshot's `Box<[u8; PIECE]>` chunks stay at fixed addresses until
        // `copy_back_done`, which runs after this scan completes.
        let guard = shadow.before.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = guard.as_ref() else {
            continue;
        };
        let mut at = from;
        let mut place = 0usize;
        while at < to {
            let n = (PIECE - (start + at) % PIECE).min(to - at);
            if let Some(before_ptr) = before.ptr_at(at, n) {
                group.push((data + at, before_ptr as usize, at, n, which, place));
                bytes += n;
                place += 1;
                if bytes >= WIDE_JOB {
                    flush(&mut group, &mut jobs);
                    bytes = 0;
                }
            }
            at += n;
        }
    }
    flush(&mut group, &mut jobs);
    wide(jobs);
    let mut found = std::mem::take(&mut *found.lock().unwrap_or_else(|e| e.into_inner()));
    found.sort_unstable_by_key(|f| (f.0, f.1));
    let mut out = vec![Vec::new(); work.len()];
    for (which, _, pieces) in found {
        out[which].extend(pieces);
    }
    out
}

/// For each of `scans` (where a copy's bytes are, where its snapshot's
/// are, the title address the copy starts at, offsets from and to): the
/// 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
/// [`Shadow::differing`] cuts them) of `[from, to)` whose bytes differ, as
/// (offset, bytes) in order. On several threads ([`wide`]), in pieces of
/// work of about [`WIDE_JOB`] bytes that hold whole pieces.
#[cfg(test)]
pub(super) fn find_pieces(scans: Vec<(usize, usize, usize, usize, usize)>) -> Vec<Vec<(usize, usize)>> {
    // What a job finds: (which scan, its place among that scan's jobs, the
    // pieces).
    type Found = Vec<(usize, usize, Vec<(usize, usize)>)>;
    // A job's part of a scan: the scan, then which and place.
    type Part = (usize, usize, usize, usize, usize, usize, usize);
    let found: Arc<Mutex<Found>> = Arc::default();
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<Part> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<Part>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if group.is_empty() {
            return;
        }
        let found = found.clone();
        jobs.push(Box::new(move || {
            let mut mine: Found = Vec::with_capacity(group.len());
            for (data, before, start, from, to, which, place) in group {
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    // SAFETY: inside the copy's mapping and its snapshot
                    // (which holds the copy's bytes at the copy's offsets);
                    // nothing writes either while a submission's results
                    // are compared.
                    let (now, old) = unsafe {
                        (
                            std::slice::from_raw_parts((data + at) as *const u8, n),
                            std::slice::from_raw_parts((before + at) as *const u8, n),
                        )
                    };
                    if now != old {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                mine.push((which, place, pieces));
            }
            found.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
        }));
    };
    let count = scans.len();
    for (which, (data, before, start, from, to)) in scans.into_iter().enumerate() {
        let (mut at, mut place) = (from, 0);
        while at < to {
            // Cut where pieces end, so that every job sees whole pieces.
            let room = (WIDE_JOB - bytes).max(PIECE);
            let mut next = (at + room).min(to);
            if next < to {
                next -= (start + next) % PIECE;
                if next <= at {
                    next = (at + PIECE - (start + at) % PIECE).min(to);
                }
            }
            group.push((data, before, start, at, next, which, place));
            bytes += next - at;
            place += 1;
            at = next;
            if bytes >= WIDE_JOB {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    wide(jobs);
    let mut found = std::mem::take(&mut *found.lock().unwrap_or_else(|e| e.into_inner()));
    found.sort_unstable_by_key(|f| (f.0, f.1));
    let mut out = vec![Vec::new(); count];
    for (which, _, pieces) in found {
        out[which].extend(pieces);
    }
    out
}

/// Since the last frame-rate line, of the shader-written ranges looked for
/// on the CPU (copies not in the card's memory): bytes snapshotted in
/// windows outside buffers and in title buffers' copies; bytes compared in
/// windows, in buffers' copies, and of those in copies of 1 MiB or more;
/// ranges compared in windows and in buffers' copies.
pub(super) static BACK_CLASS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// For the frame-rate line: where the CPU's search for shader writes goes
/// (per frame). A copy of a title buffer can go to the card's memory,
/// where the card does the search (`VICTORY_CARD_BUFFERS_MIN_MB`); a
/// window outside buffers cannot as the code stands.
pub(crate) fn back_line(frames: f64) {
    let c: Vec<f64> = BACK_CLASS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if c.iter().all(|&v| v == 0.0) {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "shader writes looked for on the CPU per frame: {:.1} MB compared in {:.0} ranges of windows outside buffers ({:.1} MB \
         snapshotted), {:.1} MB in {:.0} ranges of title buffers' copies ({:.1} MB snapshotted), of them {:.1} MB in copies \
         of 1 MiB or more (VICTORY_CARD_BUFFERS_MIN_MB=1 would have the card look there)",
        mb(c[2]),
        c[5],
        mb(c[0]),
        mb(c[3]),
        c[6],
        mb(c[1]),
        mb(c[4]),
    );
}

