//! Deferred submission pipeline (`Sent`, `Flight`, `Late`, `Line`, `Handoff`,
//! `PooledPreludeFlight`, `AsyncSendTake`, `RelayFetch`, `RelayBack`,
//! `victory-send` / `victory-relay` coordination, and blame/join telemetry)
//! extracted from `host.rs`.

use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use windows::core::Interface;

use super::*;

/// The most host lists in the air before the flights are settled
/// (`VICTORY_LATE_WAIT_LISTS`, 256; `=128` is the value before: with the
/// relay it stopped the submitting thread twice a frame for 92-103 ms in
/// all while the card stood idle 64-113 ms a frame, runs 158, 159 and 162;
/// 32 settled the flights three times a
/// frame in run 92 and 64 still 1.3-1.7 times in run 99, with 12,919 tables
/// asked and none refused; watch "tables asked, N refused"): their dynamic
/// descriptor slots, upload
/// memory and scratch chunks are held until then, and a frame's lists held
/// all at once ran the slots out before (run 45).
pub(super) fn late_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_LATE_WAIT_LISTS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(256).max(1)
    })
}

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
pub(super) type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
pub(super) struct Sent {
    /// Its number among the submissions started.
    pub(super) number: u64,
    /// Compute-queue fence value signalled behind async compute work (`0` when direct-only).
    pub(super) compute_fence: u64,
    pub(super) card: Option<CardPlan>,
    pub(super) back: Vec<Declared>,
    /// What was taken off it to be done on the card.
    pub(super) own: Option<card_steps::Taken>,
    /// Cross-shadow GPU-to-GPU synchronisation work owned until landing.
    pub(super) cross: Option<cross::CrossWork>,
    /// Mid-submission spliced cross-shadow GPU copies owned until landing.
    pub(super) mid_cross: Vec<cross::CrossWork>,
    /// Pooled prelude command lists recorded off-line by `victory-send`, owned
    /// until this flight's GPU fence completes and recycled into [`PRELUDES`].
    pub(super) preludes: Option<PreludeWork>,
    /// Single-sided (non-carded) host buffers read or written on the GPU by
    /// this flight as `(shadow_ptr_key, lo, hi, gpu_written)`, guarded against
    /// CPU overwrites (and premature CPU snapshot reads when `gpu_written`)
    /// until `flight.fence` completes. All referenced `Arc<Shadow>`s stay alive
    /// via `Flight::lists`, `Flight::back`, and `Flight::cross` until landing.
    pub(super) noncarded_reads: std::sync::Arc<Vec<(usize, usize, usize, bool)>>,
    /// Title-memory ranges written when its deferred buffer readbacks land.
    pub(super) back_copy_ranges: Vec<(usize, usize)>,
    /// Title-memory ranges written when its shader textures are copied back.
    pub(super) texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    pub(super) writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Published ([`split_send`]): what the thread that sends it does.
    pub(super) handoff: Option<Box<Handoff>>,
}

/// Whether the descriptor slots a published submission's steps on the card
/// fill ([`card_steps::Slots`]) are written by [`sender`], not by the line's
/// thread (on by default in production when [`split_send`] is active;
/// `VICTORY_OFF_LINE=0` writes them on the line's thread).
///
/// Ported from Biskwit/VIctory-reloaded (commit 821867c, "perf(host): the
/// card steps' slots and list closes off the line", GPL-3.0-or-later), where
/// it is on by default with the split. Only its slots half is here: its
/// other half closed host lists when they are reset instead of when one is
/// taken for a title's list, and this tree already leaves those lists open
/// for the title's next reset (`HostList::leave_open`). Its diagnostics
/// count of slot records (`VICTORY_SLOT_ORDER_COUNT`) is left out too.
///
/// Why: there the line's thread was 37 of a 39 ms frame (split-now-tl-3),
/// 1.9 ms of it these slots (11,000 a frame, 7 ms on all threads), while the
/// sender was idle 30 ms; frames came out about 1.7 ms shorter
/// (split-now-off2-1..3, i9-12900K + RTX 4090).
///
/// The slots, published: the sender writes them after the submission's
/// heaps' records and before its lists go to the queue, in the order
/// submissions were published, as the slots that wait for textures.
/// - Nothing of the preparing reads host heap slots (what a draw reads
///   through a table it made itself, when recorded), so the next
///   submission's preparing does not wait for them.
/// - Records the title copied before the submission are made first, and
///   the slot after them, as the card's fill comes after them on the
///   console. (Before, the line's thread wrote the slot first and the
///   records' round after it.) In Biskwit's cell, no slot such a step fills
///   had its title record changed at all (counted, split-now-cnt-1): the
///   order changed nothing there.
/// - The title writes such a slot again only once the submission ran (its
///   fence), so no later record of its is written over.
/// - A slot two submissions fill is written in their order: both by the
///   sender, or the later one by the line's thread once every published
///   one was sent ([`wait_sent`]).
pub(crate) fn off_line() -> bool {
    crate::prod_default!("VICTORY_OFF_LINE") && split_send()
}

/// Whether a submission's preparing and its sending are done by two threads
/// in a row (opt-in with `VICTORY_SUBMIT_SPLIT=1`; unset or anything else:
/// one thread does both, exactly as before): the line's thread prepares the
/// next submission while [`sender`] sends this one. Only with the relay's
/// second stage, its fetches on the copy queue and the sends taken at
/// preparing (`relay_exact`, `relay_copy` = `VICTORY_RELAY_COPY=1`,
/// `send::own`); without any of those the switch does nothing. The copy
/// queue must really be there ([`Host::relay_copying`]): if the card gave
/// none, the fetches go to the drawing queue, and one of those takes every
/// flight in the line as given to the queue already (`line().target`,
/// [`QUEUE_ORDER`]), which a published one is not until it is sent.
///
/// Ported from Biskwit/VIctory-reloaded (commit d5bd9d8, "perf(host): prepare
/// a submission while one is sent", GPL-3.0-or-later), where it is on by
/// default; here it is off until measured on more machines. It was also
/// carried, off by default, in Keel62155/VIctoryUnified.
///
/// One thread did both, 45 of a 47 ms frame (timeline split-tl-1), some 7 ms
/// of it after the submission was prepared: the lists that send to copies
/// in the card's memory and the compare, the wait for the heaps' records,
/// the slots that wait for textures, the lists' sending. Nothing of the next
/// submission's preparing needs those.
///
/// The line's thread prepares as before, takes what goes up to copies in the
/// card's memory (`card_take`, numbered in the queue's order) and puts the
/// placed copies' bytes into their references. Then it *publishes* the
/// submission under the submission lock: its fence value, and its flight,
/// bottom-of-pipe writes and declared ranges in [`LINE`]; the rest goes to
/// [`SENDS`]. The sender takes them in that order, records what was taken
/// (`card_record`), gives the flight its compare plan, waits for the heaps'
/// records, sends the lists and signals the fence value.
///
/// What the next submission's preparing may assume of a published one:
/// - It is in the air. Whatever asks what flights write (the line's ranges,
///   the copies done on the card, bottom-of-pipe writes, `writes_pending`)
///   sees it, so the next one waits for it to land where it would have, or
///   has the card read behind it. Such a wait ends: the relay lands it once
///   the card reached its fence, and the sender needs nothing the waiter
///   holds (below).
/// - Its CPU work is done: title memory its steps wrote, its declared ranges
///   and snapshots, its bytes for copies in the card's memory (taken, so the
///   next one's refreshes of those CPU sides do not reach it), its placed
///   copies' references.
/// - Not done: nothing of it is on the queue, its compare plan is not made
///   (only [`Host::relay_land`] reads it, once the card ran it), its slots
///   that wait for textures are not made, nor (with [`off_line`]) the slots
///   its steps on the card fill.
///
/// Order: no submission of ours goes to the queue ahead of a published one.
/// Every other one (waited for, the present's copy) first waits, under the
/// submission lock, until every one published was sent ([`wait_sent`]), and
/// gets a higher fence value. The relay's fetches go to the copy queue and
/// know their order from their plans' numbers, not from the drawing queue.
///
/// Locks: the sender never takes the submission lock nor waits for the
/// line's thread, only for landings of flights it sent (`card_results_low`)
/// and for the heaps' records' thread. So a holder of the submission lock
/// may wait for published flights to land (a title's thread at a blocking
/// fence wait, a submission that is waited for, the line's thread).
///
/// A published submission is sent or the host fails: the sender alone takes
/// from [`SENDS`] and does every one; a failed send or signal, a lost card or
/// a panic on it is [`fail`], as on the one thread before.
pub(super) fn split_send() -> bool {
    // The copy queue is asked for last: only a run with the switch on makes
    // it here, before the first submission is published, and the answer
    // stays (the thread that lands flights takes the same one).
    crate::prod_default!("VICTORY_SUBMIT_SPLIT")
        && relay_exact()
        && relay_copy()
        && host_made().is_some_and(|host| host.relay_copying().is_some())
}

/// Handle to an asynchronously-dispatched `send::take` job running on the
/// dedicated `victory-take` worker thread so `send::take` begins at t=0 on
/// `publish` without queueing behind `victory-send`'s previous `card_record`.
pub(super) struct AsyncSendTake {
    pub(super) result: std::sync::Arc<(Mutex<Option<Option<send::Own>>>, std::sync::Condvar)>,
}

impl AsyncSendTake {
    pub(super) fn wait(self) -> Option<send::Own> {
        let (lock, cv) = &*self.result;
        let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(own) = slot.take() {
                return own;
            }
            slot = cv.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(super) struct TakeJob {
    pub(super) seq: u64,
    pub(super) dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    pub(super) placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    pub(super) result: std::sync::Arc<(Mutex<Option<Option<send::Own>>>, std::sync::Condvar)>,
}

// SAFETY: `Shadow` and `send::Own` are `Send`; `TakeJob` transfers ownership to `victory-take`.
unsafe impl Send for TakeJob {}

pub(super) enum TakeMsg {
    SendTake(TakeJob),
    CrossCopy {
        seq: u64,
        base_ptr: usize,
        on_card: bool,
        chunks: Vec<(usize, usize, usize)>,
    },
}

// SAFETY: `TakeJob` is `Send`; `CrossCopy` carries a raw BAR/upload address kept alive
// in `cross::Plan::uploads` until `wait_cross_copied()` completes.
unsafe impl Send for TakeMsg {}

pub(super) static TAKE_QUEUE: Mutex<std::collections::VecDeque<TakeMsg>> = Mutex::new(std::collections::VecDeque::new());
pub(super) static TAKE_WAKE: std::sync::Condvar = std::sync::Condvar::new();

fn ensure_take_worker() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-take".into()).spawn(take_worker) {
            fail(format_args!("no thread to run async send::take: {e}"));
        }
    });
}

pub(super) fn start_async_send_take(
    dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
) -> AsyncSendTake {
    ensure_take_worker();
    let seq = TAKE_PUBLISHED.fetch_add(1, Ordering::AcqRel) + 1;
    let result = std::sync::Arc::new((Mutex::new(None), std::sync::Condvar::new()));
    let job = TakeJob { seq, dirty, placed, result: std::sync::Arc::clone(&result) };
    TAKE_QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(TakeMsg::SendTake(job));
    TAKE_WAKE.notify_one();
    AsyncSendTake { result }
}

/// Opt-in (`VICTORY_ASYNC_CROSS_COPY=1`, default off): whether
/// `stage_noncarded_conflicts` offloads `CROSS_RING` BAR WC copies onto
/// `victory-take`. Kept opt-in after safehouse cutscene bisect (`#515`/`#519`)
/// flagged a delayed live title-VA read race while title CPU threads run ahead.
pub(super) fn async_cross_copy_on() -> bool {
    crate::asked_for!("VICTORY_ASYNC_CROSS_COPY")
}

static CROSS_COPY_PUBLISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CROSS_COPY_DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CROSS_COPY_LOCK: Mutex<u64> = Mutex::new(0);
static CROSS_COPY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn mark_cross_copied(seq: u64) {
    let mut done = CROSS_COPY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if seq > *done {
        *done = seq;
    }
    CROSS_COPY_DONE.store(*done, Ordering::Release);
    drop(done);
    CROSS_COPY_MOVED.notify_all();
}

/// Enqueues a non-carded `CROSS_RING` upload copy onto `victory-take` so it
/// overlaps `refresh_front` + `run_deferred` off `victory-submit` and CCD1.
pub(super) fn queue_cross_copy_async(base_ptr: usize, on_card: bool, chunks: Vec<(usize, usize, usize)>) {
    if chunks.is_empty() {
        return;
    }
    ensure_take_worker();
    let seq = CROSS_COPY_PUBLISHED.fetch_add(1, Ordering::AcqRel) + 1;
    TAKE_QUEUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(TakeMsg::CrossCopy { seq, base_ptr, on_card, chunks });
    TAKE_WAKE.notify_one();
}

/// Waits until all queued `TakeMsg::CrossCopy` jobs have finished copying into
/// `CROSS_RING` (and executed `_mm_sfence()` for WC BAR buffers).
pub(super) fn wait_cross_copied() {
    let target = CROSS_COPY_PUBLISHED.load(Ordering::Acquire);
    if target == 0 || CROSS_COPY_DONE.load(Ordering::Acquire) >= target {
        return;
    }
    let _waiting = crate::timeline::span("waiting for async cross copy");
    crate::shadow::spin_for(crate::shadow::wait_spin().min(200), || {
        CROSS_COPY_DONE.load(Ordering::Acquire) >= target
    });
    if CROSS_COPY_DONE.load(Ordering::Acquire) < target {
        let mut done = CROSS_COPY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        while *done < target {
            done = CROSS_COPY_MOVED.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Host {
    pub(super) fn queue_cross_copy_async(&self, base_ptr: usize, on_card: bool, chunks: Vec<(usize, usize, usize)>) {
        queue_cross_copy_async(base_ptr, on_card, chunks);
    }

    pub(super) fn wait_cross_copied(&self) {
        wait_cross_copied();
    }
}

pub(super) fn take_worker() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    // SAFETY: this thread's own priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    crate::cores::keep_on_fast_cores("victory-take");
    crate::queue::no_drain_here();
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let msg = {
                let mut q = TAKE_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(msg) = q.pop_front() {
                        break msg;
                    }
                    q = TAKE_WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            match msg {
                TakeMsg::SendTake(job) => {
                    let own = if let Some(host) = host() {
                        let taking = crate::timeline::span("copies in the card's memory: taken (async)");
                        let own = send::take(host, &job.dirty);
                        taking.end();
                        own
                    } else {
                        None
                    };
                    for (shadow, at, bytes) in job.placed {
                        shadow.placed_copy(at, &bytes);
                    }
                    {
                        let (lock, cv) = &*job.result;
                        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(own);
                        cv.notify_all();
                    }
                    mark_send_taken(job.seq);
                }
                TakeMsg::CrossCopy { seq, base_ptr, on_card, chunks } => {
                    let copying = crate::timeline::span("non-carded cross upload copy (async)");
                    for (a, dst_off, len) in chunks {
                        // SAFETY: `base_ptr + dst_off..dst_off + len` lies inside a live
                        // `PooledUpload` held in `cross::Plan::uploads` until `wait_cross_copied`.
                        let dst_ptr = unsafe { (base_ptr as *mut u8).add(dst_off) };
                        if on_card {
                            crate::host::copy_mapped_wc(dst_ptr, a as *const u8, len);
                        } else {
                            crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                        }
                    }
                    if on_card {
                        #[cfg(target_arch = "x86_64")]
                        // SAFETY: `sfence` is guaranteed on all x86-64 CPUs; flushes
                        // Write-Combined BAR store buffers before signaling completion.
                        unsafe { std::arch::x86_64::_mm_sfence() };
                    }
                    copying.end();
                    mark_cross_copied(seq);
                }
            }
        }
    }));
    if ended.is_err() {
        fail(format_args!("the thread running async send::take panicked"));
    }
}

/// What [`Host::submit`] took for copies in the card's memory, for
/// [`Host::card_record`].
pub(super) struct CardTake {
    pub(super) declared: Vec<Declared>,
    pub(super) looked: Vec<crate::picked::Range>,
    pub(super) sent_as: u64,
    pub(super) dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)>,
    pub(super) whole: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    pub(super) own: Option<send::Own>,
    pub(super) prepared_check: Option<PreparedCheck>,
    /// When `Some`, `victory-take` is executing `send::take` in parallel and
    /// `victory-send` joins the result right before `card_record`.
    pub(super) pending_send_take: Option<AsyncSendTake>,
}

/// Whether published submissions (`VICTORY_SUBMIT_SPLIT=1`) defer `send::take`
/// onto `victory-send` (`VICTORY_ASYNC_SEND_TAKE`, default on via `toggled!`).
pub(super) fn async_send_take() -> bool {
    crate::toggled!("VICTORY_ASYNC_SEND_TAKE")
}

pub(super) static TAKE_PUBLISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(super) static TAKE_DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(super) static TAKE_LOCK: Mutex<u64> = Mutex::new(0);
pub(super) static TAKE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

pub(super) fn mark_send_taken(seq: u64) {
    let mut done = TAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if seq > *done {
        *done = seq;
    }
    TAKE_DONE.store(*done, Ordering::Release);
    drop(done);
    TAKE_MOVED.notify_all();
}

/// Waits until `victory-send` has finished reading `Card::staging` for every
/// published submission whose `send::take` was deferred asynchronously.
pub(super) fn wait_send_taken() {
    let target = TAKE_PUBLISHED.load(Ordering::Acquire);
    if target == 0 || TAKE_DONE.load(Ordering::Acquire) >= target {
        return;
    }
    let prof = crate::watch::prof_refresh();
    let t = prof.then(std::time::Instant::now);
    let _waiting = crate::timeline::span("waiting for async send::take");
    crate::shadow::spin_for(crate::shadow::wait_spin().min(200), || {
        TAKE_DONE.load(Ordering::Acquire) >= target
    });
    if TAKE_DONE.load(Ordering::Acquire) < target {
        let mut done = TAKE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        while *done < target {
            done = TAKE_MOVED.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
    if let Some(t) = t {
        SUBMIT_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

/// Hand-off slot allowing `victory-send` (`VICTORY_SUBMIT_SPLIT=1`) to record
/// pooled prelude command lists in parallel with `card_record` off the
/// `victory-submit` critical path, while [`Flight`] retains ownership of the
/// underlying `Prelude` allocators/lists until the flight's GPU fence lands.
pub(super) struct PreludeSlot(pub(super) std::sync::Arc<Mutex<Vec<(Prelude, u64)>>>);

/// Resources owned by [`Flight`] for off-line recorded preludes until landing.
pub(super) struct PreludeWork {
    pub(super) recorded: std::sync::Arc<Mutex<Vec<(Prelude, u64)>>>,
}

// SAFETY: `Prelude` COM objects are free-threaded and recycled only after the
// owning flight's GPU fence completes.
unsafe impl Send for PreludeWork {}

pub(super) fn prepare_preludes() -> (PreludeWork, PreludeSlot) {
    let recorded = std::sync::Arc::new(Mutex::new(Vec::new()));
    let slot = PreludeSlot(std::sync::Arc::clone(&recorded));
    (PreludeWork { recorded }, slot)
}

pub(super) fn give_back_preludes(work: PreludeWork) {
    let items = std::mem::take(&mut *work.recorded.lock().unwrap_or_else(|e| e.into_inner()));
    if items.is_empty() {
        return;
    }
    let mut dropped = 0u64;
    {
        let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
        for prelude in items {
            crate::cardmeter::cancel_list(&(prelude.0).1);
            if kept.len() < PRELUDES_KEPT {
                kept.push(prelude);
            } else {
                drop(prelude);
                dropped += 1;
            }
        }
    }
    if dropped > 0 {
        PRELUDES_ALIVE.fetch_sub(dropped, Ordering::Relaxed);
    }
}

/// Records one self-contained [`PreludePlan`] into a pooled `(Prelude, u64)`
/// command allocator/list taken from [`PRELUDES`] (never touching `&HostList`).
pub(super) fn record_prelude_pooled(plan: &PreludePlan, wbi_list: u32) -> Option<(ID3D12CommandList, (Prelude, u64), u32)> {
    #[cfg(not(feature = "diagnostics"))]
    let _ = wbi_list;
    let kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop();
    let Some(((mut allocator, list), mut made)) =
        kept.or_else(|| host().and_then(|h| h.make_prelude()).map(|p| (p, now_ms())))
    else {
        fail(format_args!("no host list for a state prelude"));
    };
    let old_alloc = allocator_refresh(&mut allocator, &mut made, &ALLOCATOR_TRIMS[1]);
    // SAFETY: the prelude is not executing; all textures referenced by `plan`
    // are kept alive by `plan._keep`, `plan.syncs`, `plan.uploads`.
    let recorded = unsafe {
        (if old_alloc.is_some() { Ok(()) } else { allocator.Reset() }).and_then(|()| {
            crate::cardmeter::cancel_list(&list);
            list.Reset(&allocator, None)?;
            drop(old_alloc);
            #[cfg(feature = "diagnostics")]
            let wbi_tok = wbi::begin_standalone(&list, || {
                format!(
                    "prelude(L{wbi_list}) alias={} to_copy={} syncs={} up={} bar={}",
                    plan.aliasing.len(),
                    plan.to_copy.len(),
                    plan.syncs.len(),
                    plan.uploads.len(),
                    plan.barriers.len(),
                )
            });
            if !plan.aliasing.is_empty() {
                crate::barstat::rb(&list, &plan.aliasing);
            }
            if !plan.to_copy.is_empty() {
                crate::barstat::rb(&list, &plan.to_copy);
            }
            if !plan.enhanced_to_copy.is_empty() {
                crate::barriers::record_textures(&list, &plan.enhanced_to_copy);
            }
            for (depth, twin, colour) in &plan.syncs {
                record_twin_copy(&list, &depth.texture, twin, *colour);
            }
            for (upload, _) in &plan.uploads {
                upload.record(&list);
            }
            if !plan.barriers.is_empty() {
                crate::barstat::rb(&list, &plan.barriers);
            }
            if !plan.enhanced_barriers.is_empty() {
                crate::barriers::record_textures(&list, &plan.enhanced_barriers);
            }
            #[cfg(feature = "diagnostics")]
            wbi::end_standalone(&list, wbi_tok, "prelude");
            list.Close()?;
            #[cfg(feature = "diagnostics")]
            {
                Ok(wbi_tok.0)
            }
            #[cfg(not(feature = "diagnostics"))]
            {
                Ok(0u32)
            }
        })
    };
    let wbi_seq = match recorded {
        Ok(seq) => seq,
        Err(e) => fail(format_args!("a host state prelude did not record ({e})")),
    };
    let cl = list.cast().ok()?;
    Some((cl, ((allocator, list), made), wbi_seq))
}

/// Parallel worker pool (`victory-prelude-0..3`) used by `victory-send` to
/// record pooled prelude command lists, `card_steps` `OwnRecord`, and
/// `cross::record_into` concurrently with `card_record`.
pub(super) struct PooledPreludeOut(pub(super) ID3D12CommandList, pub(super) (Prelude, u64), pub(super) u32);
// SAFETY: D3D12 COM objects are free-threaded.
unsafe impl Send for PooledPreludeOut {}

pub(super) struct PooledCrossOut(pub(super) ID3D12CommandList);
// SAFETY: D3D12 COM objects are free-threaded.
unsafe impl Send for PooledCrossOut {}

pub(super) struct PooledCrossJob {
    pub(super) ops: Vec<cross::CrossOp>,
    pub(super) uploads: Vec<cross::PreUpload>,
    pub(super) slot: cross::CrossSlot,
}
// SAFETY: all contained D3D12 resources, `Arc<Shadow>`, and `CrossSlot` are
// constructed on `victory-submit` and consumed exclusively by one send worker
// before `ExecuteCommandLists`.
unsafe impl Send for PooledCrossJob {}

pub(super) struct PooledPreludeState {
    pub(super) asked: u64,
    pub(super) done_workers: usize,
    pub(super) spawned_workers: usize,
    pub(super) jobs: Vec<(u32, PreludePlan)>,
    pub(super) results: Vec<Option<PooledPreludeOut>>,
    pub(super) jobs_ptr: usize,
    pub(super) jobs_len: usize,
    pub(super) results_ptr: usize,
}
// SAFETY: `jobs_ptr`/`results_ptr` point into `jobs`/`results` held alive
// until every spawned worker increments `done_workers` for this batch.
unsafe impl Send for PooledPreludeState {}

pub(super) static POOLED_PRELUDE_WORKER: (Mutex<PooledPreludeState>, std::sync::Condvar) = (
    Mutex::new(PooledPreludeState {
        asked: 0,
        done_workers: 0,
        spawned_workers: 0,
        jobs: Vec::new(),
        results: Vec::new(),
        jobs_ptr: 0,
        jobs_len: 0,
        results_ptr: 0,
    }),
    std::sync::Condvar::new(),
);
pub(super) static POOLED_PRELUDE_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub(super) static POOLED_HAS_OWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(super) static POOLED_OWN_JOB: Mutex<Option<card_steps::OwnRecord>> = Mutex::new(None);
pub(super) static POOLED_HAS_CROSS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(super) static POOLED_CROSS_JOB: Mutex<Option<PooledCrossJob>> = Mutex::new(None);
pub(super) static POOLED_CROSS_OUT: Mutex<Option<PooledCrossOut>> = Mutex::new(None);
pub(super) static POOLED_PRELUDE_STARTED: std::sync::Once = std::sync::Once::new();
pub(super) static POOLED_PRELUDE_THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// # Safety
/// `jobs_ptr` and `results_ptr` must remain valid and unaliased for `jobs_len`
/// elements until all workers complete this batch.
pub(super) unsafe fn run_pooled_prelude_batch(jobs_ptr: usize, jobs_len: usize, results_ptr: usize) {
    if POOLED_HAS_OWN.swap(false, Ordering::AcqRel)
        && let Some(own_rec) = POOLED_OWN_JOB.lock().unwrap_or_else(|e| e.into_inner()).take()
    {
        own_rec.record();
    }
    if POOLED_HAS_CROSS.swap(false, Ordering::AcqRel)
        && let Some(job) = POOLED_CROSS_JOB.lock().unwrap_or_else(|e| e.into_inner()).take()
        && let Some(host) = host()
        && let Some(cl) = cross::record_into(host, &job.ops, job.uploads, job.slot)
    {
        *POOLED_CROSS_OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(PooledCrossOut(cl));
    }
    loop {
        let idx = POOLED_PRELUDE_NEXT.fetch_add(1, Ordering::AcqRel);
        if idx >= jobs_len {
            break;
        }
        // SAFETY: `idx < jobs_len`; immutable for the batch, claimed once.
        let (wbi_list, plan) = unsafe { &*(jobs_ptr as *const (u32, PreludePlan)).add(idx) };
        let out = record_prelude_pooled(plan, *wbi_list).map(|(cl, p, seq)| PooledPreludeOut(cl, p, seq));
        // SAFETY: exclusive write to slot `idx`.
        unsafe { *(results_ptr as *mut Option<PooledPreludeOut>).add(idx) = out };
    }
}

pub(super) struct PooledPreludeFlight {
    pub(super) jobs_ptr: usize,
    pub(super) jobs_len: usize,
    pub(super) results_ptr: usize,
    pub(super) slots: Vec<usize>,
    pub(super) joined: bool,
}

impl PooledPreludeFlight {
    #[allow(clippy::result_large_err)]
    pub(super) fn start(
        prelude_jobs: Vec<(usize, u32, PreludePlan)>,
        own_record: Option<card_steps::OwnRecord>,
        cross_job: Option<PooledCrossJob>,
    ) -> Result<Self, (Vec<(usize, u32, PreludePlan)>, Option<card_steps::OwnRecord>, Option<PooledCrossJob>)> {
        const WORKERS: usize = 4;
        POOLED_PRELUDE_STARTED.call_once(|| {
            let mut spawned = 0usize;
            for wid in 0..WORKERS {
                let name = format!("victory-prelude-{wid}");
                let ok = std::thread::Builder::new()
                    .name(name.clone())
                    .spawn(move || {
                        crate::cores::keep_helper_on_fast_cores(&name);
                        let mut priority = crate::cores::Priority::new();
                        let mut seen = 0u64;
                        loop {
                            let (jp, jl, rp) = {
                                let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                                while st.asked == seen {
                                    st = POOLED_PRELUDE_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
                                }
                                seen = st.asked;
                                (st.jobs_ptr, st.jobs_len, st.results_ptr)
                            };
                            priority.keep();
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                // SAFETY: buffers stay pinned until every worker signals `done_workers`.
                                unsafe { run_pooled_prelude_batch(jp, jl, rp) };
                            }));
                            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                            st.done_workers += 1;
                            if st.done_workers >= st.spawned_workers {
                                POOLED_PRELUDE_WORKER.1.notify_all();
                            }
                        }
                    })
                    .is_ok();
                if ok {
                    spawned += 1;
                }
            }
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            st.spawned_workers = spawned;
            POOLED_PRELUDE_THREAD.store(spawned > 0, Ordering::Release);
        });
        if !POOLED_PRELUDE_THREAD.load(Ordering::Acquire) {
            return Err((prelude_jobs, own_record, cross_job));
        }
        if let Some(own) = own_record {
            *POOLED_OWN_JOB.lock().unwrap_or_else(|e| e.into_inner()) = Some(own);
            POOLED_HAS_OWN.store(true, Ordering::Release);
        } else {
            POOLED_HAS_OWN.store(false, Ordering::Release);
        }
        *POOLED_CROSS_OUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(cross) = cross_job {
            *POOLED_CROSS_JOB.lock().unwrap_or_else(|e| e.into_inner()) = Some(cross);
            POOLED_HAS_CROSS.store(true, Ordering::Release);
        } else {
            POOLED_HAS_CROSS.store(false, Ordering::Release);
        }
        let mut slots = Vec::with_capacity(prelude_jobs.len());
        let (jobs_ptr, jobs_len, results_ptr) = {
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            st.jobs.clear();
            st.results.clear();
            st.jobs.reserve(prelude_jobs.len());
            st.results.resize_with(prelude_jobs.len(), || None);
            for (slot, wbi_list, plan) in prelude_jobs {
                slots.push(slot);
                st.jobs.push((wbi_list, plan));
            }
            let jp = st.jobs.as_ptr() as usize;
            let jl = st.jobs.len();
            let rp = st.results.as_mut_ptr() as usize;
            st.jobs_ptr = jp;
            st.jobs_len = jl;
            st.results_ptr = rp;
            st.done_workers = 0;
            POOLED_PRELUDE_NEXT.store(0, Ordering::Release);
            st.asked += 1;
            POOLED_PRELUDE_WORKER.1.notify_all();
            (jp, jl, rp)
        };
        Ok(Self {
            jobs_ptr,
            jobs_len,
            results_ptr,
            slots,
            joined: false,
        })
    }

    pub(super) fn wait_workers(&mut self) {
        if self.joined {
            return;
        }
        let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
        while st.done_workers < st.spawned_workers {
            st = POOLED_PRELUDE_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        self.joined = true;
    }

    pub(super) fn finish(
        mut self,
        lists: &mut [Option<ID3D12CommandList>],
        #[cfg(feature = "diagnostics")] list_seqs: &mut [u32],
        slot_out: Option<PreludeSlot>,
    ) -> Option<ID3D12CommandList> {
        // SAFETY: batch buffers stay pinned inside `POOLED_PRELUDE_WORKER` until `wait_workers`.
        unsafe { run_pooled_prelude_batch(self.jobs_ptr, self.jobs_len, self.results_ptr) };
        self.wait_workers();
        let mut owned = Vec::with_capacity(self.slots.len());
        {
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            for (idx, &slot) in self.slots.iter().enumerate() {
                if let Some(PooledPreludeOut(prelude, alloc, prelude_wbi)) =
                    st.results.get_mut(idx).and_then(Option::take)
                {
                    lists[slot] = Some(prelude);
                    owned.push(alloc);
                    #[cfg(feature = "diagnostics")]
                    if wbi_trace_on() {
                        list_seqs[slot] = prelude_wbi;
                    }
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = prelude_wbi;
                }
            }
            st.jobs.clear();
            st.results.clear();
        }
        if let Some(slot) = slot_out {
            *slot.0.lock().unwrap_or_else(|e| e.into_inner()) = owned;
        }
        POOLED_CROSS_OUT.lock().unwrap_or_else(|e| e.into_inner()).take().map(|out| out.0)
    }
}

impl Drop for PooledPreludeFlight {
    fn drop(&mut self) {
        if !self.joined {
            // SAFETY: batch buffers stay pinned inside `POOLED_PRELUDE_WORKER` until `wait_workers`.
            unsafe { run_pooled_prelude_batch(self.jobs_ptr, self.jobs_len, self.results_ptr) };
            self.wait_workers();
            let mut st = POOLED_PRELUDE_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            st.jobs.clear();
            st.results.clear();
        }
    }
}

/// A published submission ([`split_send`]), for [`sender`].
pub(super) struct Handoff {
    /// Its number among the submissions started, and its fence value.
    pub(super) number: u64,
    pub(super) fence: u64,
    /// True when this submission runs its guest command lists on the dedicated
    /// `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue (`VICTORY_ASYNC_COMPUTE=1`).
    pub(super) is_compute: bool,
    /// Compute-queue fence value signalled after `compute_lists` (`0` when direct-only).
    pub(super) compute_fence: u64,
    /// Compute-queue fence value `host.queue` must `Wait()` on before running
    /// this Direct handoff (`0` when no in-flight compute overlap exists).
    pub(super) direct_wait_compute: u64,
    /// Compute-queue command lists executed on `host.compute_queue` after
    /// `host.queue.Signal(&host.fence, h.fence)` -> `compute_queue.Wait`.
    pub(super) compute_lists: Vec<Option<ID3D12CommandList>>,
    pub(super) lists: Vec<Option<ID3D12CommandList>>,
    /// Where each run's lists begin in `lists`, and the runs at which
    /// another part begins.
    pub(super) firsts: Vec<usize>,
    pub(super) parts: Vec<usize>,
    /// Planned texture-state preludes recorded in parallel by `victory-send`
    /// while `card_record` runs, eliminating `prel` wait on `victory-submit`.
    pub(super) prelude_jobs: Vec<(usize, u32, PreludePlan)>,
    /// Ownership slot populated by `victory-send` with pooled prelude allocators.
    pub(super) prelude_slot: Option<PreludeSlot>,
    /// Cross-shadow GPU copy ops recorded by `victory-send` off the submit path.
    pub(super) cross_ops: Vec<cross::CrossOp>,
    /// Transient upload copies replacing CPU refreshes on conflicting non-carded buffers.
    pub(super) cross_uploads: Vec<cross::PreUpload>,
    /// Ownership slot populated by `victory-send` when recording `cross_ops`.
    pub(super) cross_slot: Option<cross::CrossSlot>,
    /// Mid-submission spliced cross-shadow batches `(before_run_idx, ops, slot)`
    /// recorded by `victory-send` and inserted before `h.firsts[before_run_idx]`.
    pub(super) mid_cross: Vec<(usize, Vec<cross::CrossOp>, cross::CrossSlot)>,
    pub(super) take: Option<CardTake>,
    pub(super) flown: bool,
    pub(super) heaps: crate::descriptor::SyncedHeaps,
    /// The slots its steps on the card fill ([`off_line`]).
    pub(super) slots: Option<card_steps::Slots>,
    /// Deferred D3D12 command recording for `card_steps` `own.list` on `victory-send`.
    pub(super) own_record: Option<card_steps::OwnRecord>,
    /// Hudless copy IDs recorded in this submission, bound to `h.fence` only
    /// AFTER `ExecuteCommandLists` + `Signal` succeeds (`P0-1 / A7`).
    pub(super) hudless_ids: Vec<u64>,
    /// Per-list diagnostic labels aligned with `lists` (`VICTORY_WBI_TRACE=1`).
    #[cfg(feature = "diagnostics")]
    pub(super) list_tags: Vec<String>,
    /// Per-list WBI list sequence numbers aligned with `lists` (`VICTORY_WBI_TRACE=1`).
    #[cfg(feature = "diagnostics")]
    pub(super) list_seqs: Vec<u32>,
    /// Per-list recorded WBI ops aligned with `lists` (`VICTORY_WBI_SYNC=1/submit`).
    #[cfg(feature = "diagnostics")]
    pub(super) list_ops: Vec<Option<Vec<String>>>,
}

// SAFETY: D3D12 objects are free-threaded; a handoff is touched by the
// thread that publishes it and then by the sender alone.
unsafe impl Send for Handoff {}

pub(super) enum SendItem {
    Submit(Box<Handoff>),
    Present {
        number: u64,
        fence: u64,
        run: Box<dyn FnOnce() + Send>,
    },
}

/// With [`split_send`]: the submissions and presents published and not taken
/// by [`sender`] yet, oldest first; how many were published, and how many sent.
pub(super) static SENDS: Mutex<(std::collections::VecDeque<SendItem>, u64, u64)> =
    Mutex::new((std::collections::VecDeque::new(), 0, 0));
pub(super) static SENDS_MOVED: std::sync::Condvar = std::sync::Condvar::new();
/// In-flight async presents queued or running on `victory-send` (`VICTORY_ASYNC_PRESENT`).
pub(super) static SENDS_PRESENTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Ready presenter configuration `(width, height, format_raw, has_composer)` published
/// after swap-chain init/resize so `async_present_enabled_for` only offloads steady-state
/// frames that will never create/resize the swap chain or call `settle_now`.
pub(super) static READY_PRESENT: [std::sync::atomic::AtomicU32; 4] = [const { std::sync::atomic::AtomicU32::new(0) }; 4];

thread_local! {
    /// True while running on `victory-send` so direct present submission skips
    /// `wait_sent()` (all prior `Handoff`s are already on the host queue in order).
    pub(super) static IN_SENDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Pre-reserved `(flight_number, fence_value)` allocated under `host.submitted`
    /// in exact `SENDS` FIFO order when `victory-submit` published this async present.
    pub(super) static SENDER_PRESENT_TICKET: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// Since the last frame-rate line, of [`sender`]: submissions sent,
/// microseconds it worked, of them waiting for landings; microseconds other
/// submissions waited for it ([`wait_sent`]).
pub(super) static SEND_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

pub(super) fn ensure_sender_started() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-send".into()).spawn(sender) {
            fail(format_args!("no thread to send prepared submissions (VICTORY_SUBMIT_SPLIT): {e}"));
        }
        tracing::info!("submissions are sent by a thread of their own, the next one prepared meanwhile (VICTORY_SUBMIT_SPLIT)");
    });
}

/// A submission is published ([`split_send`]): the sender sends it.
pub(super) fn publish(handoff: Box<Handoff>) {
    ensure_sender_started();
    EVER_PUBLISHED.store(true, Ordering::Relaxed);
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    sends.0.push_back(SendItem::Submit(handoff));
    sends.1 += 1;
    drop(sends);
    SENDS_MOVED.notify_all();
}

/// Dual counters returned by present-copy submission (`P0-A8`):
/// - `flight_number` tracks logical landing order (`FINISHED` / `p.ahead` reuse);
/// - `direct_fence` tracks the actual `host.fence` value on `host.queue`
///   (for GPU-fence consumers like `GpuRecorder` and `sampled::sent`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PresentSubmission {
    pub(super) flight_number: u64,
    pub(super) direct_fence: u64,
}

/// Opt-in switch enabling async DLSS-G Present handoff onto `victory-send`
/// (`VICTORY_ASYNC_PRESENT_FG=1`; default OFF until A/B verified).
pub(crate) fn async_present_fg_on() -> bool {
    crate::asked_for!("VICTORY_ASYNC_PRESENT_FG")
}

/// Independent opt-in switch skipping `send_present_pace` under DLSS-G
/// (`VICTORY_ASYNC_PRESENT_FG_SKIP_PACE=1`; decoupled from async Present A/B).
pub(crate) fn async_present_fg_skip_pace_on() -> bool {
    crate::asked_for!("VICTORY_ASYNC_PRESENT_FG_SKIP_PACE")
}

fn gpu_record_configured() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_GPU_RECORD")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty())
    })
}

/// Maximum number of concurrent in-flight async Presents on `victory-send`:
/// `1` when DLSS-G is active (prevents overlapping FG present tokens/slots),
/// `2` without FG.
#[inline]
pub(super) fn max_inflight_async_presents(dlss_fg: bool) -> usize {
    if dlss_fg { 1 } else { 2 }
}

/// Pure gating matrix for [`async_present_enabled_for`] (shared with Tier 1 tests).
#[derive(Clone, Copy, Debug)]
pub(super) struct AsyncPresentGate {
    pub(super) split_send: bool,
    pub(super) late_free_present: bool,
    pub(super) async_present_on: bool,
    pub(super) dlss_fg: bool,
    pub(super) fsr_fg: bool,
    pub(super) async_present_fg_on: bool,
    pub(super) async_compute_on: bool,
    pub(super) gpu_record_on: bool,
    pub(super) sampled_marks_on: bool,
    pub(super) screenshot_pending: bool,
}

pub(super) fn async_present_policy(g: AsyncPresentGate) -> bool {
    if !g.split_send || !g.late_free_present || !g.async_present_on || g.screenshot_pending {
        return false;
    }
    // FSR 3 / FSR 4 always stay strictly synchronous.
    if g.fsr_fg {
        return false;
    }
    if g.dlss_fg {
        // Opt-in async DLSS-G (`VICTORY_ASYNC_PRESENT_FG=1`), explicitly
        // excluding async compute (`P0-A3`/`P0-A4`) and prudently gating off
        // GPU recording / `sampled` readbacks (`P0-A8`) until verified.
        return g.async_present_fg_on
            && !g.async_compute_on
            && !g.gpu_record_on
            && !g.sampled_marks_on;
    }
    true
}

/// Whether async Present handoff onto `victory-send` is safe for this frame:
/// active only when `VICTORY_SUBMIT_SPLIT`, `late_free_present`, and
/// `VICTORY_ASYNC_PRESENT` are on, frame generation policy allows it (non-FG
/// or opt-in `VICTORY_ASYNC_PRESENT_FG=1` for DLSS-G without async compute /
/// GPU recording / sampled readbacks; FSR 3/4 stays synchronous), readbacks
/// are off, and the swap chain (plus composer if needed) already matches this
/// texture's dimensions and format so `present_placed_with` never resizes or
/// calls `settle_now`.
pub(crate) fn async_present_enabled_for(
    texture: &ID3D12Resource,
    has_overlay: bool,
    placement_whole: bool,
    frame: u64,
) -> bool {
    let gate = AsyncPresentGate {
        split_send: split_send(),
        late_free_present: late_free_present(),
        async_present_on: crate::toggled!("VICTORY_ASYNC_PRESENT"),
        dlss_fg: crate::streamline::dlss_fg_active(),
        fsr_fg: crate::streamline::fsr_fg_active(),
        async_present_fg_on: async_present_fg_on(),
        async_compute_on: async_compute_enabled(),
        gpu_record_on: gpu_record_configured(),
        sampled_marks_on: victory_shader::emit::sampled_marks_on(),
        screenshot_pending: crate::screenshot::pending(),
    };
    if gate.dlss_fg && gate.async_present_fg_on && gate.async_compute_on {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "VICTORY_ASYNC_PRESENT_FG=1 disabled while VICTORY_ASYNC_COMPUTE is active (safety gate)"
            );
        }
    }
    if !async_present_policy(gate) {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if (crate::capture::wanted(frame) && !crate::capture::ahead()) || crate::capture::listed(frame) {
        return false;
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = frame;
    #[cfg(test)]
    if present_seen::wanted() {
        return false;
    }
    let rw = READY_PRESENT[0].load(Ordering::Acquire);
    let rh = READY_PRESENT[1].load(Ordering::Acquire);
    let rf = READY_PRESENT[2].load(Ordering::Acquire);
    let rc = READY_PRESENT[3].load(Ordering::Acquire);
    if rw == 0 || rh == 0 {
        return false;
    }
    // SAFETY: a live texture resource.
    let desc = unsafe { texture.GetDesc() };
    let needs_compose = has_overlay || !placement_whole;
    let base_view = crate::compose::view(&desc);
    let single = !needs_compose && swap_format(desc.Format).is_none();
    let Some(format) = swap_format(desc.Format).or((needs_compose || single).then_some(DXGI_FORMAT_R16G16B16A16_FLOAT))
    else {
        return false;
    };
    let composer_ok = !needs_compose || (base_view.is_some() && (rc & 1) != 0);
    let single_ok = !single || (base_view.is_some() && (rc & 2) != 0);
    // `P1-9 (A1)`: require pre-allocated `ahead` lists ready (`rc & 4 != 0`)
    // before claiming async Present readiness.
    let ahead_ok = (rc & 4) != 0;
    desc.Width as u32 == rw && desc.Height == rh && format.0 as u32 == rf && composer_ok && single_ok && ahead_ok
}

/// Publishes a steady-state frame Present onto `victory-send` behind all prior
/// published submissions, reserving its monotonic fence value and `line()`
/// flight under `host.submitted` in exact `SENDS` FIFO order so `victory-send`
/// never signals out of order against subsequent Frame N+1 submissions.
pub(crate) fn publish_present(run: impl FnOnce() + Send + 'static) {
    let Some(host) = host() else {
        run();
        return;
    };
    late_threads();
    ensure_sender_started();
    EVER_PUBLISHED.store(true, Ordering::Relaxed);
    // Bound in-flight async presents BEFORE acquiring `host.submitted`:
    // capped at `1` when DLSS-G is active (`2` without FG).
    let max_presents = max_inflight_async_presents(crate::streamline::dlss_fg_active());
    if SENDS_PRESENTS.load(Ordering::Acquire) >= max_presents {
        let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
        while SENDS_PRESENTS.load(Ordering::Acquire) >= max_presents {
            sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
        }
    }
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    *submitted += 1;
    let fence = *submitted;
    crate::hang_watch::note_direct_fence_sent(fence);
    let number = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
    {
        let mut line = line();
        let Line { line: items, lists: flying, target, .. } = &mut *line;
        *flying += 1;
        crate::hang_watch::set_flights_in_air(*flying);
        *target = fence;
        items.push(Late::Run(Flight {
            number,
            fence,
            compute_fence: 0,
            lists: Vec::new(),
            order: Vec::new(),
            card: None,
            back: Vec::new(),
            own: None,
            cross: None,
            mid_cross: Vec::new(),
            preludes: None,
            noncarded_reads: cross::empty_noncarded_reads(),
            back_copy_ranges: Vec::new(),
            texture_back_ranges: Vec::new(),
        }));
    }
    LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
    {
        let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
        SENDS_PRESENTS.fetch_add(1, Ordering::AcqRel);
        sends.0.push_back(SendItem::Present { number, fence, run: Box::new(run) });
        sends.1 += 1;
    }
    drop(submitted);
    SENDS_MOVED.notify_all();
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
}

/// Non-panicking GPU fence wait (`P0-2 / A4/A7`): returns `true` ONLY when
/// `fence` has confirmed `completed >= target` or the D3D12 device is removed
/// (`completed == u64::MAX` / `GetDeviceRemovedReason().is_err()`). Returns
/// `false` on any event creation, `SetEventOnCompletion`, or wait failure so
/// callers keep GPU-referenced resources alive instead of dropping prematurely.
pub(crate) fn wait_fence_on_host(fence: &ID3D12Fence, target: u64, context: &str) -> bool {
    if target == 0 {
        return true;
    }
    if target == u64::MAX {
        return false;
    }
    // SAFETY: plain completion query on a live COM-refcounted `ID3D12Fence`.
    let completed = unsafe { fence.GetCompletedValue() };
    if completed == u64::MAX || completed >= target {
        return true;
    }
    // SAFETY: plain Win32 auto-reset event created for the duration of this wait.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        tracing::warn!(context, target, "wait_fence_on_host: CreateEventW failed; retaining resources");
        return false;
    };
    // SAFETY: `fence` is live and `event` is our own handle, closed on every exit.
    let set_res = unsafe { fence.SetEventOnCompletion(target, event) };
    if let Err(e) = set_res {
        // SAFETY: valid local event handle.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
        let removed = host().is_some_and(|h| {
            // SAFETY: plain device-removal query on live device.
            unsafe { h.device.GetDeviceRemovedReason() }.is_err()
        });
        tracing::warn!(context, target, error = %e, removed, "wait_fence_on_host: SetEventOnCompletion failed");
        return removed;
    }
    // SAFETY: `event` is live and armed by `SetEventOnCompletion`.
    let status = unsafe { wait_event_watchdog(host().map(|h| &h.device), event, context) };
    // SAFETY: valid local event handle.
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(event);
    }
    if status != WAIT_OBJECT_0 {
        tracing::warn!(context, target, ?status, "wait_fence_on_host: wait failed; retaining resources");
        return false;
    }
    // SAFETY: plain completion query on live fence.
    let after = unsafe { fence.GetCompletedValue() };
    after == u64::MAX || after >= target
}

/// Waits until the host direct queue fence reaches `target` (`P0-2 / A4/A7`).
/// Returns `false` if `host` is unavailable, `target == u64::MAX`, or waiting fails.
pub(crate) fn wait_direct_fence(target: u64, context: &str) -> bool {
    if target == 0 {
        return true;
    }
    if target == u64::MAX {
        return false;
    }
    let Some(host) = host() else {
        return false;
    };
    if host.fence_reached(target) {
        return true;
    }
    wait_fence_on_host(&host.fence, target, context)
}

/// Conservatively issues a fresh post-Present `Signal` on `host.queue` and
/// waits for THAT fence to complete (`P0-2 / A4/A7`), on **any** thread
/// (`victory-send` or non-sender threads). Returns `true` ONLY when that fresh
/// post-Present fence confirmed completion or the device is removed; returns
/// `false` on any fence-creation, `Signal`, or wait failure so callers retain
/// GPU-referenced resources rather than dropping them prematurely.
pub(crate) fn wait_direct_queue_idle(context: &str) -> bool {
    let Some(host) = host() else {
        return false;
    };
    static IDLE_FENCE: OnceLock<Option<ID3D12Fence>> = OnceLock::new();
    static IDLE_VAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let fence = IDLE_FENCE.get_or_init(|| {
        // SAFETY: live D3D12 device creating a dedicated fence for post-Present queue drain.
        unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok() }
    });
    let Some(fence) = fence.as_ref() else {
        tracing::warn!(context, "wait_direct_queue_idle: CreateFence failed; retaining resources");
        return false;
    };
    let (next, sig_res) = if IN_SENDER.get() {
        let next = IDLE_VAL.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: `victory-send` is the sole executor on `host.queue` while
        // processing a `SendItem::Present`; `fence` lives for `'static`.
        let res = unsafe { host.queue.Signal(fence, next) };
        (next, res)
    } else {
        wait_published_sent();
        let _submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
        let next = IDLE_VAL.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: `host.submitted` serializes direct-queue `Signal` on non-sender
        // threads after `wait_published_sent()` drained `victory-send`; released
        // before waiting below.
        let res = unsafe { host.queue.Signal(fence, next) };
        (next, res)
    };
    if let Err(e) = sig_res {
        // SAFETY: plain device-removal query on live device.
        let removed = unsafe { host.device.GetDeviceRemovedReason() }.is_err();
        tracing::warn!(context, next, error = %e, removed, "wait_direct_queue_idle: queue.Signal failed");
        return removed;
    }
    wait_fence_on_host(fence, next, context)
}

/// Waits until `victory-send` has finished every published submission and present.
pub(crate) fn wait_published_sent() {
    if !IN_SENDER.get() {
        wait_sent();
    }
}

/// Whether anything was ever published ([`publish`]); until then
/// [`wait_sent`] has nothing to wait for and does not take [`SENDS`], so a run
/// without `VICTORY_SUBMIT_SPLIT` never touches it.
pub(super) static EVER_PUBLISHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Highest monotonic `host.fence` value already signalled on `host.queue`.
/// Updated with `Release` immediately after every `queue.Signal(&self.fence, v)`.
pub(super) static LAST_SENT_FENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// When `victory-submit` is blocked in [`wait_sent_fence`] waiting for a
/// published submission's fence to be signalled on `host.queue`, holds that
/// target fence so [`sender`]'s `VICTORY_SEND_PRESENT_PACE` loop aborts its
/// sleep immediately instead of stalling `cross_noncarded` behind a paced Present.
pub(super) static SUBMIT_WAITING_FENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct SubmitWaitGuard;

impl Drop for SubmitWaitGuard {
    #[inline]
    fn drop(&mut self) {
        SUBMIT_WAITING_FENCE.store(0, Ordering::Release);
    }
}

/// Records that `fence` has been signalled on `host.queue`.
#[inline]
pub(super) fn note_sent_fence(fence: u64) {
    LAST_SENT_FENCE.fetch_max(fence, Ordering::Release);
}

/// Whether `send_present_pace` should abort its sleep immediately because
/// `victory-submit` is blocked in [`wait_sent_fence`] waiting for a fence that
/// has not yet been signalled on `host.queue`.
#[inline]
pub(super) fn should_abort_send_pace(waiting_fence: u64, last_sent_fence: u64) -> bool {
    waiting_fence != 0 && last_sent_fence < waiting_fence
}

/// Waits until [`sender`] has sent every submission published so far.
pub(super) fn wait_sent() {
    // (Set by the thread that publishes, under the submission lock, which
    // every caller of this holds: never missed by one that must wait.)
    if !EVER_PUBLISHED.load(Ordering::Relaxed) || IN_SENDER.get() {
        return;
    }
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    if sends.1 == sends.2 {
        return;
    }
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for published submissions to be sent");
    while sends.1 != sends.2 {
        sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
    }
    SEND_STATS[3].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Waits until `host.fence` has been signalled up to at least `wait_val` on
/// `host.queue`. Lock-free when `LAST_SENT_FENCE >= wait_val`, and signals
/// [`SUBMIT_WAITING_FENCE`] when blocking so `VICTORY_SEND_PRESENT_PACE` aborts
/// its sleep immediately instead of stalling `cross_noncarded` behind a Present.
pub(super) fn wait_sent_fence(wait_val: u64) {
    if wait_val == 0
        || !EVER_PUBLISHED.load(Ordering::Relaxed)
        || IN_SENDER.get()
        || LAST_SENT_FENCE.load(Ordering::Acquire) >= wait_val
    {
        return;
    }
    SUBMIT_WAITING_FENCE.store(wait_val, Ordering::Release);
    let _guard = SubmitWaitGuard;
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    if LAST_SENT_FENCE.load(Ordering::Acquire) >= wait_val || sends.1 == sends.2 {
        return;
    }
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for published fence to be sent");
    while LAST_SENT_FENCE.load(Ordering::Acquire) < wait_val && sends.1 != sends.2 {
        sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
    }
    SEND_STATS[3].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Pre-recorded half of a [`Handoff`] produced by `Host::prepare_published`
/// while `victory-send` paces a preceding `SendItem::Present`, ready for
/// immediate `Host::execute_prepared` right after `DXGI::Present` returns.
pub(super) struct PreparedHandoff {
    pub(super) h: Handoff,
    pub(super) check_cut: Option<usize>,
    pub(super) began: std::time::Instant,
    pub(super) split: Split,
    pub(super) sync_meter: Option<crate::cardmeter::PendingSubmit>,
}

/// Whether adaptive inter-present pacing runs on `victory-send` right before
/// `DXGI::Present` (`VICTORY_SEND_PRESENT_PACE`, default ON), decoupling
/// `victory-submit` so Frame N+1 Wave 1 prepares in parallel while the GPU
/// finishes Frame N, and gating strictly on actual 3D GPU completion
/// (`host.fence.GetCompletedValue()`) rather than `victory-relay` DMA.
pub(crate) fn send_present_pace_on() -> bool {
    crate::toggled!("VICTORY_SEND_PRESENT_PACE")
}

fn send_present_pace_params() -> Option<(u64, u64, u64, u64)> {
    static PARAMS: OnceLock<Option<(u64, u64, u64, u64)>> = OnceLock::new();
    *PARAMS.get_or_init(|| {
        if !send_present_pace_on() {
            return None;
        }
        let min_us = std::env::var("VICTORY_SEND_PRESENT_PACE_MIN_US")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(12_000);
        let max_us = std::env::var("VICTORY_SEND_PRESENT_PACE_MAX_US")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(48_000);
        let ratio_pct = std::env::var("VICTORY_SEND_PRESENT_PACE_RATIO_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(93)
            .clamp(50, 98);
        let lead_flights = std::env::var("VICTORY_SEND_PRESENT_PACE_LEAD")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(3);
        (max_us > 0).then_some((min_us.min(max_us), max_us, ratio_pct, lead_flights))
    })
}

/// Computes the target inter-present pacing floor in microseconds from the
/// running EMA (`ratio_pct` default `90` so the floor glides smoothly downward
/// whenever scenes speed up and never ratchets at a slow scene's frame time).
pub(super) fn send_present_pace_floor_us(ema_us: u64, min_us: u64, max_us: u64, ratio_pct: u64) -> u64 {
    if ema_us == 0 || max_us == 0 {
        return 0;
    }
    let scaled = ema_us.saturating_mul(ratio_pct.clamp(50, 98)) / 100;
    scaled.clamp(min_us.min(max_us), max_us)
}

/// Asymmetric smooth EMA for `victory-send` inter-present intervals: responds
/// faster downward (`alpha = 1/4`) than upward (`alpha = 1/8`) so recovery from
/// transient spikes or heavy scenes is rapid while steady pacing stays flat.
pub(super) fn update_send_present_ema_us(prev_ema_us: u64, dt_us: u64) -> u64 {
    let clamped = dt_us.clamp(8_000, 100_000);
    if prev_ema_us == 0 {
        clamped
    } else if clamped < prev_ema_us {
        (prev_ema_us * 3 + clamped) / 4
    } else {
        (prev_ema_us * 7 + clamped) / 8
    }
}

/// The thread that sends published submissions ([`split_send`]), in order.
pub(super) fn sender() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    // SAFETY: this thread's own priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    crate::cores::keep_on_fast_cores("victory-send");
    // It does work the line of the title's submissions waits for.
    crate::queue::no_drain_here();
    IN_SENDER.set(true);
    let Some(host) = host() else {
        return;
    };
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut last_present: Option<std::time::Instant> = None;
        let mut present_ema_us: u64 = 0;
        let mut prepared_q: std::collections::VecDeque<PreparedHandoff> =
            std::collections::VecDeque::with_capacity(2);
        let preprep_on = crate::toggled!("VICTORY_SEND_PRESENT_PACE_PREPREP");
        loop {
            crate::hang_watch::set_send(crate::hang_watch::SendStage::WaitWork);
            let item = {
                let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(item) = sends.0.pop_front() {
                        break item;
                    }
                    sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
                }
            };
            crate::hang_watch::set_send(crate::hang_watch::SendStage::Idle);
            match item {
                SendItem::Submit(handoff) => host.send_published(*handoff),
                SendItem::Present { number, fence, run } => {
                    let try_preprep = |prepared_q: &mut std::collections::VecDeque<PreparedHandoff>,
                                       preprep_blocked: &mut bool|
                     -> bool {
                        if !preprep_on || *preprep_blocked || prepared_q.len() >= 2 {
                            return false;
                        }
                        let next_submit = {
                            let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
                            let can_pop = matches!(
                                sends.0.front(),
                                Some(SendItem::Submit(h)) if !(h.flown && host.card_results_low())
                            );
                            if can_pop {
                                match sends.0.pop_front() {
                                    Some(SendItem::Submit(h)) => Some(h),
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(h) = next_submit {
                            match host.prepare_published(*h, false) {
                                Ok(prepared) => {
                                    prepared_q.push_back(prepared);
                                    return true;
                                }
                                Err(h) => {
                                    SENDS
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .0
                                        .push_front(SendItem::Submit(h));
                                    *preprep_blocked = true;
                                }
                            }
                        }
                        false
                    };
                    if crate::frame::pacing_owns_cap() {
                        // Single-authority non-FG pacing (`P0-R1-3`): bypass legacy
                        // `send_present_pace` sleep loop (adaptive `framepace` holds
                        // `WaitFrameEventX(FLIP)` synchronously under async submit;
                        // synchronous-submit `cadence::Gate::wait` runs right before
                        // `swap_chain.Present()` inside `present_planes` so compose,
                        // HUD, recorder, and Streamline work never trigger overruns).
                        // Only pre-record the next frame's handoff while the GPU
                        // is still finishing the current frame so an already-ready
                        // Present is never delayed by 0.2-0.5 ms.
                        // SAFETY: plain D3D12 fence completion query.
                        if unsafe { host.fence.GetCompletedValue() } < fence.saturating_sub(1) {
                            let mut preprep_blocked = false;
                            let _ = try_preprep(&mut prepared_q, &mut preprep_blocked);
                        }
                    } else {
                        let skip_pace =
                            crate::streamline::dlss_fg_active() && async_present_fg_skip_pace_on();
                        if !skip_pace
                            && let Some(prev) = last_present
                            && let Some((min_us, max_us, ratio_pct, lead_flights)) = send_present_pace_params()
                        {
                            let floor_us = send_present_pace_floor_us(present_ema_us, min_us, max_us, ratio_pct);
                            if floor_us > 0 {
                                let deadline = prev + std::time::Duration::from_micros(floor_us);
                                // Wave 14 Rank #1: lead-fence release (`fence - 1 - lead_flights`)
                                // wakes while ~3 flights (~2ms) of Frame N are still executing on
                                // `host.queue`, and pre-records up to 2 queued Frame N+1 `Handoff`s
                                // on CPU during the wait instead of sleeping cold.
                                let wait_fence = fence.saturating_sub(1 + lead_flights);
                                let mut preprep_blocked = false;
                                // SAFETY: plain D3D12 fence completion query.
                                while unsafe { host.fence.GetCompletedValue() } < wait_fence {
                                    if should_abort_send_pace(
                                        SUBMIT_WAITING_FENCE.load(Ordering::Acquire),
                                        LAST_SENT_FENCE.load(Ordering::Acquire),
                                    ) {
                                        break;
                                    }
                                    let now = std::time::Instant::now();
                                    if now >= deadline {
                                        break;
                                    }
                                    if try_preprep(&mut prepared_q, &mut preprep_blocked) {
                                        continue;
                                    }
                                    let rem = deadline.saturating_duration_since(now);
                                    if rem > std::time::Duration::from_micros(1_200) {
                                        std::thread::sleep(std::time::Duration::from_micros(400));
                                    } else {
                                        std::hint::spin_loop();
                                    }
                                }
                            }
                        }
                    }
                    SENDER_PRESENT_TICKET.set(Some((number, fence)));
                    run();
                    let now = std::time::Instant::now();
                    if let Some(prev) = last_present.replace(now) {
                        let dt_us = now.saturating_duration_since(prev).as_micros() as u64;
                        present_ema_us = update_send_present_ema_us(present_ema_us, dt_us);
                    }
                    if let Some((_, unspent_fence)) = SENDER_PRESENT_TICKET.take() {
                        // Defensive fallback if `present_placed_with` returned early:
                        // always signal the reserved monotonic fence so `line()`
                        // and `relay` never stall behind it; `Signal` failure is
                        // fatal (`P0-A1`: never silently leave an unsignalled fence).
                        // SAFETY: `host.queue` and `host.fence` are live; `victory-send`
                        // executes all `SENDS` items in strict monotonic fence order.
                        if let Err(e) = unsafe { host.queue.Signal(&host.fence, unspent_fence) } {
                            fail(format_args!(
                                "an unspent async present ticket fence ({unspent_fence}) could not be signalled ({e})"
                            ));
                        }
                        note_sent_fence(unspent_fence);
                        host.card_sent();
                        LINE_MOVED.notify_one();
                        RELAY_MOVED.notify_one();
                    }
                    SENDS_PRESENTS.fetch_sub(1, Ordering::AcqRel);
                }
            }
            SENDS.lock().unwrap_or_else(|e| e.into_inner()).2 += 1;
            SENDS_MOVED.notify_all();
            // Immediately execute any Frame N+1 handoffs pre-recorded during Present
            // pacing (< 50 us after `DXGI::Present` returns), preserving exact
            // FIFO `SENDS.2` completion counts for `wait_sent()`.
            while let Some(prepared) = prepared_q.pop_front() {
                host.execute_prepared(prepared);
                SENDS.lock().unwrap_or_else(|e| e.into_inner()).2 += 1;
                SENDS_MOVED.notify_all();
            }
        }
    }));
    if ended.is_err() {
        // Nothing published would ever be sent, nor land.
        fail(format_args!("the thread that sends prepared submissions panicked (VICTORY_SUBMIT_SPLIT)"));
    }
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
pub(super) struct Flight {
    pub(super) number: u64,
    /// The value signalled on the host's fence behind it.
    pub(super) fence: u64,
    /// The value signalled on `host.compute_fence` behind it (`0` when direct-only).
    pub(super) compute_fence: u64,
    pub(super) lists: Vec<crate::list::Detached>,
    pub(super) order: Vec<usize>,
    pub(super) card: Option<CardPlan>,
    pub(super) back: Vec<Declared>,
    /// The list of ours that ran ahead of them ([`card_steps`]).
    pub(super) own: Option<card_steps::Taken>,
    /// Cross-shadow GPU-to-GPU synchronisation work owned until landing.
    pub(super) cross: Option<cross::CrossWork>,
    /// Mid-submission spliced cross-shadow GPU copies owned until landing.
    pub(super) mid_cross: Vec<cross::CrossWork>,
    /// Pooled preludes recorded off-line by `victory-send`, owned until landing.
    pub(super) preludes: Option<PreludeWork>,
    /// Single-sided (non-carded) host buffers read or written on the GPU by
    /// this flight as `(shadow_ptr_key, lo, hi, gpu_written)`, guarded against
    /// CPU overwrites (and premature CPU snapshot reads when `gpu_written`)
    /// until `flight.fence` completes. All referenced `Arc<Shadow>`s stay alive
    /// via `Flight::lists`, `Flight::back`, and `Flight::cross` until landing.
    pub(super) noncarded_reads: std::sync::Arc<Vec<(usize, usize, usize, bool)>>,
    pub(super) back_copy_ranges: Vec<(usize, usize)>,
    pub(super) texture_back_ranges: Vec<(usize, usize)>,
}

/// One thing in the line of what waits for the card, in order.
// A flight is far larger than the other variants; boxing it would add an
// allocation per flight on the submission path, so it stays inline.
#[allow(clippy::large_enum_variant)]
pub(super) enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence signalled behind the flights before it. The line holds a
    /// reference to the fence: the title may release it before the signal.
    Signal(crate::fence::FenceRef, u64),
}

pub(super) struct Line {
    pub(super) line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    pub(super) written: Vec<(usize, usize)>,
    /// Host lists in the flights.
    pub(super) lists: usize,
    /// The value signalled on the host's fence behind the last flight.
    pub(super) target: u64,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    pub(super) settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    pub(super) poke: bool,
    /// Host lists of settled flights, reset and given back outside the
    /// submission lock ([`land`]: a settle may run under a caller's own
    /// locks).
    pub(super) landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`relay`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    pub(super) in_hand: Vec<(usize, crate::queue::Written, usize)>,
    /// With [`card_steps`]: what the flights being landed write.
    pub(super) landing: Vec<card_steps::Writer>,
    /// With [`relay`]: things of the line landed so far, and how many the
    /// landing under way took ([`settle_unlocked`]).
    pub(super) landed_items: u64,
    pub(super) taking: u64,
}

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

pub(super) static LINE: Mutex<Line> = Mutex::new(Line {
    line: Vec::new(),
    written: Vec::new(),
    lists: 0,
    target: 0,
    settling: false,
    poke: false,
    landed: Vec::new(),
    in_hand: Vec::new(),
    landing: Vec::new(),
    landed_items: 0,
    taking: 0,
});
/// Told when a flight joins [`LINE`] or it is poked.
pub(super) static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

pub(super) fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

impl Line {
    /// What steps of a submission wait for (or are done on the card for).
    pub(super) fn blocking(&self) -> &Vec<(usize, usize)> {
        &self.written
    }

    /// A flight's declared writes and texture read-backs join `written`.
    /// Marks `WRITTEN_SEQ` odd BEFORE mutating `self.written` so concurrent
    /// lock-free `land_before_remap` readers never observe a stale empty hull.
    pub(super) fn joined(&mut self, back: &[Declared], textures: &[(usize, usize)], copies: &[(usize, usize)]) {
        let s = WRITTEN_SEQ.load(Ordering::Relaxed);
        WRITTEN_SEQ.store(s + 1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        join_ranges(
            &mut self.written,
            back.iter()
                .flat_map(|(_, r)| r.iter().copied())
                .chain(textures.iter().copied())
                .chain(copies.iter().copied()),
        );
        write_written_hull_bounds(&self.written);
        WRITTEN_SEQ.store(s + 2, Ordering::Release);
    }
}

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
pub(crate) const WHY_SYNC: usize = 2;
pub(super) const WHY_CARD_DONE: usize = 3;
pub(super) const WHY_VALUE: usize = 4;
pub(super) const WHY_STALE: usize = 5;
pub(super) const WHY_READ: usize = 6;
pub(super) const WHY_RUN: usize = 7;
pub(super) const WHY_MOST: usize = 8;
pub(super) const WHY_FENCE: usize = 10;

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..); flights settled;
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, a texture); page remaps that waited for
/// flights which may write the pages ([`land_before_remap`]).
pub(super) static LATE_STATS: [std::sync::atomic::AtomicU64; 19] = [const { std::sync::atomic::AtomicU64::new(0) }; 19];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
pub(super) static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// The kinds of read that make a submission wait for the card ([`READ_WAITED`]): the places
/// a `WHY_READ` settle can come from, in the order [`late_blocked`] tries them.
pub(super) const READ_BUFFER_COPY: usize = 0;
pub(super) const READ_COPY_PLACED: usize = 1;
pub(super) const READ_FILL: usize = 2;
pub(super) const READ_TEXTURE: usize = 3;
pub(super) const READ_PLANE: usize = 4;
pub(super) const READ_KINDS: [&str; 5] = [
    "a buffer copy's memory",
    "a buffer copy at its place",
    "a fill of upload memory",
    "a texture's memory",
    "a movie plane",
];

/// Since the last frame-rate line: microseconds of `title memory read` waits, by what was read.
///
/// `LATE_STATS[13..]` counts how often each kind blocks a submission —about once a frame —while the wait they cause
/// is 226-249 ms a frame, so the count says nothing about which kind owns the time. This does.
pub(super) static READ_WAITED: [std::sync::atomic::AtomicU64; READ_KINDS.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; READ_KINDS.len()];

thread_local! {
    /// Which kind of read the next `WHY_READ` settle is for; set by [`late_blocked`].
    static READ_KIND: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
pub(super) fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
pub(super) fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// Lock-free count of host GPU flights currently in flight (submitted but not
/// yet landed). Used by `queue::behind` to guard short coalescing waits so the
/// GPU queue never starves.
#[inline]
pub(crate) fn flights_in_air() -> u64 {
    STARTED.load(Ordering::Relaxed).saturating_sub(FINISHED.load(Ordering::Relaxed))
}

/// Whether anything is in the air.
pub(super) fn flying() -> bool {
    if !late() {
        return false;
    }
    let line = line();
    // (With the relay: also while flights are being landed.)
    line.settling || line.line.iter().any(|l| matches!(l, Late::Run(_)))
}

/// With flights in the air ([`late`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures) and
/// runs steps of ours that may read or write it anywhere; what the
/// flights' shaders write is not there yet.
pub(super) fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let (written, copies) = {
        let line = line();
        if line.blocking().is_empty() {
            return None;
        }
        (line.blocking().clone(), card_steps::copies(&line))
    };
    blocked_by(&written, runs, true).or_else(|| card_steps::copied_read(&copies, runs).then_some(WHY_READ))
}

/// Diagnostics: the waits for flights, by what waited, why it was not done
/// on the card ([`card_steps`]), its bytes, and the declared write it lies
/// in (start, bytes).
#[cfg(feature = "diagnostics")]
pub(super) type Blamed = (&'static str, &'static str, usize, usize, usize);
/// How often and how long, and the address the last one read.
#[cfg(feature = "diagnostics")]
pub(super) static BLAME: Mutex<Option<std::collections::HashMap<Blamed, (u64, u64, usize)>>> = Mutex::new(None);
/// What the wait that comes next is for, and why not on the card.
#[cfg(feature = "diagnostics")]
pub(super) static BLAMED: Mutex<(Option<(Blamed, usize)>, &'static str)> = Mutex::new((None, ""));

/// Diagnostics: shader writes declared over a megabyte or more: the range
/// (from, to) and what declares it ([`wide_write`]): how often, and its
/// shaders.
#[cfg(feature = "diagnostics")]
pub(super) static WIDE_WRITES: Mutex<Option<std::collections::HashMap<(usize, usize, usize), (u64, String)>>> = Mutex::new(None);

/// Diagnostics: a draw or dispatch declares that it writes `len` bytes at
/// `address`, through a root view of `pipeline`, a view in a table (0) or a
/// raw address (1).
#[cfg(feature = "diagnostics")]
pub(crate) fn wide_write(address: u64, len: u64, pipeline: usize) {
    if len < 1 << 20 {
        return;
    }
    let mut all = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let e = all
        .get_or_insert_with(Default::default)
        .entry((address as usize, (address + len) as usize, pipeline))
        .or_insert_with(|| {
            let shaders = match pipeline {
                0 => "a view in a table".into(),
                1 => "a raw address".into(),
                p => crate::pipeline::host_pipeline(p as crate::object::This).map_or_else(String::new, |p| {
                    p.stages.iter().map(|s| s.shader.hash.to_string()).collect::<Vec<_>>().join("+")
                }),
            };
            (0, shaders)
        });
    e.0 += 1;
}

#[cfg(feature = "diagnostics")]
pub(super) fn blame(kind: &'static str, written: &[(usize, usize)], at: usize, len: usize) {
    let i = written.partition_point(|r| r.1 <= at);
    let (from, to) = written.get(i).copied().unwrap_or((0, 0));
    let mut blamed = BLAMED.lock().unwrap_or_else(|e| e.into_inner());
    let why = blamed.1;
    blamed.0 = Some(((kind, why, len, from, to - from), at));
}

/// Why [`card_steps`] left the submission to the wait that comes next.
#[cfg(feature = "diagnostics")]
pub(super) fn refused(why: &'static str) {
    *BLAMED.lock().unwrap_or_else(|e| e.into_inner()) = (None, why);
}

/// The wait that comes next is for these ranges ([`stale_under_flights`]).
#[cfg(feature = "diagnostics")]
pub(super) fn blame_stale(stale: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)]) {
    if let Some((shadow, from, _)) = stale.first() {
        let (start, len) = shadow.span();
        let key = ("title memory changed under shader writes", crate::shadow::stale_why(), 0, start as usize, len as usize);
        BLAMED.lock().unwrap_or_else(|e| e.into_inner()).0 = Some((key, *from));
    }
}

/// The wait for what [`blame`] last named, or a wait of another reason than
/// title memory read, took `us`.
#[cfg(feature = "diagnostics")]
pub(super) fn blamed(why: usize, us: u64) {
    let (named, refused) = std::mem::take(&mut *BLAMED.lock().unwrap_or_else(|e| e.into_inner()));
    let (key, at) = match (why, named) {
        (WHY_READ | WHY_STALE, Some(named)) => named,
        (WHY_READ, None) => (("a host copy of what a copy done on the card wrote", refused, 0, 0, 0), 0),
        _ => {
            let kind = match why {
                WHY_SYNC => "a synchronous submission, a present or the sweep",
                WHY_VALUE => "a memory value",
                WHY_STALE => "title memory changed under shader writes",
                WHY_RUN => "a step of ours",
                WHY_MOST => "lists in the air",
                WHY_FENCE => "a blocking fence wait",
                _ => "another reason",
            };
            ((kind, "", 0, 0, 0), 0)
        }
    };
    let mut all = BLAME.lock().unwrap_or_else(|e| e.into_inner());
    let e = all.get_or_insert_with(Default::default).entry(key).or_default();
    *e = (e.0 + 1, e.1 + us, at);
}

/// For the frame-rate line: the five that waited longest.
#[cfg(feature = "diagnostics")]
pub(super) fn log_blame(frames: f64) {
    let all = BLAME.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let wide = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by_key(|(_, (_, us, _))| std::cmp::Reverse(*us));
    for ((kind, why, len, from, size), (n, us, at)) in all.into_iter().take(5) {
        // The passes that declare it written, the ones that do so most.
        let mut passes: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
        for ((a, b, _), (n, shaders)) in &wide {
            if *a < at + len && at < *b {
                *passes.entry(shaders).or_default() += n;
            }
        }
        let mut passes: Vec<(&str, u64)> = passes.into_iter().collect();
        passes.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
        let passes: Vec<String> =
            passes.into_iter().take(5).map(|(shaders, n)| format!("{shaders} {:.1}x", n as f64 / frames)).collect();
        tracing::info!(
            "waited for flights, per frame: {:.1} ms in {:.2} waits for {kind} +{len:#x} (last at {at:#x}), in shader writes declared \
             over {from:#x}+{size:#x} (declared per frame over a megabyte or more there, by shader: {}){}{why}",
            us as f64 / 1e3 / frames,
            n as f64 / frames,
            passes.join(", "),
            match (why.is_empty(), kind) {
                (true, _) => "",
                (_, "title memory changed under shader writes") => "; not put in under them: ",
                _ => "; not done on the card: ",
            },
        );
    }
}

/// Whether flights that write `written` stop a read of `len` bytes at `src`.
pub(super) fn read_blocked(written: &[(usize, usize)], src: usize, len: usize) -> bool {
    touches(written, src, src + len)
}

/// Whether they stop a title buffer copy, and if so whether by its source.
pub(super) fn copy_blocked(written: &[(usize, usize)], dst: usize, src: usize, len: usize) -> Option<bool> {
    let read = read_blocked(written, src, len);
    (read || touches(written, dst, dst + len)).then_some(read)
}

/// [`late_blocked`] against `written`, the title memory flights' shaders
/// may write (in order, joined); `count` whether the kind of read is
/// counted for the frame line.
pub(super) fn blocked_by(written: &[(usize, usize)], runs: &[&HostList], count: bool) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    // Destinations of copies at their place, if a step reads them.
    let mut placed: Vec<(usize, usize)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            match step {
                &Step::Copy(dst, src, len) => {
                    if let Some(_read) = copy_blocked(written, dst, src, len) {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            if _read {
                                blame("a buffer copy's source", written, src, len);
                            } else {
                                blame("a buffer copy's destination", written, dst, len);
                            }
                        }
                            READ_KIND.with(|k| k.set(READ_BUFFER_COPY));
                        return Some(WHY_READ);
                    }
                }
                &Step::Fill(_, src, len, _) => {
                    if read_blocked(written, src, len) {
                        if count {
                            LATE_STATS[16].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a fill of upload memory", written, src, len);
                        }
                            READ_KIND.with(|k| k.set(READ_FILL));
                        return Some(WHY_READ);
                    }
                }
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    if touches(written, at, at + len) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a texture", written, at, len);
                        }
                            READ_KIND.with(|k| k.set(READ_TEXTURE));
                        return Some(WHY_READ);
                    }
                }
                &Step::Plane((at, len), _) => {
                    if touches(written, at, at.saturating_add(len)) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a movie plane", written, at, len);
                        }
                            READ_KIND.with(|k| k.set(READ_PLANE));
                        return Some(WHY_READ);
                    }
                }
                Step::Run(_) => return Some(WHY_RUN),
                Step::Placed(p) => match p.waits(written) {
                    place::Waits::No => {}
                    place::Waits::ForReaders => placed.push((p.dst, p.dst + p.len)),
                    place::Waits::Yes => {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a buffer copy at its place", written, p.src, p.len);
                        }
                            READ_KIND.with(|k| k.set(READ_COPY_PLACED));
                        return Some(WHY_READ);
                    }
                },
                Step::Refresh(..) | Step::GpuWrite(..) | Step::GpuWriteResident(..) | Step::Host(..) => {}
            }
        }
    }
    (!placed.is_empty() && place::read_by(runs, placed)).then_some(WHY_READ)
}

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
pub(super) fn stale_under_flights(runs: &[&HostList]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    use std::sync::Arc;
    // Per copy, the span of what is refreshed (a flush brings that much
    // up to date at most).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    // Where each copy is in it, if shaders may be writing it (none begins to
    // while this runs): a frame has 20,000 refreshes of some 4,500 copies.
    let mut places: ByCopy<Option<usize>> = ByCopy::default();
    for list in runs {
        let def = list.deferred();
        if let Some((_, cb)) = &def.coming_bundle {
            for (shadow, from, to, _) in &cb.spans {
                let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                    shadow.writes_pending().then(|| {
                        spans.push((shadow.clone(), *from, *to));
                        spans.len() - 1
                    })
                });
                if let Some(i) = *place {
                    let s = &mut spans[i];
                    (s.1, s.2) = (s.1.min(*from), s.2.max(*to));
                }
            }
        }
        for step in &def.copies {
            if let Step::Refresh(shadow, address, len) = step {
                let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                    shadow.writes_pending().then(|| {
                        spans.push((shadow.clone(), *address, *address + *len));
                        spans.len() - 1
                    })
                });
                if let Some(i) = *place {
                    let s = &mut spans[i];
                    (s.1, s.2) = (s.1.min(*address), s.2.max(*address + *len));
                }
            }
        }
    }
    stale_of(spans)
}

/// Of `spans` (a copy shaders may be writing, and the span of what a
/// submission refreshes of it), those [`stale_under_flights`] answers.
pub(super) fn stale_of(
    spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    stale_of_with(&[], spans)
}

pub(super) fn stale_of_with(
    ahead: &[(usize, usize)],
    mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    if crate::watch::prof_refresh() && !spans.is_empty() {
        FRONT_DETAIL[7].fetch_add(spans.len() as u64, Ordering::Relaxed);
        FRONT_DETAIL[8].fetch_add(1, Ordering::Relaxed);
    }
    if late_exact() {
        // The title's bytes are put in beside the flights' writes; a
        // settle is still due where that could not be done. At most this
        // many changed runs go up to copies in the card's memory, each a
        // copy of its own there. With [`card_steps`] the pages of the
        // title's ring of constants come here too, which were waited for
        // before: hundreds of short runs each, at about 1.5 us a run.
        let runs_left = if card_steps::stage() > 0 { 4096i64 } else { 512i64 };
        if spans.len() <= 1 {
            let mut left = runs_left as usize;
            spans.retain(|(shadow, from, to)| {
                shadow.merge_under_writes_with(ahead, *from, *to - *from, &mut left)
            });
            return spans;
        }
        // Spans `>= 4 MiB` keep inner page-level parallelism across all
        // `victory-under` threads so 4–31 MiB shadows with 50–150 dirty pages
        // fan out evenly instead of straggling on one thread; smaller shadows
        // run concurrently (largest first) via `land::each_under`.
        const BIG_SPAN: usize = 4 << 20;
        let left = std::sync::atomic::AtomicI64::new(runs_left);
        let mut keep = vec![false; spans.len()];
        let mut small: Vec<usize> = Vec::new();
        for (i, (shadow, from, to)) in spans.iter().enumerate() {
            if to.saturating_sub(*from) >= BIG_SPAN {
                keep[i] = shadow.merge_under_writes_shared(ahead, *from, *to - *from, &left, true);
            } else {
                small.push(i);
            }
        }
        if small.len() == 1 {
            let i = small[0];
            let (ref shadow, from, to) = spans[i];
            keep[i] = shadow.merge_under_writes_shared(ahead, from, to - from, &left, true);
        } else if small.len() > 1 {
            small.sort_unstable_by_key(|&i| std::cmp::Reverse(spans[i].2.saturating_sub(spans[i].1)));
            let flags: Vec<std::sync::atomic::AtomicBool> =
                (0..small.len()).map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
            crate::land::each_under(small.len(), &|j| {
                let (ref shadow, from, to) = spans[small[j]];
                if shadow.merge_under_writes_shared(ahead, from, to - from, &left, false) {
                    flags[j].store(true, Ordering::Relaxed);
                }
            });
            for (j, flag) in flags.into_iter().enumerate() {
                keep[small[j]] = flag.into_inner();
            }
        }
        let mut idx = 0usize;
        spans.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });
        return spans;
    }
    spans.retain(|(shadow, from, to)| shadow.stale_under_writes(*from, *to - *from));
    spans
}

/// How many parts of submissions, and lists, the line's thread gives to the
/// host as one (`VICTORY_JOIN_PARTS=<n>`; off by default, 1; `VICTORY_JOIN_LISTS`,
/// 48).
///
/// The idea is fxceless/victory-fork's, commit 39731795 (GPL-3.0-or-later, as
/// this): the title's lists wait for memory values, which cuts a frame into
/// some 29 parts, each prepared on its own: the write watch asked, the heaps'
/// records, the title's bytes under the flights' writes, a list that sends
/// what changed and one that compares. (Run submit-1, the dorm, 12 of 28 parts
/// joined, eight at most: the thread works 51.4 ms a frame instead of 54.8, the
/// frame is 0.6 to 3 ms shorter.) What differs here: the parts are taken
/// off one queue's entries of the line (`crate::queue`), still go to the queue
/// in calls of their own, and everything they refresh is brought up to date in
/// front of the first ([`refresh_front`], without which a later part's title
/// bytes under an earlier part's declared writes would go missing).
pub(crate) fn joins() -> (usize, usize) {
    if ahead_of_writes() { joins_asked() } else { (1, 1) }
}

pub(super) fn joins_asked() -> (usize, usize) {
    static MOST: OnceLock<(usize, usize)> = OnceLock::new();
    let of = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok());
    let (parts, lists) = *MOST.get_or_init(|| {
        let (def_parts, def_lists) = if cfg!(test) {
            (1, 48)
        } else if crate::list::thin::on() {
            (24, 128)
        } else {
            (8, 48)
        };
        (of("VICTORY_JOIN_PARTS").unwrap_or(def_parts).max(1), of("VICTORY_JOIN_LISTS").unwrap_or(def_lists).max(1))
    });
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_JOIN_PARTS") {
        return (if on { 8 } else { 1 }, lists);
    }
    (parts, lists)
}

/// Whether `joinable` allows a following submission containing `Step::Copy`
/// to merge when every copy destination (expanded to 64 KiB pieces and physical
/// aliases) is disjoint from `ahead`'s reads, writes, and shader heaps
/// (`VICTORY_JOIN_COPY_SAFE=0` restores the blanket rejection).
pub(super) fn join_copy_safe() -> bool {
    crate::toggled!("VICTORY_JOIN_COPY_SAFE")
}

/// Reason counters for stopping submission joining (printed when
/// `VICTORY_PROF_REFRESH=1`):
/// 0: empty, 1: folded, 2: value_wait, 3: fence_wait, 4: present/other,
/// 5: cap(parts/lists), 6: copy_conflict, 7: run_step, 8: blocked_by.
pub(crate) static JOIN_STOP: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Whether the part `next` can be prepared together with `ahead`, which goes
/// before it and has not been sent: nothing done on the CPU for it reads what
/// those give their shaders, write back or write when they are done, and it
/// changes no title memory that they read or write ([`Step::Copy`], [`Step::Run`]).
pub(crate) fn joinable<'a>(ahead: impl Iterator<Item = &'a HostList>, next: &[&HostList]) -> bool {
    let mut next_copies: Vec<(usize, usize)> = Vec::new();
    for list in next {
        for step in &list.deferred().copies {
            match step {
                Step::Run(_) => {
                    JOIN_STOP[7].fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                &Step::Copy(dst, _, len) if len > 0 => {
                    next_copies.push((dst, len));
                }
                _ => {}
            }
        }
    }
    if !next_copies.is_empty() {
        if !join_copy_safe() {
            JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if next_copies.iter().any(|&(dst, len)| crate::descriptor::in_shader_heap(dst, len)) {
            JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    let ahead: Vec<&HostList> = ahead.collect();
    let decl = declared_writes(&ahead);
    let mut other_written: Vec<(usize, usize)> = Vec::new();
    for list in &ahead {
        let deferred = list.deferred();
        other_written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
        other_written.extend(deferred.backs.iter().map(|&(_, at, [row, rows, pitch])| (at, at + rows.saturating_sub(1) * pitch + row)));
        other_written.extend(deferred.texture_backs.iter().map(crate::texback::Back::range));
        for step in &deferred.copies {
            if let Step::Placed(p) = step && p.len > 0 {
                other_written.push((p.dst, p.dst.saturating_add(p.len)));
            }
        }
    }
    let mut other_joined = Vec::new();
    join_ranges(&mut other_joined, other_written);
    let mut written: Vec<(usize, usize)> = decl.iter().flat_map(|(_, ranges)| ranges.iter().copied()).collect();
    written.extend_from_slice(&other_joined);
    let mut joined = Vec::new();
    join_ranges(&mut joined, written);
    if (!decl.is_empty() || !other_joined.is_empty()) && cross::on() {
        let splice = cross::splice_on();
        let (mut decl_min, mut decl_max) = (usize::MAX, 0usize);
        for (_, ranges) in &decl {
            for &(a, b) in ranges {
                decl_min = decl_min.min(a);
                decl_max = decl_max.max(b);
            }
        }
        // Pre-collect GPU-written `(ptr, lo, hi)` ranges in `next` BEFORE
        // iterating `next` with `list.deferred()` held (locking one list at a
        // time avoids self-deadlock, and 64 KiB-aligned range checking avoids
        // falsely blocking joins on disjoint sub-allocations of shared heaps).
        let mut next_written_ranges: Vec<(usize, usize, usize)> = Vec::new();
        if splice && !decl.is_empty() {
            for l in next {
                let d = l.deferred();
                if let Some(s) = d.summary.as_ref().filter(|s| s.copies_len == d.copies.len()) {
                    for &(w_ptr, lo, hi) in &s.gpu_write_ranges {
                        if w_ptr != 0 && lo < hi {
                            next_written_ranges.push((w_ptr, lo, hi));
                        }
                    }
                } else {
                    for step in &d.copies {
                        if let Step::GpuWrite(sh, at, len) | Step::GpuWriteResident(sh, at, len) = step
                            && *len > 0
                        {
                            let (s_start, s_len) = sh.span();
                            let lo = (*at).max(s_start as usize);
                            let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                            if lo < hi {
                                next_written_ranges.push((std::sync::Arc::as_ptr(sh) as usize, lo, hi));
                            }
                        }
                    }
                }
            }
        }
        let cross_conflict = |reader: &std::sync::Arc<crate::shadow::Shadow>, from: usize, to: usize| -> bool {
            const PIECE: usize = 64 << 10;
            let (r_start, r_size) = reader.span();
            let lo = from.max(r_start as usize);
            let hi = to.min((r_start + r_size) as usize);
            if lo >= hi {
                return false;
            }
            if !other_joined.is_empty() && touches(&other_joined, lo, hi) {
                return true;
            }
            if lo < decl_max && hi > decl_min {
                let mut shadow_hit = false;
                let mut writer_in_place = false;
                for (writer, ranges) in &decl {
                    if !std::sync::Arc::ptr_eq(writer, reader)
                        && ranges.iter().any(|&(a, b)| a < hi && b > lo)
                    {
                        shadow_hit = true;
                        if writer.in_place() {
                            writer_in_place = true;
                        }
                    }
                }
                if shadow_hit {
                    let (check_lo, check_hi) = if reader.carded() {
                        let start = r_start as usize;
                        let rel_lo = lo.saturating_sub(start) / PIECE * PIECE;
                        let rel_hi = hi.saturating_sub(start).next_multiple_of(PIECE);
                        (start.saturating_add(rel_lo), start.saturating_add(rel_hi))
                    } else {
                        (lo, hi)
                    };
                    let r_ptr = std::sync::Arc::as_ptr(reader) as usize;
                    if !splice
                        || writer_in_place
                        || reader.in_place()
                        || reader.writes_pending_in(lo, hi)
                        || decl.iter().any(|(w, ranges)| {
                            std::sync::Arc::ptr_eq(w, reader)
                                && ranges.iter().any(|&(a, b)| a < check_hi && b > check_lo)
                        })
                        || next_written_ranges
                            .iter()
                            .any(|&(ptr, a, b)| ptr == r_ptr && a < check_hi && b > check_lo)
                    {
                        return true;
                    }
                }
            }
            false
        };
        for list in next {
            let def = list.deferred();
            let coming_hit = def.coming_bundle.as_ref().is_some_and(|(_, cb)| {
                cb.spans.iter().any(|(shadow, from, to, _)| *from < *to && cross_conflict(shadow, *from, *to))
            });
            let hit = coming_hit
                || if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                    summary.spans.iter().any(|(shadow, from, to, ..)| cross_conflict(shadow, *from, *to))
                } else {
                    def.copies.iter().any(|step| match step {
                        Step::Refresh(shadow, at, len) if *len > 0 => cross_conflict(shadow, *at, at.saturating_add(*len)),
                        _ => false,
                    })
                };
            if hit {
                cross::note_join_cross_raw();
                JOIN_STOP[8].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
    }
    if !next_copies.is_empty() {
        const BLOCK: usize = 64 << 10;
        let mut ahead_reads: Vec<(usize, usize)> = Vec::new();
        for list in &ahead {
            let deferred = list.deferred();
            if let Some((_, cb)) = &deferred.coming_bundle {
                ahead_reads.extend(cb.spans.iter().filter(|s| s.1 < s.2).map(|s| (s.1, s.2)));
            }
            for step in &deferred.copies {
                match step {
                    Step::Refresh(_, at, len) if *len > 0 => ahead_reads.push((*at, at.saturating_add(*len))),
                    &Step::Fill(_, src, len, _) if len > 0 => ahead_reads.push((src, src.saturating_add(len))),
                    Step::Texture(staging) => {
                        let (at, len) = staging.memory();
                        if len > 0 {
                            ahead_reads.push((at, at.saturating_add(len)));
                        }
                    }
                    &Step::Plane((at, len), _) if len > 0 => ahead_reads.push((at, at.saturating_add(len))),
                    &Step::Copy(dst, src, len) if len > 0 => {
                        ahead_reads.push((src, src.saturating_add(len)));
                        ahead_reads.push((dst, dst.saturating_add(len)));
                    }
                    Step::Placed(p) if p.len > 0 => {
                        ahead_reads.push((p.src, p.src.saturating_add(p.len)));
                        ahead_reads.push((p.dst, p.dst.saturating_add(p.len)));
                    }
                    _ => {}
                }
            }
        }
        let mut reads_joined = Vec::new();
        join_ranges(&mut reads_joined, ahead_reads);
        for &(dst, len) in &next_copies {
            let lo = dst / BLOCK * BLOCK;
            let hi = dst.saturating_add(len).div_ceil(BLOCK).saturating_mul(BLOCK);
            if touches(&reads_joined, lo, hi) || touches(&joined, lo, hi) {
                JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
                return false;
            }
            for (_, others) in crate::inplace::shown_elsewhere_in(std::iter::once((lo, hi))) {
                for other in others {
                    let o_hi = other.saturating_add(BLOCK);
                    if touches(&reads_joined, other, o_hi) || touches(&joined, other, o_hi) {
                        JOIN_STOP[6].fetch_add(1, Ordering::Relaxed);
                        return false;
                    }
                }
            }
        }
    }
    if blocked_by(&joined, next, false).is_some() {
        JOIN_STOP[8].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    true
}

/// Whether a bottom-of-pipe write of `list` meets `wait`.
pub(crate) fn will_meet(list: &HostList, wait: &crate::list::ValueWait) -> bool {
    let (address, bytes) = wait.place();
    // The last write there says.
    let deferred = list.deferred();
    let last = deferred.writes.iter().rev().find(|(at, _, n)| *at < address + bytes && address < *at + *n);
    matches!(last, Some((at, crate::queue::Written::Value(v), n)) if *at == address && *n >= bytes && wait.holds_for(*v))
}

/// Whether a submission's snapshots ([`crate::shadow::take_snapshots`]) are
/// taken on the kept threads while the submitting thread brings the copies
/// in the card's memory up to date, and waited for before anything writes
/// the copies again (`VICTORY_SNAP_BESIDE=1`; off by default: one after the
/// other on this thread). They touch other copies (no snapshots of copies
/// in the card's memory), and only read the copies' CPU sides.
pub(super) fn snap_beside() -> bool {
    crate::prod_default!("VICTORY_SNAP_BESIDE")
}

/// Lists and the order they run in.
pub(super) type Run<T> = (Vec<T>, Vec<usize>);

/// `order`'s first `cut` places and the rest, each with the lists they name;
/// as it was if a list is named on both sides.
pub(super) fn split<T>(lists: Vec<T>, order: Vec<usize>, cut: usize) -> Result<[Run<T>; 2], Run<T>> {
    let (first, second) = order.split_at(cut);
    if first.is_empty() || second.is_empty() || first.iter().any(|i| second.contains(i)) {
        return Err((lists, order));
    }
    let behind: Vec<bool> = (0..lists.len()).map(|i| second.contains(&i)).collect();
    let place = |i: usize| behind[..i].iter().filter(|&&b| b == behind[i]).count();
    let orders = [first, second].map(|half| half.iter().map(|&i| place(i)).collect::<Vec<_>>());
    let mut halves: [Vec<T>; 2] = [Vec::new(), Vec::new()];
    for (list, behind) in lists.into_iter().zip(&behind) {
        halves[usize::from(*behind)].push(list);
    }
    let [a, b] = halves;
    let [x, y] = orders;
    Ok([(a, x), (b, y)])
}

/// A fence signal on a queue ([`late`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Whether it
/// did; if not the caller sets the fence now.
pub(crate) fn late_signal(fence: crate::object::This, value: u64) -> bool {
    if !late() {
        return false;
    }
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return false;
    }
    line.line.push(Late::Signal(crate::fence::FenceRef::retain(fence), value));
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

/// A queue stands at `wait`, which memory does not meet now ([`late`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind that
/// flight, which is the order the wait asks for. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again.
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> bool {
    if let Some(met) = late_met_known(wait) {
        return met;
    }
    settle_now(WHY_VALUE);
    wait.met()
}

/// Whether any shader, texture, or buffer readback range of `flight` overlaps `[from, to)`.
pub(super) fn flight_touches(flight: &Flight, from: usize, to: usize) -> bool {
    flight
        .back
        .iter()
        .flat_map(|(_, ranges)| ranges.iter().copied())
        .chain(flight.texture_back_ranges.iter().copied())
        .chain(flight.back_copy_ranges.iter().copied())
        .any(|(lo, hi)| lo < to && from < hi)
}

/// View of a [`Late`] entry for pure evaluation of [`late_met_known`]
/// (also exercised directly by unit tests).
#[derive(Clone, Copy)]
pub(super) enum LateEntry {
    Run { touches_wait: bool },
    Write(usize, crate::queue::Written, usize),
    Signal,
}

/// Evaluates [`late_met_known`] against chronological `in_hand` writes followed
/// by `items`, returning `Some(true)` if the latest write to `wait`'s slot
/// satisfies it, `Some(false)` if no flight can meet it (or the latest write
/// fails it), and `None` if an overlapping shader/texture write or unknown
/// write leaves the final value undecided until settled.
pub(super) fn late_met_in(
    in_hand: &[(usize, crate::queue::Written, usize)],
    items: impl DoubleEndedIterator<Item = LateEntry>,
    written: &[(usize, usize)],
    wait: &crate::list::ValueWait,
) -> Option<bool> {
    let (address, bytes) = wait.place();
    let end = address.saturating_add(bytes);
    // Walk newest-to-oldest: the latest overlapping write or flight decides.
    for item in items.rev() {
        match item {
            LateEntry::Write(at, what, n) if at < end && address < at.saturating_add(n) => {
                return match what {
                    crate::queue::Written::Value(v) if at == address && n >= bytes => {
                        Some(wait.holds_for(v))
                    }
                    _ => None,
                };
            }
            LateEntry::Run { touches_wait: true, .. } => return None,
            _ => {}
        }
    }
    // `line.written` still covers flights currently being landed (`in_hand`),
    // whose relative order against `in_hand` writes is not retained separately.
    if touches(written, address, end) {
        return None;
    }
    for &(at, what, n) in in_hand.iter().rev() {
        if at >= end || address >= at.saturating_add(n) {
            continue;
        }
        return match what {
            crate::queue::Written::Value(v) if at == address && n >= bytes => {
                Some(wait.holds_for(v))
            }
            _ => None,
        };
    }
    Some(false)
}

/// [`late_met`] without a wait for the card; `None`: it has to be waited for.
pub(crate) fn late_met_known(wait: &crate::list::ValueWait) -> Option<bool> {
    let (address, bytes) = wait.place();
    let end = address.saturating_add(bytes);
    let met = {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return Some(false);
        }
        let entries = line.line.iter().map(|item| match item {
            Late::Run(f) => LateEntry::Run {
                touches_wait: flight_touches(f, address, end),
            },
            Late::Write(at, what, n) => LateEntry::Write(*at, *what, *n),
            Late::Signal(..) => LateEntry::Signal,
        });
        late_met_in(&line.in_hand, entries, &line.written, wait)
    };
    if met == Some(true) {
        LATE_STATS[13].fetch_add(1, Ordering::Relaxed);
    }
    met
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
pub(crate) fn settle_now(why: usize) {
    if !late() {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    host.settle(&mut submitted, why);
}

/// Lock-free seqlock-guarded bounding hull of `line.written`
/// (`[WRITTEN_LO, WRITTEN_HI)`), updated under `LINE` lock whenever
/// `line.written` changes. Allows `land_before_remap` to reject disjoint CPU
/// remaps in ~2 ns with zero `LINE` mutex contention at 2,000+ remaps/s while
/// falling back to `LINE.lock()` if any concurrent update is in progress.
static WRITTEN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static WRITTEN_LO: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
static WRITTEN_HI: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[inline]
fn write_written_hull_bounds(written: &[(usize, usize)]) {
    if let (Some(first), Some(last)) = (written.first(), written.last()) {
        WRITTEN_LO.store(first.0, Ordering::Relaxed);
        WRITTEN_HI.store(last.1, Ordering::Relaxed);
    } else {
        WRITTEN_LO.store(usize::MAX, Ordering::Relaxed);
        WRITTEN_HI.store(0, Ordering::Relaxed);
    }
}

/// Synchronizes `[WRITTEN_LO, WRITTEN_HI)` with sorted, merged `written` spans.
/// Must be called while holding `LINE` (single writer: plain stores + release
/// fence instead of 2 `lock xadd`s).
pub(super) fn sync_written_hull(written: &[(usize, usize)]) {
    let s = WRITTEN_SEQ.load(Ordering::Relaxed);
    WRITTEN_SEQ.store(s + 1, Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Release);
    write_written_hull_bounds(written);
    WRITTEN_SEQ.store(s + 2, Ordering::Release);
}

/// Generation bumped whenever a title unmap/free overlaps `WRITTEN_LO..WRITTEN_HI`.
static STALE_REMAP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Leaf table of `(title_lo, title_hi, remap_flight_seq)` ranges that were
/// unmapped or freed while an overlapping GPU writeback was in flight.
/// `relay_land` prunes any writeback sub-range with `flight.number <= remap_flight_seq`
/// so a flight queued between `land_before_remap` and `title_memory_unmapping`
/// can never land stale bytes onto newly remapped physical pages.
static STALE_REMAPS: std::sync::Mutex<Vec<(usize, usize, u64)>> = std::sync::Mutex::new(Vec::new());

/// Records an overlapping title unmap/free for `relay_land` writeback pruning.
/// Fast path (~2 ns, zero lock) when `[at, at + len)` is disjoint from `WRITTEN_LO..WRITTEN_HI`.
pub(crate) fn note_title_memory_remapped(at: usize, len: usize) {
    if len == 0 || !written_hull_may_overlap(at as u64, len as u64) {
        return;
    }
    let seq = STARTED.load(Ordering::Acquire);
    let end = at.saturating_add(len);
    let mut table = STALE_REMAPS.lock().unwrap_or_else(|e| e.into_inner());
    // Opportunistically drop already-finished entries so the table stays tiny.
    let finished = FINISHED.load(Ordering::Acquire);
    table.retain(|&(_, _, s)| s > finished);
    table.push((at, end, seq));
    drop(table);
    STALE_REMAP_GEN.fetch_add(1, Ordering::Release);
}

/// Returns a snapshot of active `(lo, hi, remap_seq)` entries only if
/// `STALE_REMAP_GEN` is non-zero and there are unpruned entries; ~1 ns fast path.
pub(super) fn snapshot_stale_remaps() -> Vec<(usize, usize, u64)> {
    if STALE_REMAP_GEN.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let mut table = STALE_REMAPS.lock().unwrap_or_else(|e| e.into_inner());
    let finished = FINISHED.load(Ordering::Acquire);
    table.retain(|&(_, _, s)| s > finished);
    table.clone()
}

/// Subtracts any stale remap `(r_lo, r_hi, r_seq)` where `flight_num <= r_seq`
/// from `[lo, hi)`, appending surviving `[sub_lo, sub_hi)` ranges to `out`.
pub(super) fn subtract_stale_remaps(
    lo: usize,
    hi: usize,
    flight_num: u64,
    remaps: &[(usize, usize, u64)],
    out: &mut Vec<(usize, usize)>,
) {
    out.clear();
    if lo >= hi {
        return;
    }
    out.push((lo, hi));
    for &(r_lo, r_hi, r_seq) in remaps {
        if flight_num > r_seq || r_lo >= r_hi {
            continue;
        }
        let mut i = 0;
        while i < out.len() {
            let (a, b) = out[i];
            if r_hi <= a || r_lo >= b {
                i += 1;
                continue;
            }
            out.remove(i);
            if a < r_lo {
                out.insert(i, (a, r_lo));
                i += 1;
            }
            if r_hi < b {
                out.insert(i, (r_hi, b));
                i += 1;
            }
        }
        if out.is_empty() {
            return;
        }
    }
}

/// Reads a consistent `(lo, hi)` snapshot of the written hull, or `None` if an
/// update is concurrently in flight (caller falls back to `LINE.lock()`).
fn read_written_hull_consistent() -> Option<(usize, usize)> {
    let seq1 = WRITTEN_SEQ.load(Ordering::Acquire);
    if seq1 & 1 != 0 {
        return None;
    }
    let lo = WRITTEN_LO.load(Ordering::Relaxed);
    let hi = WRITTEN_HI.load(Ordering::Relaxed);
    std::sync::atomic::fence(Ordering::Acquire);
    let seq2 = WRITTEN_SEQ.load(Ordering::Relaxed);
    (seq1 == seq2).then_some((lo, hi))
}

/// Fast lock-free check whether `[address, address + len)` (or `[address, ∞)`
/// when `len == 0`) could overlap any pending GPU shader writeback range.
/// Returns `true` conservatively if a hull update is concurrently in progress.
pub fn written_hull_may_overlap(address: u64, len: u64) -> bool {
    if !late() || !relay() {
        return late();
    }
    let Some((lo, hi)) = read_written_hull_consistent() else {
        return true;
    };
    if lo >= hi {
        return false;
    }
    let from = address as usize;
    if len == 0 {
        return from < hi;
    }
    let to = address.saturating_add(len) as usize;
    from < hi && to > lo
}

/// Title memory `[address, address + len)` is about to show other physical
/// pages: a queue's page-mapping copy, which the console runs behind the
/// work sent before it. Flights in the air ([`late`]) whose shaders may
/// write that memory land first, so that what they wrote goes to the pages
/// it was written to; landed after the remap, it went to the pages mapped
/// in their place (another resource's, which the title shows at other
/// addresses too).
///
/// Ported from Steenax6/VIctory-NVID 20315a5. From a thread of the title's
/// that holds none of our locks, as [`settle_for_fence`] is called; never
/// from the thread that lands flights, which it waits for.
pub fn land_before_remap(address: u64, len: u64) {
    if !late() || len == 0 {
        return;
    }
    let (from, to) = (address as usize, address.saturating_add(len) as usize);
    let use_relay = relay();
    if use_relay
        && let Some((lo, hi)) = read_written_hull_consistent()
        && (lo >= hi || to <= lo || from >= hi)
    {
        return;
    }
    let pending = {
        let line = line();
        // With `relay()`, `line.written` is NOT cleared while `line.settling` is
        // true — it keeps the union of both currently-settling flights and queued
        // flights until `relay_land` finishes writing back into title memory and
        // recomputes `line.written` (`relay_land`). Skipping unrelated `line.settling`
        // prevents 2–5 ms/frame spurious stalls on title `CopyPageMappings` threads.
        (!use_relay && line.settling) || touches(&line.written, from, to)
    };
    if !pending {
        return;
    }
    LATE_STATS[18].fetch_add(1, Ordering::Relaxed);
    if use_relay {
        // Called from a title thread that does NOT hold the submission lock: wait
        // via `sender_wait` so `victory-submit`'s `WORKING` / `CARD_CLOCK_US`
        // counters are never clobbered.
        sender_wait(|line| !touches(&line.written, from, to));
    } else {
        settle_now(WHY_SYNC);
    }
}

/// [`settle_now`] at a present, and for a fence the title blocks on.
pub(crate) fn settle_for_present() {
    settle_now(WHY_SYNC);
}
pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

/// Resets the host lists of settled flights and keeps them for reuse, as
/// a queue does for the lists it ran (`crate::list::recycle`).
pub(super) fn land() {
    let landed: Vec<_> = {
        let mut line = line();
        let n = line.landed.len().saturating_sub(landed_lag());
        line.landed.drain(..n).collect()
    };
    for (lists, order) in landed {
        crate::list::recycle(lists, &order);
    }
}

/// Whether a fence's completed value shows `target` run. `u64::MAX` is not
/// a value the card reaches: it is what `GetCompletedValue` answers when the
/// device is gone.
pub(super) fn fence_reached(completed: u64, target: u64) -> bool {
    completed != u64::MAX && completed >= target
}

/// What [`wait_host_fence`] says when `target` was not reached. A lost
/// device is named as such: its fences all read `u64::MAX`, and printed as
/// a value (`fence 18446744073709551615 did not reach 312701`) it read as
/// an underflow of ours (#972). Why it was lost, hung or reset, is not asked
/// here: [`fail`] adds the device's removal reason to the same line
/// (`; device removed: ... (0x887A0006)`).
pub(super) fn fence_short(context: &str, completed: u64, target: u64) -> String {
    if completed == u64::MAX {
        format!("{context}: the device was lost before fence value {target} was reached (once it is, every fence reads u64::MAX)")
    } else {
        format!("{context}: fence {completed} did not reach {target}")
    }
}

/// Waits for `target` on `fence` and reports what went wrong instead of
/// carrying on: a failed wait used to fall through to the landing step with
/// nothing run, settling flights off an unsent fence value, and a lost
/// device (a completed value of `u64::MAX`) made every wait pass at once.
///
/// # Safety
///
/// `event` is the calling thread's own, never closed while it waits.
pub(super) unsafe fn wait_host_fence(fence: &ID3D12Fence, target: u64, event: HANDLE, context: &str) {
    // SAFETY: the caller's fence and event, alive for the whole wait.
    if let Err(e) = unsafe { fence.SetEventOnCompletion(target, event) } {
        fail(format_args!(
            "{context}: SetEventOnCompletion({target}) failed: {e}"
        ));
    }
    let status = unsafe { wait_event_watchdog(host().map(|h| &h.device), event, context) };
    if status != WAIT_OBJECT_0 {
        fail(format_args!("{context}: fence wait failed: {status:?}"));
    }
    let completed = unsafe { fence.GetCompletedValue() };
    if !fence_reached(completed, target) {
        fail(format_args!("{}", fence_short(context, completed, target)));
    }
}

/// The thread that settles the flights once the card has run them all
/// ([`late`]): without it a bottom-of-pipe write would reach the title only
/// at the next call that settles, and a title thread that polls such a
/// value while the submitting thread waits for that thread would never
/// see it.
pub(super) fn late_helper() {
    crate::cores::keep_on_fast_cores("victory-late-wait");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        tracing::warn!("no event for the thread that settles submissions sent ahead");
        return;
    };
    loop {
        let target = {
            let mut line = line();
            loop {
                if line.poke {
                    line.poke = false;
                    break None;
                }
                // (With the relay the flights are another thread's.)
                if !relay() && !line.line.is_empty() && !line.settling {
                    break Some(line.target);
                }
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(target) = target else {
            let mut helping = crate::timeline::span("helper: landed lists reset and given back");
            land();
            helping.next("helper: looking at what queues hold");
            crate::queue::release_held(false);
            continue;
        };
        // The card first, without the submission lock: the submitting
        // thread prepares and sends meanwhile.
        #[cfg(feature = "diagnostics")]
        let _card = crate::timeline::card_wait(Some(target));
        // SAFETY: our fence and event.
        unsafe { wait_host_fence(&host.fence, target, event, "late helper") };
        {
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            // Something newer went up meanwhile: the card is waited for
            // again, the submitting thread is not held up for it.
            if line().target != target {
                continue;
            }
            host.settle(&mut submitted, WHY_CARD_DONE);
        }
        land();
        crate::queue::release_held(false);
    }
}

/// Starts the threads of [`late`], once: the one that settles flights when
/// the card has run them and looks at what queues hold, and with [`relay`]
/// the one that lands flights.
pub(super) fn late_threads() {
    static HELPER: std::sync::Once = std::sync::Once::new();
    HELPER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-late-wait".into()).spawn(late_helper) {
            tracing::warn!(error = %e, "no thread to settle submissions sent ahead: they are settled by the calls that follow");
        }
        tracing::info!(
            most = late_most(),
            "submissions are sent to the card without a wait for each (VICTORY_LATE_WAIT=1)"
        );
        if relay() {
            // Without it nothing would ever land.
            if let Err(e) = std::thread::Builder::new().name("victory-relay".into()).spawn(relay_worker) {
                fail(format_args!("no thread to land submissions sent ahead (VICTORY_RELAY=1): {e}"));
            }
            tracing::info!(
                exact = relay_exact(),
                "what shaders wrote is copied back by a thread of its own, beside the submitting thread (VICTORY_RELAY=1)"
            );
        }
    });
}

/// With [`relay`]: waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
pub(super) fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    let was_working = working(false);
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span(match why {
        WHY_SYNC => "waiting for landings: everything (a present, the sweep)",
        WHY_VALUE => "waiting for landings: a memory value",
        WHY_STALE => "waiting for landings: title memory changed under shader writes",
        WHY_READ => "waiting for landings: title memory read",
        WHY_MOST => "waiting for landings: lists in the air",
        WHY_FENCE => "waiting for landings: a blocking fence wait",
        _ => "waiting for landings: another reason",
    });
    while !done(&line) {
        // Nothing left to land: no landing would wake this again (a range
        // still pending that no flight in the line holds). The caller
        // falls back to its own settle.
        if line.line.is_empty() && !line.settling {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            RELAY_IDLE_WAITS.fetch_add(1, Ordering::Relaxed);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(why, "a wait for landings found the line empty and its wait not met; given up (counted in idle waits)");
            }
            break;
        }
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
    if why == WHY_READ {
        let kind = READ_KIND.with(std::cell::Cell::take);
        if kind < READ_KINDS.len() {
            READ_WAITED[kind].fetch_add(us, Ordering::Relaxed);
        }
    } else {
        READ_KIND.with(|k| k.set(usize::MAX));
    }
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    blamed(why, us);
}

/// As [`relay_wait`], for [`sender`], which does not hold the submission
/// lock: the wait alone. None of that thread's counts are touched, which are
/// the lock holder's and may be moving on its thread at this moment: whether
/// it works or stands ([`WORKING`], the card's clock), the settles and their
/// waits by reason ([`LATE_STATS`], `LATE_WAITED`), the frame line's wait for
/// the card (`SUBMISSION_US`), and what the lock holder last named as the
/// memory it waits for (`blamed`). The sender's wait has its own count
/// ([`SEND_STATS`]).
pub(super) fn sender_wait(done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    let _waiting = crate::timeline::span("waiting for landings: lists in the air");
    while !done(&line) {
        if line.line.is_empty() && !line.settling {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            RELAY_IDLE_WAITS.fetch_add(1, Ordering::Relaxed);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!("sender wait for landings found the line empty and its wait not met; given up");
            }
            break;
        }
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`relay`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
pub(super) struct RelayFetch {
    pub(super) list: Prelude,
    /// With [`relay_copy`]: the card's copy queue, which `list` is for.
    pub(super) queue: Option<ID3D12CommandQueue>,
    pub(super) fence: ID3D12Fence,
    pub(super) event: HANDLE,
    /// The last value signalled on `fence`.
    pub(super) sent: u64,
    /// Buffer, mapping, bytes.
    pub(super) buffer: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    pub(super) buffer_large_at: u64,
    /// Pieces caught while a later flight was writing them.
    pub(super) suspects: torn::Suspects,
    /// What earlier fetches brought of flights not landed yet.
    pub(super) had: crate::land::Had,
}

pub(super) fn relay_timing() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VICTORY_RELAY_TIMING").is_some_and(|v| v == "1")
    });
    *ON
}

/// The thread that lands flights ([`relay`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists and looking at what queues hold are left to [`late_helper`].
pub(super) fn relay_worker() {
    crate::cores::keep_background_on_fast_cores("victory-relay");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead (VICTORY_RELAY=1)"));
    };
    let mut fetch: Option<RelayFetch> = None;
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            crate::hang_watch::set_relay(crate::hang_watch::RelayStage::LandingLock);
            let next = {
                let mut line = line();
                loop {
                    if line.line.is_empty() {
                        crate::hang_watch::set_relay(crate::hang_watch::RelayStage::Idle);
                        line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                        crate::hang_watch::set_relay(crate::hang_watch::RelayStage::LandingLock);
                        continue;
                    }
                    // SAFETY: a plain query.
                    let completed = unsafe { host.fence.GetCompletedValue() };
                    let completed_compute = host
                        .compute_fence
                        .as_ref()
                        // SAFETY: a plain query on the host's compute fence.
                        .map(|cf| unsafe { cf.GetCompletedValue() })
                        .unwrap_or(u64::MAX);
                    let mut n = line.line.len();
                    let mut wait_on: Option<(bool, u64)> = None;
                    for (i, item) in line.line.iter().enumerate() {
                        if let Late::Run(flight) = item {
                            if flight.fence > completed {
                                n = i;
                                wait_on = Some((false, flight.fence));
                                break;
                            }
                            if flight.compute_fence > 0 && flight.compute_fence > completed_compute {
                                n = i;
                                wait_on = Some((true, flight.compute_fence));
                                break;
                            }
                        }
                    }
                    if n == 0 {
                        // The first thing is a flight the card has not run.
                        break Err(wait_on.unwrap_or((false, 0)));
                    }
                    line.settling = true;
                    let items: Vec<Late> = line.line.drain(..n).collect();
                    line.taking = n as u64;
                    line.in_hand = items
                        .iter()
                        .filter_map(|l| match l {
                            Late::Write(at, what, bytes) => Some((*at, *what, *bytes)),
                            _ => None,
                        })
                        .collect();
                    if card_steps::stage() > 0 || cross::on() {
                        line.landing = card_steps::writers(&items);
                    }
                    break Ok(items);
                }
            };
            match next {
                Ok(items) => host.relay_land(items, &mut fetch),
                Err((is_compute, target)) => {
                    crate::hang_watch::set_relay(crate::hang_watch::RelayStage::WaitFlightFence);
                    let waiting = std::time::Instant::now();
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(Some(target));
                    if is_compute
                        && let Some(cf) = host.compute_fence.as_ref()
                    {
                        // SAFETY: the host's compute fence and this thread's event.
                        unsafe { wait_host_fence(cf, target, event, "relay-compute") };
                    } else {
                        // SAFETY: the host's fence and this thread's event.
                        unsafe { wait_host_fence(&host.fence, target, event, "relay") };
                    }
                    let fence_us = waiting.elapsed().as_micros() as u64;
                    RELAY_STATS[2].fetch_add(fence_us, Ordering::Relaxed);
                    if fence_us >= 5_000 && relay_timing() {
                        tracing::info!(target, fence_us, "slow relay fence wait");
                    }
                }
            }
        }
    }));
    if ended.is_err() {
        fail(format_args!("the thread that lands submissions sent ahead panicked (VICTORY_RELAY=1)"));
    }
}

/// [`relay`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards). In two steps:
/// what is to be looked through and what of it differs ([`RelayBack::look`],
/// which needs nothing that the fetch from the card's memory brings), and
/// the merge.
pub(super) struct RelayBack {
    pub(super) work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    pub(super) found: Option<Vec<Vec<(usize, usize)>>>,
}

pub(super) fn relay_hand_back(back: &[Declared]) -> RelayBack {
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    RelayBack { work, found: None }
}

impl RelayBack {
    /// Looks the ranges through, once; its time counts as `stat`.
    pub(super) fn look(&mut self, stat: usize) {
        if self.work.is_empty() || self.found.is_some() {
            return;
        }
        let scanning = std::time::Instant::now();
        // Looked through without a lock: a piece that changes meanwhile (a
        // later flight writing, the title's bytes going in) is found now or
        // by that flight's landing, and the merge looks again under the
        // lock.
        self.found = Some(crate::shadow::find_all(&self.work));
        crate::land::spent(stat, scanning);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    }

    /// What differs goes into title memory.
    pub(super) fn merge(mut self) {
        use crate::land;
        self.look(land::stat::SCAN);
        let Some(found) = self.found else {
            return;
        };
        let merging = std::time::Instant::now();
        let mut written: Vec<u64> = Vec::new();
        if land::on() {
            // Pieces in the same block of title memory in one job, in order.
            let pieces: Vec<(usize, usize, usize)> =
                found.iter().enumerate().flat_map(|(i, found)| found.iter().map(move |&(at, n)| (i, at, n))).collect();
            let start = |i: usize| self.work[i].0.span().0 as usize;
            let mut order: Vec<usize> = (0..pieces.len()).collect();
            order.sort_by_key(|&p| (start(pieces[p].0) + pieces[p].1) / crate::land::BLOCK);
            let cut: Vec<(usize, usize)> = order.iter().map(|&p| (start(pieces[p].0) + pieces[p].1, pieces[p].2)).collect();
            let jobs = land::jobs(&cut);
            let put: Vec<std::sync::atomic::AtomicU64> = self.work.iter().map(|_| Default::default()).collect();
            let job_notes: Vec<std::sync::Mutex<land::Notes>> = (0..jobs.len()).map(|_| std::sync::Mutex::new(land::Notes::default())).collect();
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                let mut notes = land::Notes::default();
                for &p in &order[jobs[j].clone()] {
                    let (i, at, n) = pieces[p];
                    put[i].fetch_add(self.work[i].0.land_back(at, n, &mut notes), Ordering::Relaxed);
                }
                *job_notes[j].lock().unwrap_or_else(|e| e.into_inner()) = notes;
                land::spent(land::stat::BACK_ALL, working);
            });
            let mut merged_notes = land::Notes::default();
            for slot in job_notes {
                merged_notes.extend_from(slot.into_inner().unwrap_or_else(|e| e.into_inner()));
            }
            merged_notes.flush();
            land::count(land::stat::JOBS, jobs.len() as u64);
            written.extend(put.iter().map(|p| p.load(Ordering::Relaxed)));
        } else {
            let (mut now, mut title) = (Vec::new(), Vec::new());
            for ((shadow, ..), found) in self.work.iter().zip(found) {
                let merge = |(at, n)| shadow.relay_merge(at, n, &mut now, &mut title) as u64;
                written.push(found.into_iter().map(merge).sum());
            }
        }
        land::spent(land::stat::BACK, merging);
        for ((_, from, to), written) in self.work.iter().zip(written) {
            COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written as usize);
            let _ = (from, to);
        }
    }
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
pub(super) fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let sends: Vec<f64> = SEND_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    if sends[0] > 0.0 || split_send() {
        tracing::info!(
            "the thread that sends prepared submissions, per frame (VICTORY_SUBMIT_SPLIT): {:.1} sent, it worked {:.1} ms, \
             {:.1} of them waiting for landings; other submissions waited {:.1} ms for it",
            sends[0],
            sends[1] / 1000.0,
            sends[2] / 1000.0,
            sends[3] / 1000.0
        );
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles ({:.1} flights each time), {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1} (pages remapped under flights' writes {:.1}), the card had run them {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         a texture {:.1}), a step of ours {:.1}, {} lists in the air {:.1}, \
         a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights",
        s[0],
        s[1],
        if s[1] > 0.0 { s[11] / s[1] } else { 0.0 },
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[18],
        s[WHY_CARD_DONE],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        late_most(),
        s[WHY_MOST],
        s[WHY_FENCE],
        s[13],
        s[14],
    );
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::info!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             the card had run them {:.1}, a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, a blocking fence wait {:.1}, \
             a reason with no place of its own: {:.1} and {:.1} (a wait that landed outside the WHY_ places above; \
             they were counted in the total but never named until now)",
            w[WHY_SYNC],
            w[WHY_CARD_DONE],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_FENCE],
            w[0],
            w[1],
        );
        let reads: Vec<f64> = READ_WAITED.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        let named: f64 = reads.iter().sum();
        tracing::info!(
            "of the title memory read wait, per frame, by what was read: {} ({} in all, against {:.1} ms for why read)",
            READ_KINDS
                .iter()
                .zip(&reads)
                .map(|(name, ms)| format!("{name} {ms:.1} ms"))
                .collect::<Vec<_>>()
                .join(", "),
            format!("{named:.1} ms"),
            w[WHY_READ],
        );
    }
    if relay() {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "the relay per frame (VICTORY_RELAY=1): {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        let idle = RELAY_IDLE_WAITS.load(Ordering::Relaxed);
        if idle > 0 {
            tracing::info!("waits for landings given up with nothing left to land: {idle} since the start");
        }
        {
            let private_mib = crate::shadow::PRIVATE_CPU_BYTES.load(Ordering::Relaxed) >> 20;
            if private_mib != 0 {
                tracing::info!(private_mib, "CPU mirrors in pageable process memory");
            }
            let t: Vec<f64> = send::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::info!(
                "bytes of submissions' own sent up per frame: {:.1} MB in {:.0} runs, {:.0} words in scatters; {:.2} ms \
                 taking them out of the CPU sides",
                t[0] / (1 << 20) as f64,
                t[1],
                t[2],
                t[3] / 1000.0,
            );
        }
        let t: Vec<f64> = torn::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        if t[0] > 0.0 {
            tracing::info!(
                "fetched pieces checked per frame (VICTORY_FETCH_CHECK): {:.1}, of which {:.2} were not what their flight ended                  with (caught while a later flight was at them, or title bytes went up meanwhile); {:.2} were found whole when                  fetched again",
                t[0],
                t[1],
                t[2],
            );
        }
    }
    crate::land::log(frames);
    {
        let t: Vec<f64> = place::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        let constants = place::CONSTANTS.swap(0, Ordering::Relaxed) as f64 / frames;
        tracing::info!(
            "title buffer copies at their place in the lists, per frame: {:.1} of {:.1} KB, {:.1} of them out \
             of what shaders wrote; {:.2} copies into textures out of what shaders wrote; {:.1} constants read in place",
            t[0],
            t[1] / 1024.0,
            t[2],
            t[3],
            constants,
        );
    }
    place::log_narrow(frames);
    card_steps::log(frames);
    cross::log(frames);
    crate::barstat::log(frames);
    crate::port::log(frames);
    crate::port_cbv::log(frames);
    crate::picked::log(frames);
    #[cfg(feature = "diagnostics")]
    log_blame(frames);
    if late_exact() {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::info!(
            "title bytes put in under flights' shader writes per frame (VICTORY_LATE_WAIT=2): {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}
