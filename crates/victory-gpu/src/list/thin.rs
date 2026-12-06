//! List calls that only write down their arguments (`VICTORY_THIN=1`); what
//! they mean is worked out by threads of ours, beside the title's.
//!
//! Why: the title makes 45,000 to 60,000 list calls a frame. Each was
//! translated inside the call, 3.5 us of it, 160 to 190 ms of processor time a
//! frame on the title's five recording threads; its own code between the calls
//! is a tenth of that. Nothing else of the title's frame could go on
//! meanwhile: recording took 55 of 65 ms, and behind it the card stood idle
//! for half the frame (timeline waits-3). On the console such a call writes a
//! few words into the list's memory and the card reads them when the list
//! runs. So it is here now: a call appends its arguments (and copies of what
//! they point at) to a stream of words; threads of ours run the stream, call
//! by call and in order, through the list methods there were before, on a list
//! of ours ([`Recording::back`]) that the title never sees. They begin while
//! the title still records (every [`CHUNK`] words are handed over), several
//! lists at a time. A submission goes into the line of submissions
//! (`crate::queue::behind`) as it was made, by the recordings' names; the
//! thread that serves the line goes on with it when they are translated.
//!
//! What may be looked at later than before, and why that is all right: all
//! that the card of the console looks at when the list runs (descriptor heaps,
//! constants, upload memory, indirect arguments): it must stay as it is until
//! the list has run, and no fence behind the list is set before. What D3D12
//! reads at the call is copied at the call: the arrays and structures passed,
//! and the render target and depth views, whose slots may be written again
//! right after. Objects named (pipelines, resources) must live until the list
//! has run; a recording the title resets or releases without submitting it is
//! not run any further.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::descriptor::RtvRecord;
use crate::draw::{IndexView, VertexView};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

/// Words after which a stream is handed to the translating threads.
const CHUNK: usize = 1024;
/// Larger chunk size when `defer_until_submit` buffers until `ExecuteCommandLists`
/// (cuts `WORDS`/`Recording::inner` lock traffic 4x while staying well under
/// `give_back`'s `16 * CHUNK` recycle cap).
const DEFER_CHUNK: usize = 4 * CHUNK;

/// Whether list calls are only written down (`VICTORY_THIN=1`; needs the line
/// of submissions, which it turns on).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wanted() && crate::host::host().is_some() && crate::queue::line_on() && {
            start();
            true
        }
    })
}

/// How a list that binds a pipeline of the title's decoration bake is
/// translated (`VICTORY_THIN_BAKE`; 2 when unset): 0, by our threads like
/// any other, as before; 1, at the title's calls from that bind on, until it
/// binds another pipeline, once what was written of the list before is
/// translated; 2, as 1, and once all that any list handed over before is
/// translated as well.
///
/// Why: the pass ahead of a bake draw (`crate::draw` `State::early_textures`)
/// uploads into the bake's list every texture slot due at that moment, and a
/// slot that is not due any more was taken by a list recorded, and so
/// submitted, before. That holds when each call is translated at the call.
/// Translated later and several lists at a time, a list recorded after the
/// bake's (and submitted after it) could take a slot first: the bake then
/// sampled a texture whose upload had not run, blocks of coloured noise baked
/// into clothes for the whole scene (the opening of a new game: run
/// intro-s-fino against intro-s-grosso). A frame has a handful of bake draws.
/// Whether thin-list translation is deferred until `ExecuteCommandLists`
/// (`VICTORY_THIN_AT_SUBMIT`, on by default; `0`: translate chunks while the
/// title is still recording, the older behaviour).
///
/// Why: D3D12 / D3D12.X only guarantees that descriptor heap contents, root
/// tables, and upload data referenced by a command list are populated by the
/// time the list is submitted to a queue (`ExecuteCommandLists`), not when
/// individual `Draw`/`Dispatch` calls are recorded. Translating chunks while
/// concurrent title threads are still recording (`hand_over` before submit)
/// allowed a later culling list (`55679a05`) to snapshot descriptors and
/// run translation ahead of an earlier list (`42683eeb`), deterministically
/// dropping foliage batches for a frame on RTX 4090 (2026-12-05 runs `a85f`,
/// `a85g2`, `a85h2`, `a85i`). Deferring `READY` scheduling until
/// [`submitted`] preserves full 8-thread parallel translation across
/// submissions while eliminating pre-submit races and wasted work on
/// abandoned lists. Decoration bakes remain synchronous inside
/// `draw::State::early_textures` (`BAKE_UPLOAD` + `execute_sync_internal`).
pub(crate) fn translate_at_submit() -> bool {
    crate::toggled!("VICTORY_THIN_AT_SUBMIT")
}

fn in_order() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_THIN_BAKE").ok().as_deref().map(str::trim) {
        Some("0") => 0,
        Some("1") => 1,
        _ => 2,
    })
}

/// Whether a draw with `pipeline` bound is translated at the call
/// ([`in_order`]).
fn bakes(pipeline: This) -> bool {
    #[cfg(not(test))]
    let bakes = |p| crate::draw::bake_pipeline(p);
    #[cfg(test)]
    let bakes = |p| {
        let _ = crate::draw::bake_pipeline;
        p == tests::BAKE
    };
    in_order() > 0 && !pipeline.is_null() && bakes(pipeline)
}

/// Whether it is asked for.
pub(crate) fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN").is_some_and(|v| v == "1"))
}

/// What a title list keeps: the recording being written and the words of it
/// not handed over yet.
#[derive(Default)]
pub(super) struct Front {
    recording: Option<Arc<Recording>>,
    words: Vec<u64>,
    closed: bool,
    submitted: bool,
    /// Calls are translated here, at the call ([`in_order`]).
    here: bool,
    /// Defer worker scheduling until [`submitted`] ([`translate_at_submit`]).
    defer_until_submit: bool,
    /// Where in `words` the call [`Self::put`] wrote last begins.
    last: Option<usize>,
}

impl Drop for Front {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Front {
    /// Lets go of the recording there is: one never submitted is not run any
    /// further.
    fn leave(&mut self) {
        if let Some(recording) = self.recording.take()
            && !self.submitted
        {
            recording.abandoned.store(true, Release);
        }
        drop_untranslated_hwrt(&self.words);
        self.words.clear();
        self.last = None;
    }

    /// Begins a recording, with `pipeline` bound.
    pub(super) fn begin(&mut self, kind: u32, pipeline: This) {
        self.begin_with_defer(kind, pipeline, translate_at_submit());
    }

    /// Begins a recording with explicit submit-deferral policy (`defer`: do not
    /// push chunks to [`READY`] until [`submitted`]).
    fn begin_with_defer(&mut self, kind: u32, pipeline: This, defer: bool) {
        self.leave();
        let recording = Arc::new(Recording::new(kind));
        if !defer {
            let mut live = held(&LIVE);
            if live.len() >= 256 && live.len().is_power_of_two() {
                live.retain(|r| r.strong_count() > 0);
            }
            live.push(Arc::downgrade(&recording));
        }
        self.recording = Some(recording);
        self.closed = false;
        self.submitted = false;
        self.here = false;
        self.defer_until_submit = defer;
        self.bound(bakes(pipeline));
        self.put(RESET, &[pipeline as u64]);
    }

    /// A pipeline is bound: whether one of the bake's ([`in_order`]). From
    /// one on calls are translated at the call, once what is due before is
    /// translated; from another one on they are written down again.
    fn bound(&mut self, bakes: bool) {
        if self.defer_until_submit || bakes == self.here || self.closed {
            return;
        }
        if !bakes {
            self.here = false;
            return;
        }
        let Some(recording) = self.recording.clone() else { return };
        self.hand_over();
        let began = std::time::Instant::now();
        if in_order() >= 2 {
            let live: Vec<Arc<Recording>> = held(&LIVE).iter().filter_map(std::sync::Weak::upgrade).collect();
            for other in live.iter().filter(|r| !Arc::ptr_eq(r, &recording)) {
                other.caught_up();
            }
        }
        recording.caught_up();
        STATS[5].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        self.here = true;
    }

    /// Translates what was written just now, here ([`Self::here`]).
    fn run_here(&mut self) {
        let Some(recording) = &self.recording else { return };
        let words = std::mem::take(&mut self.words);
        self.last = None;
        let draw = words.first().is_some_and(|&w| {
            let op = w & 0xffff;
            op == Plain::DRAW as u64 || op == Plain::DRAW_INDEXED as u64 || op == Plain::EXECUTE_INDIRECT as u64
        });
        STATS[4].fetch_add(u64::from(draw), Relaxed);
        recording.translate_one(words);
    }

    #[inline]
    fn put(&mut self, op: u64, args: &[u64]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        if coalesce() && repeats(&self.words, self.last, op, args) {
            REPEATS.fetch_add(1, Relaxed);
            return;
        }
        self.last = Some(self.words.len());
        self.words.push(op | (args.len() as u64) << 16);
        self.words.extend_from_slice(args);
        let limit = if self.defer_until_submit { DEFER_CHUNK } else { CHUNK };
        if self.here {
            self.run_here();
        } else if self.words.len() >= limit {
            self.hand_over();
        }
    }

    /// [`Self::put`] of some words and then the bytes of some things.
    fn put_with(&mut self, op: u64, args: &[u64], blobs: &[&[u8]]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        let at = self.words.len();
        self.last = None;
        self.words.push(0);
        self.words.extend_from_slice(args);
        for blob in blobs {
            let from = self.words.len();
            self.words.resize(from + blob.len().div_ceil(8), 0);
            // SAFETY: the words just made hold the bytes; plain data.
            unsafe {
                std::ptr::copy_nonoverlapping(blob.as_ptr(), self.words.as_mut_ptr().add(from).cast(), blob.len())
            };
        }
        let len = (self.words.len() - at - 1) as u64;
        self.words[at] = op | len << 16;
        let limit = if self.defer_until_submit { DEFER_CHUNK } else { CHUNK };
        if self.here {
            self.run_here();
        } else if self.words.len() >= limit {
            self.hand_over();
        }
    }

    fn hand_over(&mut self) {
        let Some(recording) = &self.recording else { return };
        if self.words.is_empty() {
            return;
        }
        let fresh = held(&WORDS).pop().unwrap_or_else(|| {
            Vec::with_capacity(if self.defer_until_submit { DEFER_CHUNK } else { CHUNK } + 256)
        });
        let words = std::mem::replace(&mut self.words, fresh);
        let word_count = words.len();
        self.last = None;
        CHUNKS.fetch_add(1, Relaxed);
        let schedule = {
            let mut inner = held(&recording.inner);
            inner.words += word_count;
            inner.chunks.push_back(words);
            inner.handed += 1;
            if self.defer_until_submit {
                false
            } else {
                !std::mem::replace(&mut inner.scheduled, true)
            }
        };
        if schedule {
            {
                let mut ready = held(&READY);
                ready.push_back(recording.clone());
                crate::timeline::point("recording queued", std::sync::Arc::as_ptr(recording) as u64);
            }
            WORK.notify_one();
        }
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.put(CLOSE, &[]);
        self.closed = true;
        self.hand_over();
    }
}

/// Streams' memory to use again.
static WORDS: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::new());
/// Recordings with words to translate.
static READY: Mutex<VecDeque<Arc<Recording>>> = Mutex::new(VecDeque::new());
static WORK: Condvar = Condvar::new();
/// The recordings begun, for [`Front::bound`] (some are gone).
static LIVE: Mutex<Vec<std::sync::Weak<Recording>>> = Mutex::new(Vec::new());
/// Lists of ours nobody uses, closed (capped so loading spikes return surplus
/// backing `List`s and their pooled `HostList`s rather than growing without bound).
const BACKS_CAP: usize = 512;
static BACKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Since the last line of the log: streams handed over; calls translated and
/// the microseconds that took (all threads), recordings translated, and
/// recordings let go of in the middle; draws of the bake translated at the
/// call ([`in_order`]) and the microseconds the title waited before them.
static CHUNKS: AtomicU64 = AtomicU64::new(0);
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One recording of a title list: what was written of it and not translated
/// yet, and the list of ours it goes to.
pub(crate) struct Recording {
    kind: u32,
    inner: Mutex<Inner>,
    /// Translated to its end.
    done: AtomicBool,
    moved: Condvar,
    abandoned: AtomicBool,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Vec<u64>>,
    /// Total words handed over (weight for Longest-Processing-Time-first scheduling).
    words: usize,
    /// Streams translated (commands may name places in them until the end).
    kept: Vec<Vec<u64>>,
    /// It is among [`READY`] or being translated.
    scheduled: bool,
    /// The list of ours (0: none yet).
    back: usize,
    /// That list was closed by the stream.
    closed: bool,
    /// Streams handed over, and of them translated (in order).
    handed: u64,
    translated: u64,
    /// Threads waiting in [`Recording::caught_up`].
    waiters: u32,
    /// Microseconds of translation so far.
    #[cfg(feature = "diagnostics")]
    us: u64,
}

impl Recording {
    fn new(kind: u32) -> Self {
        Recording {
            kind,
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
        }
    }

    /// Marks this recording ready for worker translation if it has buffered
    /// chunks waiting (`VICTORY_THIN_AT_SUBMIT`). Returns `Some(words)` when
    /// it should be enqueued onto [`READY`] (used for LPT ordering).
    fn mark_ready(&self) -> Option<usize> {
        if self.done() {
            return None;
        }
        let mut inner = held(&self.inner);
        if inner.chunks.is_empty() || std::mem::replace(&mut inner.scheduled, true) {
            None
        } else {
            Some(inner.words)
        }
    }

    #[cfg(test)]
    fn kick(self: &Arc<Self>) {
        if self.mark_ready().is_some() {
            {
                let mut ready = held(&READY);
                ready.push_back(self.clone());
            }
            WORK.notify_one();
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// Waits until it is translated.
    pub(crate) fn wait(&self) {
        let mut inner = held(&self.inner);
        while !self.done() {
            inner = self.moved.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The list of ours it went to (null: it was never begun).
    pub(crate) fn back(&self) -> This {
        held(&self.inner).back as This
    }

    /// Returns this recording's backing list to [`BACKS`] once its host list has
    /// been detached by submission unfolding, without waiting for the title to
    /// reset its front list and drop the `Arc<Recording>`.
    pub(crate) fn return_back(&self) {
        let back = {
            let mut inner = held(&self.inner);
            if inner.back == 0 || !inner.closed {
                return;
            }
            std::mem::replace(&mut inner.back, 0)
        };
        recycle_back(back);
    }

    /// Translates what there is.
    fn run(&self) {
        #[cfg(all(windows, not(test)))]
        struct DeferGuard(bool);
        #[cfg(all(windows, not(test)))]
        impl Drop for DeferGuard {
            fn drop(&mut self) {
                crate::descriptor::host::flush_thread_table_batch();
                let _ = crate::descriptor::host::set_defer_table_batch(self.0);
            }
        }
        #[cfg(all(windows, not(test)))]
        let _defer = DeferGuard(crate::descriptor::host::set_defer_table_batch(true));
        let prof = crate::asked_for!("VICTORY_PROF_REFRESH");
        let rec_began = prof.then(std::time::Instant::now);
        let mut ran_any = false;
        let mut rec_calls = 0u64;
        let mut rec_ind_ns = 0u64;
        let mut rec_ind_n = 0u64;
        let mut rec_drw_ns = 0u64;
        let mut rec_drw_n = 0u64;
        let mut rec_dsp_ns = 0u64;
        let mut rec_dsp_n = 0u64;
        let mut rec_rc_ns = 0u64;
        let mut rec_hwrt_ns = 0u64;
        let mut rec_max_op_ns = 0u64;
        let mut rec_max_op = 0u64;
        loop {
            let (chunk, back) = {
                let mut inner = held(&self.inner);
                let Some(chunk) = inner.chunks.pop_front() else {
                    inner.scheduled = false;
                    if let Some(t) = rec_began
                        && ran_any
                    {
                        let us = t.elapsed().as_micros() as u64;
                        let prev = REC_MAX_US.fetch_max(us, Relaxed);
                        if us > prev {
                            let mut slow = held(&REC_MAX_INFO);
                            if us > slow.us {
                                *slow = SlowRec {
                                    us,
                                    calls: rec_calls,
                                    ind_us: rec_ind_ns / 1000,
                                    ind_n: rec_ind_n,
                                    drw_us: rec_drw_ns / 1000,
                                    drw_n: rec_drw_n,
                                    dsp_us: rec_dsp_ns / 1000,
                                    dsp_n: rec_dsp_n,
                                    rc_us: rec_rc_ns / 1000,
                                    hwrt_us: rec_hwrt_ns / 1000,
                                    max_op_us: rec_max_op_ns / 1000,
                                    max_op: rec_max_op,
                                };
                            }
                        }
                        if us >= 2000 {
                            REC_SLOW[0].fetch_add(1, Relaxed);
                        }
                        if us >= 5000 {
                            REC_SLOW[1].fetch_add(1, Relaxed);
                        }
                    }
                    return;
                };
                if inner.back == 0 {
                    inner.back = back_list(self.kind) as usize;
                }
                (chunk, inner.back as This)
            };
            ran_any = true;
            let (closed, chunk_prof) = self.translate_on(back, &chunk);
            if let Some(cp) = chunk_prof {
                rec_calls += cp.calls;
                rec_ind_ns += cp.ind_ns;
                rec_ind_n += cp.ind_n;
                rec_drw_ns += cp.drw_ns;
                rec_drw_n += cp.drw_n;
                rec_dsp_ns += cp.dsp_ns;
                rec_dsp_n += cp.dsp_n;
                rec_rc_ns += cp.rc_ns;
                rec_hwrt_ns += cp.hwrt_ns;
                if cp.max_op_ns > rec_max_op_ns {
                    rec_max_op_ns = cp.max_op_ns;
                    rec_max_op = cp.max_op;
                }
            }
            self.translated(chunk, closed, true);
        }
    }

    /// Waits until all that was handed over of it by now is translated.
    fn caught_up(&self) {
        let mut inner = held(&self.inner);
        let target = inner.handed;
        inner.waiters += 1;
        while inner.translated < target {
            inner = self.moved.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
        inner.waiters -= 1;
    }

    /// Translates `words` here: nothing of it is handed over nor being
    /// translated elsewhere ([`Front::here`]).
    fn translate_one(&self, words: Vec<u64>) {
        #[cfg(all(windows, not(test)))]
        struct DeferGuard(bool);
        #[cfg(all(windows, not(test)))]
        impl Drop for DeferGuard {
            fn drop(&mut self) {
                crate::descriptor::host::flush_thread_table_batch();
                let _ = crate::descriptor::host::set_defer_table_batch(self.0);
            }
        }
        #[cfg(all(windows, not(test)))]
        let _defer = DeferGuard(crate::descriptor::host::set_defer_table_batch(true));
        let back = {
            let mut inner = held(&self.inner);
            if inner.back == 0 {
                inner.back = back_list(self.kind) as usize;
            }
            inner.back as This
        };
        let (closed, _) = self.translate_on(back, &words);
        self.translated(words, closed, false);
    }

    /// [`translate`] of a stream, counted; whether it closed the list.
    fn translate_on(&self, back: This, stream: &[u64]) -> (bool, Option<ChunkProf>) {
        let began = std::time::Instant::now();
        let span = crate::timeline::span("translate list chunk");
        #[cfg(not(test))]
        let (calls, closed, cprof) = translate_prof(back, stream, || self.abandoned.load(Acquire));
        #[cfg(test)]
        let (calls, closed, cprof) = {
            let (c, cl) = tests::translate(back, stream);
            (c, cl, None)
        };
        span.end();
        let us = began.elapsed().as_micros() as u64;
        STATS[0].fetch_add(calls, Relaxed);
        STATS[1].fetch_add(us, Relaxed);
        #[cfg(feature = "diagnostics")]
        if repeat::on() {
            held(&self.inner).us += us;
        }
        (closed, cprof)
    }

    /// A stream is translated (`handed`: one that was handed over).
    fn translated(&self, chunk: Vec<u64>, closed: bool, handed: bool) {
        let mut inner = held(&self.inner);
        inner.kept.push(chunk);
        if handed {
            inner.translated += 1;
            if inner.waiters > 0 {
                self.moved.notify_all();
            }
        }
        if closed {
            inner.closed = true;
            let kept = std::mem::take(&mut inner.kept);
            crate::timeline::point("recording closed", std::ptr::from_ref(self) as u64);
            #[cfg(feature = "diagnostics")]
            let us = std::mem::take(&mut inner.us);
            self.done.store(true, Release);
            self.moved.notify_all();
            drop(inner);
            #[cfg(feature = "diagnostics")]
            if repeat::on() {
                repeat::closed(&kept, us);
            }
            give_back(kept);
            STATS[2].fetch_add(1, Relaxed);
            // (Not in the tests, which have no line.)
            #[cfg(test)]
            let _ = crate::queue::line_moved;
            #[cfg(not(test))]
            crate::queue::line_moved();
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        for chunk in &inner.chunks {
            drop_untranslated_hwrt(chunk);
        }
        give_back(inner.chunks.drain(..).chain(std::mem::take(&mut inner.kept)).collect());
        if inner.back != 0 {
            if !inner.closed {
                // Left in the middle.
                STATS[3].fetch_add(1, Relaxed);
                super::close(inner.back as This);
            }
            let back = std::mem::replace(&mut inner.back, 0);
            recycle_back(back);
        }
    }
}

/// Puts a closed backing list back in [`BACKS`] up to [`BACKS_CAP`]; beyond
/// that, returns any warm `HostList` it holds to `list::IDLE` and frees the
/// `Box<List>`.
fn recycle_back(back: usize) {
    let mut backs = held(&BACKS);
    if backs.len() < BACKS_CAP {
        backs.push(back);
        return;
    }
    drop(backs);
    #[cfg(not(test))]
    {
        // SAFETY: `back` was created by `Box::into_raw(super::boxed(...))` in
        // `back_list` and is no longer referenced by any `Recording` or `BACKS`.
        let mut boxed = unsafe { Box::from_raw(back as *mut List) };
        if let Some(host) = boxed.host.take() {
            super::return_idle_host(host);
        }
    }
}

fn give_back(streams: Vec<Vec<u64>>) {
    let mut words = held(&WORDS);
    for mut s in streams {
        if words.len() < 1024 && s.capacity() <= 16 * CHUNK {
            s.clear();
            words.push(s);
        }
    }
}

/// A list of ours, closed (in the tests: none).
#[cfg(test)]
fn back_list(_kind: u32) -> This {
    std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast()
}

/// A list of ours, closed.
#[cfg(not(test))]
fn back_list(kind: u32) -> This {
    if let Some(back) = held(&BACKS).pop() {
        // SAFETY: a list of ours nobody uses.
        unsafe { (*(back as *mut List)).kind = kind };
        return back as This;
    }
    let list: This = Box::into_raw(super::boxed(kind, std::ptr::null(), false)).cast_const().cast();
    super::close(list);
    list
}

fn start() {
    let threads = std::env::var("VICTORY_THIN_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8usize).clamp(1, 32);
    for i in 0..threads {
        let worker = move || {
            crate::cores::keep_list_worker("victory-list");
            crate::queue::no_drain_here();
            loop {
                let recording = {
                    let mut ready = held(&READY);
                    loop {
                        match ready.pop_front() {
                            Some(r) => break r,
                            None => ready = WORK.wait(ready).unwrap_or_else(|e| e.into_inner()),
                        }
                    }
                };
                crate::timeline::point("recording dequeued", std::sync::Arc::as_ptr(&recording) as u64);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recording.run())).is_err() {
                    crate::host::fail(format_args!("a thread that translates lists panicked"));
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name(format!("victory-list-{i}")).spawn(worker) {
            tracing::warn!(error = %e, "a thread less to translate lists");
        }
    }
    tracing::info!(threads, "list calls are written down and translated by threads of ours (VICTORY_THIN=1)");
}

/// Whether giant Direct command-list recordings (`>= 320` draw/dispatch ops)
/// are split into 2..=4 parallel sub-recordings with state-restore preludes at
/// `ExecuteCommandLists` (`VICTORY_THIN_SPLIT`, default on; `a143b` showed
/// single giant geometry lists taking 22–50 ms on one worker thread).
fn split_large() -> bool {
    crate::toggled!("VICTORY_THIN_SPLIT")
}

/// Shadow of title D3D12 command-list state tracked while splitting a giant
/// closed recording into parallel sub-recordings.
#[derive(Clone, Default)]
enum ShadowRoot {
    #[default]
    None,
    Table(u64),
    View(u64),
    Constants(Vec<u32>),
}

#[derive(Default)]
struct ShadowState {
    pipeline: u64,
    topology: Option<u64>,
    stencil_ref: Option<u64>,
    depth_bounds: Option<[u64; 2]>,
    sample_mask: Option<u64>,
    viewports: Option<Vec<u64>>,
    scissors: Option<Vec<u64>>,
    blend_factor: Option<Vec<u64>>,
    heaps: Option<Vec<u64>>,
    targets: Option<Vec<u64>>,
    index_buffer: Option<Vec<u64>>,
    vertex_views: [VertexView; 32],
    vertex_mask: u32,
    graphics: Vec<ShadowRoot>,
    compute: Vec<ShadowRoot>,
}

impl ShadowState {
    fn set_root(roots: &mut Vec<ShadowRoot>, slot: usize, val: ShadowRoot) {
        if slot >= 64 {
            return;
        }
        if roots.len() <= slot {
            roots.resize_with(slot + 1, ShadowRoot::default);
        }
        roots[slot] = val;
    }

    fn set_constants(roots: &mut Vec<ShadowRoot>, slot: usize, offset: usize, vals: &[u32]) {
        if slot >= 64 || offset + vals.len() > 64 {
            return;
        }
        if roots.len() <= slot {
            roots.resize_with(slot + 1, ShadowRoot::default);
        }
        let v = match &mut roots[slot] {
            ShadowRoot::Constants(v) => v,
            other => {
                *other = ShadowRoot::Constants(Vec::new());
                match other {
                    ShadowRoot::Constants(v) => v,
                    _ => unreachable!(),
                }
            }
        };
        if v.len() < offset + vals.len() {
            v.resize(offset + vals.len(), 0);
        }
        v[offset..offset + vals.len()].copy_from_slice(vals);
    }

    fn push_cmd(out: &mut Vec<u64>, op: u64, args: &[u64]) {
        out.push(op | (args.len() as u64) << 16);
        out.extend_from_slice(args);
    }

    fn push_cmd_with(out: &mut Vec<u64>, op: u64, args: &[u64], bytes: &[u8]) {
        let at = out.len();
        out.push(0);
        out.extend_from_slice(args);
        if !bytes.is_empty() {
            let from = out.len();
            out.resize(from + bytes.len().div_ceil(8), 0);
            // SAFETY: freshly grown destination slice holds `bytes.len()` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr().add(from).cast(), bytes.len());
            }
        }
        let len = (out.len() - at - 1) as u64;
        out[at] = op | len << 16;
    }

    fn apply(&mut self, op: u64, full: &[u64], w: &[u64]) -> bool {
        if op == RESET || op == Plain::SET_PIPELINE as u64 {
            self.pipeline = w.first().copied().unwrap_or(0);
        } else if op == Plain::TOPOLOGY as u64 {
            self.topology = w.first().copied();
        } else if op == Plain::STENCIL_REF as u64 {
            self.stencil_ref = w.first().copied();
        } else if op == Plain::DEPTH_BOUNDS as u64 && w.len() >= 2 {
            self.depth_bounds = Some([w[0], w[1]]);
        } else if op == Plain::SAMPLE_MASK as u64 {
            self.sample_mask = w.first().copied();
        } else if op == Plain::GRAPHICS_TABLE as u64 && w.len() >= 2 {
            Self::set_root(&mut self.graphics, w[0] as usize, ShadowRoot::Table(w[1]));
        } else if op == Plain::COMPUTE_TABLE as u64 && w.len() >= 2 {
            Self::set_root(&mut self.compute, w[0] as usize, ShadowRoot::Table(w[1]));
        } else if op == Plain::GRAPHICS_VIEW as u64 && w.len() >= 2 {
            Self::set_root(&mut self.graphics, w[0] as usize, ShadowRoot::View(w[1]));
        } else if op == Plain::COMPUTE_VIEW as u64 && w.len() >= 2 {
            Self::set_root(&mut self.compute, w[0] as usize, ShadowRoot::View(w[1]));
        } else if op == Plain::GRAPHICS_CONSTANT as u64 && w.len() >= 3 {
            Self::set_constants(&mut self.graphics, w[0] as usize, w[2] as usize, &[w[1] as u32]);
        } else if op == Plain::COMPUTE_CONSTANT as u64 && w.len() >= 3 {
            Self::set_constants(&mut self.compute, w[0] as usize, w[2] as usize, &[w[1] as u32]);
        } else if op == GRAPHICS_CONSTANTS && w.len() >= 2 {
            let slot = w[0] as u32 as usize;
            let offset = (w[0] >> 32) as u32 as usize;
            let count = w[1] as usize;
            if count > 0 {
                if (w.len() - 2) * 8 < count * 4 {
                    return false;
                }
                // SAFETY: `w[2..]` contains at least `count * 4` bytes of `u32` values.
                let vals = unsafe { std::slice::from_raw_parts(w[2..].as_ptr().cast::<u32>(), count) };
                Self::set_constants(&mut self.graphics, slot, offset, vals);
            }
        } else if op == COMPUTE_CONSTANTS && w.len() >= 2 {
            let slot = w[0] as u32 as usize;
            let offset = (w[0] >> 32) as u32 as usize;
            let count = w[1] as usize;
            if count > 0 {
                if (w.len() - 2) * 8 < count * 4 {
                    return false;
                }
                // SAFETY: `w[2..]` contains at least `count * 4` bytes of `u32` values.
                let vals = unsafe { std::slice::from_raw_parts(w[2..].as_ptr().cast::<u32>(), count) };
                Self::set_constants(&mut self.compute, slot, offset, vals);
            }
        } else if op == VIEWPORTS {
            self.viewports = Some(full.to_vec());
        } else if op == SCISSORS {
            self.scissors = Some(full.to_vec());
        } else if op == BLEND_FACTOR {
            self.blend_factor = Some(full.to_vec());
        } else if op == HEAPS {
            self.heaps = Some(full.to_vec());
        } else if op == TARGETS {
            self.targets = Some(full.to_vec());
        } else if op == INDEX_BUFFER {
            self.index_buffer = Some(full.to_vec());
        } else if op == VERTEX_BUFFERS && w.len() >= 2 {
            let start = w[0] as u32 as usize;
            let count = (w[0] >> 32) as u32 as usize;
            let given = w[1] != 0;
            if !given {
                for i in 0..count {
                    if let Some(slot) = self.vertex_views.get_mut(start + i) {
                        *slot = VertexView::default();
                        self.vertex_mask &= !(1u32 << (start + i));
                    }
                }
            } else if count > 0 {
                if (w.len() - 2) * 8 < count * size_of::<VertexView>() {
                    return false;
                }
                // SAFETY: `w[2..]` holds `count` `VertexView` structs written by `put_with`.
                let views = unsafe { std::slice::from_raw_parts(w[2..].as_ptr().cast::<VertexView>(), count) };
                for (i, &v) in views.iter().enumerate() {
                    if let Some(slot) = self.vertex_views.get_mut(start + i) {
                        *slot = v;
                        self.vertex_mask |= 1u32 << (start + i);
                    }
                }
            }
        }
        true
    }

    fn emit_prelude(&self, out: &mut Vec<u64>) {
        Self::push_cmd(out, RESET, &[self.pipeline]);
        if let Some(cmd) = &self.heaps {
            out.extend_from_slice(cmd);
        }
        if let Some(cmd) = &self.targets {
            out.extend_from_slice(cmd);
        }
        if let Some(cmd) = &self.viewports {
            out.extend_from_slice(cmd);
        }
        if let Some(cmd) = &self.scissors {
            out.extend_from_slice(cmd);
        }
        if let Some(v) = self.topology {
            Self::push_cmd(out, Plain::TOPOLOGY as u64, &[v]);
        }
        if let Some(cmd) = &self.blend_factor {
            out.extend_from_slice(cmd);
        }
        if let Some(v) = self.stencil_ref {
            Self::push_cmd(out, Plain::STENCIL_REF as u64, &[v]);
        }
        if let Some(bounds) = self.depth_bounds {
            Self::push_cmd(out, Plain::DEPTH_BOUNDS as u64, &bounds);
        }
        if let Some(v) = self.sample_mask {
            Self::push_cmd(out, Plain::SAMPLE_MASK as u64, &[v]);
        }
        if let Some(cmd) = &self.index_buffer {
            out.extend_from_slice(cmd);
        }
        if self.vertex_mask != 0 {
            let count = (32 - self.vertex_mask.leading_zeros()) as usize;
            // SAFETY: `self.vertex_views[..count]` is plain POD bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts(self.vertex_views.as_ptr().cast::<u8>(), count * size_of::<VertexView>())
            };
            Self::push_cmd_with(out, VERTEX_BUFFERS, &[(count as u64) << 32, 1], bytes);
        }
        for (is_compute, roots) in [(false, &self.graphics), (true, &self.compute)] {
            for (slot, root) in roots.iter().enumerate() {
                let s = slot as u64;
                match root {
                    ShadowRoot::None => {}
                    ShadowRoot::Table(h) => {
                        let op = if is_compute { Plain::COMPUTE_TABLE } else { Plain::GRAPHICS_TABLE } as u64;
                        Self::push_cmd(out, op, &[s, *h]);
                    }
                    ShadowRoot::View(a) => {
                        let op = if is_compute { Plain::COMPUTE_VIEW } else { Plain::GRAPHICS_VIEW } as u64;
                        Self::push_cmd(out, op, &[s, *a]);
                    }
                    ShadowRoot::Constants(vals) if !vals.is_empty() => {
                        let op = if is_compute { COMPUTE_CONSTANTS } else { GRAPHICS_CONSTANTS };
                        // SAFETY: `vals` is a contiguous `u32` slice.
                        let bytes = unsafe {
                            std::slice::from_raw_parts(vals.as_ptr().cast::<u8>(), vals.len() * 4)
                        };
                        Self::push_cmd_with(out, op, &[s, vals.len() as u64], bytes);
                    }
                    ShadowRoot::Constants(_) => {}
                }
            }
        }
    }
}

#[inline]
fn is_split_work_op(op: u64) -> bool {
    op == Plain::EXECUTE_INDIRECT as u64
        || op == Plain::DRAW as u64
        || op == Plain::DRAW_INDEXED as u64
        || op == Plain::DISPATCH_MESH as u64
        || op == Plain::DISPATCH_MESH_X as u64
        || op == Plain::DISPATCH as u64
        || op == Plain::DISPATCH_X as u64
}

#[inline]
fn is_unsplittable_op(op: u64) -> bool {
    // Note: `UPLOAD` only pushes its `Box<Upload>` onto the sub-recording's
    // `HostList::uploads` to keep upload memory alive until the submission's
    // GPU fence retires; all split sub-recordings run in the same submission.
    op == EXTERNAL
        || op == HWRT
        || op == Plain::WAIT_VALUE as u64
        || op == Plain::WAIT_VALUE64 as u64
}

/// Splits a giant deferred Direct recording (`>= 240` draw/dispatch ops) into
/// `2..=6` independent `Recording`s with exact state-restore preludes so
/// multiple `victory-list-*` threads translate it in parallel. Post `CPU-13A`
/// (cross-list `shared_root_srvs`, persistent `cbv_made`, 64 B `ListView`),
/// raising `MAX_SLICES` to `6` and lowering the entry threshold to `240/180`
/// splits both `248`-indirect single lists and `1,400+`-indirect mega-lists
/// to cut `rec_max` and `lane_wait: rec` without `a146a`'s `160/120` fragmentation.
fn split_recording(rec: Arc<Recording>) -> Vec<Arc<Recording>> {
    const MIN_WORDS: usize = 2_400;
    const MIN_WORK_OPS: usize = 240;
    const TARGET_OPS_PER_SLICE: usize = 180;
    const MAX_SLICES: usize = 6;

    if rec.kind != 0 || rec.done() {
        return vec![rec];
    }
    let (work_ops, chunks): (usize, Vec<Vec<u64>>) = {
        let mut inner = held(&rec.inner);
        if inner.scheduled || inner.back != 0 || inner.words < MIN_WORDS || inner.chunks.is_empty() {
            drop(inner);
            return vec![rec];
        }
        // Pass 1: validate structure & count work ops before taking chunks out.
        let mut work_ops = 0usize;
        let mut resets = 0usize;
        let mut closes = 0usize;
        let mut first_op = u64::MAX;
        let mut last_op = u64::MAX;
        for chunk in &inner.chunks {
            let mut i = 0;
            while i < chunk.len() {
                let head = chunk[i];
                let (op, len) = (head & 0xffff, (head >> 16) as usize);
                if i + 1 + len > chunk.len() || is_unsplittable_op(op) {
                    drop(inner);
                    return vec![rec];
                }
                if first_op == u64::MAX {
                    first_op = op;
                }
                last_op = op;
                if op == RESET {
                    resets += 1;
                } else if op == CLOSE {
                    closes += 1;
                } else if is_split_work_op(op) {
                    work_ops += 1;
                }
                i += 1 + len;
            }
        }
        if work_ops < MIN_WORK_OPS || resets != 1 || closes != 1 || first_op != RESET || last_op != CLOSE {
            drop(inner);
            return vec![rec];
        }
        (work_ops, inner.chunks.drain(..).collect())
    };

    // Pass 2: build `slices` sub-recordings with exact D3D12 state preludes.
    let slices = (work_ops / TARGET_OPS_PER_SLICE).clamp(2, MAX_SLICES);
    let target = work_ops.div_ceil(slices);

    let mut state = ShadowState::default();
    let mut parts: Vec<Vec<u64>> = Vec::with_capacity(slices);
    let mut cur: Vec<u64> = Vec::with_capacity(DEFER_CHUNK);
    let mut cur_ops = 0usize;
    let mut ok = true;

    'outer: for chunk in &chunks {
        let mut i = 0;
        while i < chunk.len() {
            let head = chunk[i];
            let (op, len) = (head & 0xffff, (head >> 16) as usize);
            let full = &chunk[i..i + 1 + len];
            let w = &chunk[i + 1..i + 1 + len];
            i += 1 + len;

            if !state.apply(op, full, w) {
                ok = false;
                break 'outer;
            }
            cur.extend_from_slice(full);
            if is_split_work_op(op) {
                cur_ops += 1;
                if cur_ops >= target && parts.len() + 1 < slices {
                    ShadowState::push_cmd(&mut cur, CLOSE, &[]);
                    parts.push(cur);
                    cur = Vec::with_capacity(DEFER_CHUNK);
                    state.emit_prelude(&mut cur);
                    cur_ops = 0;
                }
            }
        }
    }
    if !ok {
        // Put original chunks back intact and fall back without splitting.
        held(&rec.inner).chunks.extend(chunks);
        return vec![rec];
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    give_back(chunks);

    let mut out = Vec::with_capacity(parts.len());
    for words in parts {
        let wlen = words.len();
        let sub = Arc::new(Recording::new(rec.kind));
        {
            let mut inner = held(&sub.inner);
            inner.words = wlen;
            inner.chunks.push_back(words);
            inner.handed = 1;
        }
        out.push(sub);
    }
    THIN_SPLITS[0].fetch_add(1, Relaxed);
    THIN_SPLITS[1].fetch_add(out.len() as u64, Relaxed);
    out
}

/// The recordings of submitted lists, in order (one that was not begun is left
/// out). When [`translate_at_submit`] is active, all recordings in the
/// submission are scheduled onto [`READY`] together right here so workers
/// translate them in parallel only after the title has finalised their
/// descriptors and upload data.
pub(crate) fn submitted(lists: &[This]) -> Arc<[Arc<Recording>]> {
    let mut to_schedule: Vec<(usize, Arc<Recording>)> = Vec::new();
    let mut recs: Vec<Arc<Recording>> = Vec::with_capacity(lists.len());
    let do_split = split_large();
    for &l in lists {
        if l.is_null() {
            continue;
        }
        // SAFETY: the title passes its lists, which nobody records into now.
        let front = unsafe { &mut (*l.cast_mut().cast::<List>()).thin };
        front.close();
        front.submitted = true;
        let Some(rec) = front.recording.clone() else {
            continue;
        };
        if front.defer_until_submit {
            let parts = if do_split { split_recording(rec) } else { vec![rec] };
            for part in parts {
                if let Some(weight) = part.mark_ready() {
                    to_schedule.push((weight, part.clone()));
                }
                recs.push(part);
            }
        } else {
            recs.push(rec);
        }
    }
    let recs: Arc<[Arc<Recording>]> = recs.into();
    let n = to_schedule.len();
    if n > 0 {
        if n > 1 {
            // Longest-Processing-Time-first (LPT): enqueue heavy recordings
            // first so giant indirect/draw lists start on the first idle
            // workers instead of sitting at the tail and stalling `lane_wait: rec`.
            to_schedule.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        }
        {
            let mut ready = held(&READY);
            for (_, rec) in to_schedule {
                crate::timeline::point("recording queued", std::sync::Arc::as_ptr(&rec) as u64);
                ready.push_back(rec);
            }
        }
        if n == 1 {
            WORK.notify_one();
        } else {
            WORK.notify_all();
        }
    }
    recs
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if !wanted() || !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64 / frames).collect();
    tracing::info!(
        "list calls translated by threads of ours per frame (VICTORY_THIN): {:.0} in {:.1} ms (all threads), {:.1} lists, {:.1} pieces; left in the middle {:.2}; bake draws translated at the call {:.2} ({:.0} since the last line), the title waited {:.2} ms a frame before them (VICTORY_THIN_BAKE={}); repeated state calls left out {:.0}",
        s[0],
        s[1] / 1000.0,
        s[2],
        CHUNKS.swap(0, Relaxed) as f64 / frames,
        s[3],
        s[4],
        s[4] * frames,
        s[5] / 1000.0,
        in_order(),
        REPEATS.swap(0, Relaxed) as f64 / frames
    );
    if crate::asked_for!("VICTORY_PROF_REFRESH") {
        let p: Vec<f64> = THIN_PROF.iter().map(|a| a.swap(0, Relaxed) as f64 / 1000.0 / frames).collect();
        let c: Vec<f64> = THIN_PROF_N.iter().map(|a| a.swap(0, Relaxed) as f64 / frames).collect();
        let bind_ms = p[3] + p[4] + p[5] + p[6] + p[7] + p[8];
        let bind_c = c[3] + c[4] + c[5] + c[6] + c[7] + c[8];
        let max_rec_ms = REC_MAX_US.swap(0, Relaxed) as f64 / 1000.0;
        let slow2 = REC_SLOW[0].swap(0, Relaxed) as f64 / frames;
        let slow5 = REC_SLOW[1].swap(0, Relaxed) as f64 / frames;
        let sp0 = THIN_SPLITS[0].swap(0, Relaxed) as f64 / frames;
        let sp1 = THIN_SPLITS[1].swap(0, Relaxed) as f64 / frames;
        let sr = std::mem::take(&mut *held(&REC_MAX_INFO));
        let ck: Vec<f64> = crate::descriptor::host::LIST_COLD_KIND
            .iter()
            .map(|a| a.swap(0, Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "thin_prof/f (thread-ms / calls): draw={:.1}ms/{:.0} dispatch={:.1}ms/{:.0} indirect={:.1}ms/{:.0} bind={:.1}ms/{:.0} [pipe={:.1} tbl={:.1} vc={:.1} rtv={:.1} bar={:.1} st={:.1}] reset_close={:.1}ms/{:.0} hwrt={:.1}ms/{:.0} other={:.1}ms/{:.0} | rec_max={:.2}ms[c={} ind={:.1}/{}, drw={:.1}/{}, dsp={:.1}/{}, rc={:.1}, hwrt={:.1}, maxop={:.2}ms/op={}] (>2ms={:.1}/f >5ms={:.1}/f split={:.1}->{:.1}/f) | cold/f(ot={:.0} ob={:.0} pt={:.0} pb={:.0} exact={:.0} ep={:.2} ov={:.2})",
            p[0], c[0], p[1], c[1], p[2], c[2], bind_ms, bind_c, p[3], p[4], p[5], p[6], p[7], p[8], p[9], c[9], p[10], c[10], p[11], c[11],
            max_rec_ms, sr.calls, sr.ind_us as f64 / 1000.0, sr.ind_n, sr.drw_us as f64 / 1000.0, sr.drw_n,
            sr.dsp_us as f64 / 1000.0, sr.dsp_n, sr.rc_us as f64 / 1000.0, sr.hwrt_us as f64 / 1000.0,
            sr.max_op_us as f64 / 1000.0, sr.max_op, slow2, slow5, sp0, sp1,
            ck[0], ck[1], ck[2], ck[3], ck[6], ck[4], ck[5]
        );
        crate::draw::prof_line(frames);
    }
    #[cfg(feature = "diagnostics")]
    if repeat::on() {
        repeat::line(frames);
    }
}

/// Per-op-category thread-us and call counts when `VICTORY_PROF_REFRESH=1`:
/// 0=draw/mesh, 1=dispatch, 2=indirect, 3=set_pipeline, 4=tables,
/// 5=views/constants, 6=targets, 7=barriers, 8=other_bind_state,
/// 9=reset/close, 10=hwrt, 11=other.
static THIN_PROF: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
static THIN_PROF_N: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// Longest single `Recording::run` in this log window (us) and count of runs >= 2 ms / >= 5 ms.
static REC_MAX_US: AtomicU64 = AtomicU64::new(0);
static REC_SLOW: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static THIN_SPLITS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static REC_MAX_INFO: Mutex<SlowRec> = Mutex::new(SlowRec::ZERO);

#[derive(Default, Clone, Copy)]
struct SlowRec {
    us: u64,
    calls: u64,
    ind_us: u64,
    ind_n: u64,
    drw_us: u64,
    drw_n: u64,
    dsp_us: u64,
    dsp_n: u64,
    rc_us: u64,
    hwrt_us: u64,
    max_op_us: u64,
    max_op: u64,
}

impl SlowRec {
    const ZERO: Self = Self {
        us: 0,
        calls: 0,
        ind_us: 0,
        ind_n: 0,
        drw_us: 0,
        drw_n: 0,
        dsp_us: 0,
        dsp_n: 0,
        rc_us: 0,
        hwrt_us: 0,
        max_op_us: 0,
        max_op: 0,
    };
}

#[derive(Default, Clone, Copy)]
struct ChunkProf {
    calls: u64,
    ind_ns: u64,
    ind_n: u64,
    drw_ns: u64,
    drw_n: u64,
    dsp_ns: u64,
    dsp_n: u64,
    rc_ns: u64,
    hwrt_ns: u64,
    max_op_ns: u64,
    max_op: u64,
}

#[inline]
fn prof_bucket(op: u64) -> usize {
    if op == Plain::DRAW as u64
        || op == Plain::DRAW_INDEXED as u64
        || op == Plain::DISPATCH_MESH as u64
        || op == Plain::DISPATCH_MESH_X as u64
    {
        0
    } else if op == Plain::DISPATCH as u64 || op == Plain::DISPATCH_X as u64 {
        1
    } else if op == Plain::EXECUTE_INDIRECT as u64 {
        2
    } else if op == Plain::SET_PIPELINE as u64 {
        3
    } else if op == Plain::COMPUTE_TABLE as u64 || op == Plain::GRAPHICS_TABLE as u64 {
        4
    } else if op == Plain::COMPUTE_VIEW as u64
        || op == Plain::GRAPHICS_VIEW as u64
        || op == Plain::COMPUTE_CONSTANT as u64
        || op == Plain::GRAPHICS_CONSTANT as u64
        || op == COMPUTE_CONSTANTS
        || op == GRAPHICS_CONSTANTS
    {
        5
    } else if op == TARGETS {
        6
    } else if op == BARRIER || op == BARRIER_GROUPS {
        7
    } else if op == HEAPS
        || op == VIEWPORTS
        || op == SCISSORS
        || op == INDEX_BUFFER
        || op == VERTEX_BUFFERS
    {
        8
    } else if op == RESET || op == CLOSE {
        9
    } else if op == HWRT {
        10
    } else {
        11
    }
}

#[inline]
fn front<'a>(this: This) -> &'a mut Front {
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time.
    unsafe { &mut (*this.cast_mut().cast::<List>()).thin }
}

/// An argument as a word.
trait Word: Copy {
    fn word(self) -> u64;
    fn unword(w: u64) -> Self;
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
        #[inline]
        fn unword(w: u64) -> Self { w as $t }
    })* };
}
words!(u8, u32, i32, u64, This);
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
    #[inline]
    fn unword(w: u64) -> Self {
        f32::from_bits(w as u32)
    }
}

/// Whether a state call written again right after itself is left out of the
/// stream (`VICTORY_THIN_COALESCE=1`, off by default).
fn coalesce() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_COALESCE").is_some_and(|v| v == "1"))
}

/// Calls left out as repeats since the last line of the log.
static REPEATS: AtomicU64 = AtomicU64::new(0);

/// Whether the call `op` with `args` is the one that begins at `last` in
/// `words` once more, with nothing written since, and run twice in a row it
/// does what it does run once: true of the plain ops up to `SET_PIPELINE`
/// (root arguments, the pipeline, topology, stencil reference, depth
/// bounds). Draws, dispatches, copies, writes and waits behind them do their
/// work each time and are never left out.
fn repeats(words: &[u64], last: Option<usize>, op: u64, args: &[u64]) -> bool {
    op <= Plain::SET_PIPELINE as u64
        && last.is_some_and(|at| {
            words.len() == at + 1 + args.len()
                && words[at] == op | (args.len() as u64) << 16
                && words[at + 1..] == *args
        })
}

/// The methods whose arguments are all plain values: the one the title calls,
/// and the call made of it later.
macro_rules! plain {
    ($($op:ident $name:ident = $was:path, ($($a:ident: $t:ty),*);)*) => {
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        enum Plain { $($op),* , END }
        $(pub(super) extern "system" fn $name(this: This $(, $a: $t)*) {
            front(this).put(Plain::$op as u64, &[$(Word::word($a)),*]);
        })*
        /// Whether `op` was one of them; done on `list`.
        #[inline]
        fn run_plain(op: u64, list: This, w: &[u64]) -> bool {
            match op {
                $(n if n == Plain::$op as u64 => {
                    let mut words = w.iter();
                    $(let $a: $t = Word::unword(words.next().copied().unwrap_or(0));)*
                    let _ = words;
                    $was(list $(, $a)*);
                })*
                _ => return false,
            }
            true
        }
    };
}

plain! {
    TOPOLOGY topology = state::topology, (v: u32);
    STENCIL_REF stencil_ref = state::stencil_ref, (v: u32);
    DEPTH_BOUNDS depth_bounds = state::depth_bounds, (min: f32, max: f32);
    COMPUTE_TABLE compute_table = state::compute_table, (slot: u32, handle: u64);
    GRAPHICS_TABLE graphics_table = state::graphics_table, (slot: u32, handle: u64);
    COMPUTE_CONSTANT compute_constant = state::compute_constant, (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant = state::graphics_constant, (slot: u32, value: u32, offset: u32);
    COMPUTE_VIEW compute_view = state::compute_view, (slot: u32, address: u64);
    GRAPHICS_VIEW graphics_view = state::graphics_view, (slot: u32, address: u64);
    SET_PIPELINE put_pipeline = super::set_pipeline, (pipeline: This);
    DRAW draw = state::draw, (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed = state::draw_indexed, (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch = state::dispatch, (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x = super::dispatch_x, (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh = state::dispatch_mesh, (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x = state::dispatch_mesh_x, (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region = super::copy_buffer_region, (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource = super::copy_resource, (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x = super::copy_resource_x, (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory = super::copy_memory, (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve = super::resolve, (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    RESOLVE_QUERIES resolve_queries = super::resolve_queries, (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
    EXECUTE_INDIRECT execute_indirect = super::execute_indirect, (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 = super::write32, (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 = super::write64, (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value = super::wait_value, (address: u64, comparison: u32, reference: u64);
    WAIT_VALUE64 wait_value64 = super::wait_value64, (address: u64, comparison: u32, reference: u64);
    SYNC sync = super::sync, (flags: u32, control: u32, address: u64, size: u64);
    SAMPLE_MASK sample_mask = super::sample_mask_x, (mask: u64);
}

const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}
const RESET: u64 = after(0);
const CLOSE: u64 = after(1);
const UPLOAD: u64 = after(2);
const BARRIER: u64 = after(3);
const BARRIER_GROUPS: u64 = after(4);
const VIEWPORTS: u64 = after(5);
const SCISSORS: u64 = after(6);
const BLEND_FACTOR: u64 = after(7);
const HEAPS: u64 = after(8);
const COMPUTE_CONSTANTS: u64 = after(9);
const GRAPHICS_CONSTANTS: u64 = after(10);
const INDEX_BUFFER: u64 = after(11);
const VERTEX_BUFFERS: u64 = after(12);
const TARGETS: u64 = after(13);
const CLEAR_RTV: u64 = after(14);
const CLEAR_DSV: u64 = after(15);
const COPY_TEXTURE: u64 = after(16);
/// Work of ours (`super::external`), boxed.
const EXTERNAL: u64 = after(17);

/// Writes down work of ours at this place of a title list's stream
/// ([`super::external`]); gives it back if the list is not written down.
pub(super) fn put_external(this: This, work: super::External) -> Result<(), super::External> {
    if !wanted() || !on() {
        return Err(work);
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return Err(work);
    }
    front.put(EXTERNAL, &[Box::into_raw(Box::new(work)) as u64]);
    Ok(())
}

const HWRT: u64 = after(18);

/// Appends a hardware RT acceleration-structure operation to the thin stream.
pub(super) fn record_hwrt(this: This, op: crate::hwrt::HwRtOp) {
    let raw = Box::into_raw(Box::new(op)) as u64;
    let f = front(this);
    if f.closed || f.recording.is_none() {
        // SAFETY: we just boxed it and did not enqueue it.
        drop(unsafe { Box::from_raw(raw as *mut crate::hwrt::HwRtOp) });
        return;
    }
    f.put(HWRT, &[raw]);
}

/// Drops any untranslated `HWRT` boxed ops in an abandoned chunk.
fn drop_untranslated_hwrt(stream: &[u64]) {
    let mut i = 0;
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        if op == HWRT && len >= 1 && i + 1 < stream.len() {
            // SAFETY: boxed by `record_hwrt` and never consumed by `translate`.
            drop(unsafe { Box::from_raw(stream[i + 1] as *mut crate::hwrt::HwRtOp) });
        }
        i += 1 + len;
    }
}

/// The bytes of `count` things at `items` (none if null).
fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Where the things are in a stream (null for none).
fn at<T>(w: &[u64], from: usize, count: usize) -> *const T {
    if count == 0 || from >= w.len() { std::ptr::null() } else { w[from..].as_ptr().cast() }
}

/// [`at`] where an empty array is not null.
fn at_or<T>(w: &[u64], from: usize) -> *const T {
    // SAFETY: at most one past the end.
    unsafe { w.as_ptr().add(from.min(w.len())).cast() }
}

/// A view's record as it is now (zeros for no view), so that its slot may be
/// written again: the copy stands for the handle.
fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a descriptor slot the title passes (they are larger).
        unsafe {
            std::ptr::copy_nonoverlapping(handle as *const u8, words.as_mut_ptr().cast(), size_of::<RtvRecord>())
        };
    }
    words
}
const RECORD: usize = size_of::<RtvRecord>().div_ceil(8);

extern "system" fn set_pipeline(this: This, pipeline: This) {
    // Before it is written down: the bind is the first call translated at
    // the call, or the first written down again ([`in_order`]).
    front(this).bound(bakes(pipeline));
    put_pipeline(this, pipeline);
}
extern "system" fn list_close(this: This) -> HRESULT {
    front(this).close();
    S_OK
}
extern "system" fn list_reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our lists.
    let kind = unsafe { (*this.cast::<List>()).kind };
    front(this).begin(kind, pipeline);
    S_OK
}
extern "system" fn list_reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    list_reset(this, allocator, pipeline)
}
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let place = unsafe { start.add(start.align_offset(align)) };
    front.put(UPLOAD, &[Box::into_raw(Box::new(block)) as u64]);
    place
}
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        front(this).put_with(BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    if count > 0 && crate::host::place::narrow_groups() {
        match super::pack_barrier_groups(count, groups) {
            super::PackedGroups::Skip => {
                crate::host::place::NARROW_STATS[1].fetch_add(1, Relaxed);
                // Keep a zero-item marker so replay still invokes `state.synced()`.
                front(this).put(BARRIER_GROUPS, &[1u64 << 63]);
                return;
            }
            super::PackedGroups::Narrow(items) => {
                front(this).put_with(
                    BARRIER_GROUPS,
                    &[u64::from(items.len() as u32) | (1u64 << 63)],
                    &[bytes_of(items.as_ptr(), items.len())],
                );
                return;
            }
            super::PackedGroups::Global => {}
        }
    }
    front(this).put(BARRIER_GROUPS, &[u64::from(count)]);
}
extern "system" fn viewports(this: This, count: u32, items: *const D3D12_VIEWPORT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn scissors(this: This, count: u32, items: *const RECT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(HEAPS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
fn constants(this: This, op: u64, slot: u32, count: u32, values: *const u32, offset: u32) {
    let count = if values.is_null() { 0 } else { count };
    front(this).put_with(
        op,
        &[u64::from(slot) | u64::from(offset) << 32, u64::from(count)],
        &[bytes_of(values, count as usize)],
    );
}
extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, COMPUTE_CONSTANTS, slot, count, values, offset);
}
extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, GRAPHICS_CONSTANTS, slot, count, values, offset);
}
extern "system" fn index_buffer(this: This, view: *const IndexView) {
    let given = !view.is_null();
    front(this).put_with(INDEX_BUFFER, &[u64::from(given)], &[bytes_of(view, usize::from(given))]);
}
extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    let given = !views.is_null();
    front(this).put_with(
        VERTEX_BUFFERS,
        &[u64::from(start) | u64::from(count) << 32, u64::from(given)],
        &[bytes_of(views, count as usize)],
    );
}
extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let count = if handles.is_null() { 0 } else { (count as usize).min(8) };
    // SAFETY: the title passes a handle or null.
    let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
    let mut records = [0u64; RECORD * 9];
    let mut present = 0u64;
    for i in 0..count {
        // SAFETY: the title passes `count` handles, or the first of a range
        // of views of 128 bytes.
        let handle = unsafe { if one_range != 0 { *handles + 128 * i as u64 } else { *handles.add(i) } };
        present |= u64::from(handle != 0) << i;
        records[i * RECORD..(i + 1) * RECORD].copy_from_slice(&record(handle));
    }
    records[count * RECORD..(count + 1) * RECORD].copy_from_slice(&record(depth));
    let records = &records[..(count + 1) * RECORD];
    front(this).put_with(
        TARGETS,
        &[count as u64, present, u64::from(depth != 0)],
        &[bytes_of(records.as_ptr(), records.len())],
    );
}
extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const Rect) {
    if handle == 0 || color.is_null() {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_RTV,
        &[u64::from(count)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(color, 1), bytes_of(rects, count as usize)],
    );
}
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    if handle == 0 {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_DSV,
        &[u64::from(count), u64::from(flags) | u64::from(stencil) << 32, Word::word(depth)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(rects, count as usize)],
    );
}
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let boxed = !source_box.is_null();
    front(this).put_with(
        COPY_TEXTURE,
        &[u64::from(x) | u64::from(y) << 32, u64::from(z) | u64::from(boxed) << 32],
        &[bytes_of(dst, 1), bytes_of(src, 1), bytes_of(source_box, usize::from(boxed))],
    );
}
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

/// Makes the calls of a stream on `list`: how many, and whether the last one
/// closed it. Once `left` says so only what must not be lost is done.
#[cfg(test)]
fn translate(list: This, stream: &[u64], left: impl Fn() -> bool) -> (u64, bool) {
    let (calls, closed, _) = translate_prof(list, stream, left);
    (calls, closed)
}

fn translate_prof(list: This, stream: &[u64], left: impl Fn() -> bool) -> (u64, bool, Option<ChunkProf>) {
    let (mut i, mut calls, mut closed) = (0, 0, false);
    let mut skip = left();
    let prof = crate::asked_for!("VICTORY_PROF_REFRESH");
    let mut local_ns = [0u64; 12];
    let mut local_n = [0u64; 12];
    let mut max_op_ns = 0u64;
    let mut max_op = 0u64;
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        let w = &stream[i + 1..i + 1 + len];
        i += 1 + len;
        calls += 1;
        if calls % 64 == 0 {
            skip = left();
        }
        let t0 = prof.then(std::time::Instant::now);
        if op == UPLOAD {
            // SAFETY: made by `allocate_upload`, named once.
            let block = *unsafe { Box::from_raw(w[0] as *mut Upload) };
            // SAFETY: a list of ours.
            let uploads = unsafe { &(*list.cast::<List>()).uploads };
            held(uploads).push(block);
        } else if op == EXTERNAL {
            // SAFETY: made by `put_external`, named once.
            let work = *unsafe { Box::from_raw(w[0] as *mut super::External) };
            // (A recording let go of drops it unrun.)
            if !skip {
                super::run_external(list, work);
            }
        } else if op == HWRT {
            // SAFETY: boxed by `record_hwrt`, consumed once.
            let hw = *unsafe { Box::from_raw(w[0] as *mut crate::hwrt::HwRtOp) };
            if !skip {
                super::with_state(list, |host, state| crate::hwrt::execute_op(host, state, hw));
            }
        } else if !(skip && op != CLOSE && op != RESET) && !run_plain(op, list, w) {
            let n = w.first().map_or(0, |&n| n as usize);
            match op {
                RESET => {
                    // (Only whether there is an allocator is looked at.)
                    let allocator: This = std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast();
                    super::reset(list, allocator, w[0] as This);
                }
                CLOSE => {
                    super::close(list);
                    closed = true;
                }
                BARRIER => {
                    super::barrier(list, n as u32, at_or(w, 1));
                }
                BARRIER_GROUPS => {
                    if w[0] & (1u64 << 63) != 0 {
                        super::replay_narrow_barrier_groups(list, (w[0] & 0xFFFF_FFFF) as usize, at_or(w, 1));
                    } else {
                        super::barrier_groups(list, n as u32, std::ptr::null());
                    }
                }
                VIEWPORTS => state::viewports(list, n as u32, at(w, 1, n)),
                SCISSORS => state::scissors(list, n as u32, at(w, 1, n)),
                BLEND_FACTOR => state::blend_factor(list, at(w, 1, n)),
                HEAPS => state::heaps(list, n as u32, at(w, 1, n)),
                COMPUTE_CONSTANTS => {
                    state::compute_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
                }
                GRAPHICS_CONSTANTS => {
                    state::graphics_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
                }
                INDEX_BUFFER => state::index_buffer(list, at(w, 1, n)),
                VERTEX_BUFFERS => {
                    let views = if w[1] != 0 { at_or(w, 2) } else { std::ptr::null() };
                    state::vertex_buffers(list, w[0] as u32, (w[0] >> 32) as u32, views);
                }
                TARGETS => {
                    let mut handles = [0u64; 8];
                    let place = |k: usize| w[3 + k * RECORD..].as_ptr() as u64;
                    for (k, h) in handles.iter_mut().enumerate().take(n) {
                        if w[1] >> k & 1 != 0 {
                            *h = place(k);
                        }
                    }
                    let depth = if w[2] != 0 { place(n) } else { 0 };
                    state::targets(list, n as u32, handles.as_ptr(), 0, &depth);
                }
                CLEAR_RTV => {
                    super::clear_rtv(
                        list,
                        w[1..].as_ptr() as u64,
                        at_or(w, 1 + RECORD),
                        n as u32,
                        at(w, 1 + RECORD + 2, n),
                    );
                }
                CLEAR_DSV => {
                    super::clear_dsv(
                        list,
                        w[3..].as_ptr() as u64,
                        w[1] as u32,
                        Word::unword(w[2]),
                        (w[1] >> 32) as u8,
                        n as u32,
                        at(w, 3 + RECORD, n),
                    );
                }
                COPY_TEXTURE => {
                    let step = size_of::<CopyLocation>().div_ceil(8);
                    let boxed = (w[1] >> 32) as usize;
                    super::copy_texture_region(
                        list,
                        at_or(w, 2),
                        w[0] as u32,
                        (w[0] >> 32) as u32,
                        w[1] as u32,
                        at_or(w, 2 + step),
                        at(w, 2 + 2 * step, boxed),
                    );
                }
                _ => {}
            }
        }
        if let Some(t0) = t0 {
            let ns = t0.elapsed().as_nanos() as u64;
            let b = prof_bucket(op);
            local_ns[b] += ns;
            local_n[b] += 1;
            if ns > max_op_ns {
                max_op_ns = ns;
                max_op = op;
            }
            if ns >= 4_000_000 && crate::asked_for!("VICTORY_PROF_TABLES") && crate::frame::current() >= 400 {
                static SLOW_OP_LOGS: AtomicU64 = AtomicU64::new(0);
                if SLOW_OP_LOGS.fetch_add(1, Relaxed) < 24 {
                    tracing::info!(op, ms = format_args!("{:.2}", ns as f64 / 1e6), calls, "thin slow op");
                }
            }
        }
    }
    let cprof = if prof {
        for b in 0..12 {
            if local_n[b] > 0 {
                THIN_PROF[b].fetch_add(local_ns[b] / 1000, Relaxed);
                THIN_PROF_N[b].fetch_add(local_n[b], Relaxed);
            }
        }
        Some(ChunkProf {
            calls,
            ind_ns: local_ns[2],
            ind_n: local_n[2],
            drw_ns: local_ns[0],
            drw_n: local_n[0],
            dsp_ns: local_ns[1],
            dsp_n: local_n[1],
            rc_ns: local_ns[9],
            hwrt_ns: local_ns[10],
            max_op_ns,
            max_op,
        })
    } else {
        None
    };
    (calls, closed, cprof)
}

/// The table of a list whose calls are written down: that of the others with
/// the methods that record replaced (slots as in [`super::METHODS`]).
pub(super) const fn table(newer: bool) -> [*const (); 160] {
    let mut f = super::list_table(newer);
    let mut i = 0;
    while i < MINE.len() {
        let (slot, method) = MINE[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[142] = sample_mask as *const ();
        f[146] = barrier_groups as *const ();
        f[148] = allocate_upload as *const ();
    }
    f
}

const MINE: [(usize, *const ()); 52] = [
    (9, list_close as *const ()),
    (10, list_reset as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_view as *const ()),
    (42, graphics_view as *const ()),
    (43, compute_view as *const ()),
    (44, graphics_view as *const ()),
    (45, compute_view as *const ()),
    (46, graphics_view as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    // These go through `external`, which writes them down in their order.
    (53, super::clear_uav_uint as *const ()),
    (54, super::clear_uav_float as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, list_reset_x as *const ()),
];

/// `VICTORY_THIN_REPEAT=1`: counts what of each translated list came one to
/// three frames before word for word (an upload's block left out): whole
/// lists, lists of the same calls with other words, single calls, and draws
/// with the calls since the draw before. What translating a list once and
/// running it again could save. Off by default; it only counts.
#[cfg(feature = "diagnostics")]
mod repeat {
    use super::*;
    use std::collections::HashMap;
    use std::sync::LazyLock;

    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_REPEAT").is_some_and(|v| v == "1"))
    }

    /// Lists, again, their us; same calls again; calls, again; indirect, again;
    /// draws, again; draws with their state again, the calls of those.
    static COUNTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

    /// Hash to the frame it was last seen in.
    #[derive(Default)]
    struct Seen {
        frame: u64,
        lists: HashMap<u64, u64>,
        shapes: HashMap<u64, u64>,
        calls: HashMap<u64, u64>,
        groups: HashMap<u64, u64>,
    }
    static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Mutex::default);

    fn mix(h: u64, w: u64) -> u64 {
        (h.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95)
    }

    /// Seen in one of the three frames before `now`.
    fn again(m: &mut HashMap<u64, u64>, h: u64, now: u64) -> bool {
        m.insert(h, now).is_some_and(|f| f < now && f + 3 >= now)
    }

    fn is_draw(op: u64) -> bool {
        [Plain::DRAW, Plain::DRAW_INDEXED, Plain::DISPATCH, Plain::DISPATCH_X, Plain::DISPATCH_MESH]
            .into_iter()
            .chain([Plain::DISPATCH_MESH_X, Plain::EXECUTE_INDIRECT])
            .any(|p| p as u64 == op)
    }

    /// A list closed after `us` microseconds of translation; `kept` its words.
    pub(super) fn closed(kept: &[Vec<u64>], us: u64) {
        let (mut list, mut shape, mut group, mut in_group) = (0u64, 0u64, 0u64, 0u64);
        let mut calls: Vec<(u64, u64)> = Vec::new();
        let mut groups: Vec<(u64, u64)> = Vec::new();
        for stream in kept {
            let mut i = 0;
            while i < stream.len() {
                let head = stream[i];
                let (op, len) = (head & 0xffff, (head >> 16) as usize);
                let w = &stream[i + 1..i + 1 + len];
                i += 1 + len;
                if op == UPLOAD {
                    continue;
                }
                let call = w.iter().fold(mix(0, head), |h, &x| mix(h, x));
                list = mix(list, call);
                shape = mix(shape, op);
                group = mix(group, call);
                in_group += 1;
                calls.push((call, op));
                if is_draw(op) {
                    groups.push((group, in_group));
                    (group, in_group) = (0, 0);
                }
            }
        }
        let now = crate::queue::presented();
        let mut seen = held(&SEEN);
        let s = &mut *seen;
        if s.frame != now {
            s.frame = now;
            for m in [&mut s.lists, &mut s.shapes, &mut s.calls, &mut s.groups] {
                m.retain(|_, f| *f + 3 >= now);
            }
        }
        let mut c = [0u64; 12];
        c[0] = 1;
        if again(&mut s.lists, list, now) {
            c[1] = 1;
            c[2] = us;
        }
        c[3] = again(&mut s.shapes, shape, now) as u64;
        for &(h, op) in &calls {
            let a = again(&mut s.calls, h, now) as u64;
            c[4] += 1;
            c[5] += a;
            if op == Plain::EXECUTE_INDIRECT as u64 {
                c[6] += 1;
                c[7] += a;
            }
            if is_draw(op) {
                c[8] += 1;
                c[9] += a;
            }
        }
        for &(h, n) in &groups {
            if again(&mut s.groups, h, now) {
                c[10] += 1;
                c[11] += n;
            }
        }
        drop(seen);
        for (k, v) in c.into_iter().enumerate() {
            COUNTS[k].fetch_add(v, Relaxed);
        }
    }

    pub(super) fn line(frames: f64) {
        let c: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
        tracing::info!(
            "translated lists word for word as one to three frames before, per frame (VICTORY_THIN_REPEAT): lists {:.1} of {:.1} ({:.1} ms of translation), same calls {:.1}; calls {:.0} of {:.0}, indirect {:.0} of {:.0}, draws {:.0} of {:.0}; draws with the calls in front {:.0} ({:.0} calls)",
            c[1],
            c[0],
            c[2] / 1000.0,
            c[3],
            c[5],
            c[4],
            c[7],
            c[6],
            c[9],
            c[8],
            c[10],
            c[11]
        );
    }
}

#[cfg(test)]
mod repeat_tests {
    use super::{CLOSE, Plain, repeats};

    /// A stream holding one call, and where it begins (behind another word).
    fn written(op: u64, args: &[u64]) -> (Vec<u64>, Option<usize>) {
        let mut words = vec![7, op | (args.len() as u64) << 16];
        words.extend_from_slice(args);
        (words, Some(1))
    }

    fn after(first: (u64, &[u64]), op: u64, args: &[u64]) -> bool {
        let (words, last) = written(first.0, first.1);
        repeats(&words, last, op, args)
    }

    #[test]
    fn a_state_call_written_again_is_a_repeat() {
        let pipeline = Plain::SET_PIPELINE as u64;
        let table = Plain::GRAPHICS_TABLE as u64;
        assert!(after((pipeline, &[0x1000]), pipeline, &[0x1000]));
        assert!(after((table, &[2, 0x5000]), table, &[2, 0x5000]));
    }

    #[test]
    fn another_call_or_other_words_are_not() {
        let table = Plain::GRAPHICS_TABLE as u64;
        assert!(!after((table, &[2, 0x5000]), table, &[2, 0x5008]));
        assert!(!after(
            (table, &[2, 0x5000]),
            Plain::COMPUTE_TABLE as u64,
            &[2, 0x5000]
        ));
        // The words that end a call are not taken for a call: a draw whose
        // base vertex is 4 and first instance 0 (TOPOLOGY's number), then
        // topology 4.
        let draw = Plain::DRAW_INDEXED as u64;
        assert!(!after(
            (draw, &[36, 1, 0, 4, 0]),
            Plain::TOPOLOGY as u64,
            &[4]
        ));
        // A constant at the offset that is CLOSE's number, then the close.
        assert!(!after(
            (Plain::COMPUTE_CONSTANT as u64, &[0, 7, CLOSE]),
            CLOSE,
            &[]
        ));
    }

    #[test]
    fn work_is_done_each_time() {
        for op in [
            Plain::DRAW,
            Plain::DISPATCH,
            Plain::COPY_RESOURCE,
            Plain::WRITE32,
            Plain::SYNC,
        ] {
            let op = op as u64;
            assert!(!after((op, &[1, 1, 1]), op, &[1, 1, 1]));
        }
        assert!(!after((CLOSE, &[]), CLOSE, &[]));
    }

    #[test]
    fn nothing_may_be_written_between() {
        let table = Plain::GRAPHICS_TABLE as u64;
        let (mut words, last) = written(table, &[2, 0x5000]);
        words.push(0);
        assert!(!repeats(&words, last, table, &[2, 0x5000]));
        assert!(!repeats(&words, None, table, &[2, 0x5000]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// The pipeline the tests take for one of the bake's.
    pub(super) const BAKE: This = 0x1000 as This;

    /// What the tests' translation saw: the value of each `TOPOLOGY` call,
    /// and whether the title's thread translated it.
    static LOG: Mutex<Vec<(u64, bool)>> = Mutex::new(Vec::new());
    static TEST_SERIAL: Mutex<()> = Mutex::new(());
    thread_local! { static TITLE: Cell<bool> = const { Cell::new(false) }; }

    /// [`super::translate`] in the tests: no list is made, the calls are
    /// written into [`LOG`].
    pub(super) fn translate(_list: This, stream: &[u64]) -> (u64, bool) {
        let (mut i, mut calls, mut closed) = (0, 0, false);
        while i < stream.len() {
            let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
            let w = &stream[i + 1..i + 1 + len];
            i += 1 + len;
            calls += 1;
            if op == CLOSE {
                closed = true;
            } else if op == Plain::TOPOLOGY as u64 {
                held(&LOG).push((w[0], TITLE.get()));
            }
        }
        (calls, closed)
    }

    /// A list that binds a pipeline of the bake is translated at the
    /// title's calls from there on, after what it and other lists handed
    /// over before, and written down again once it binds another; the
    /// other lists are not.
    #[test]
    fn a_bake_is_translated_at_the_call_after_what_came_before() {
        let _guard = held(&TEST_SERIAL);
        held(&LOG).clear();
        TITLE.set(true);
        let stop = Arc::new(AtomicBool::new(false));
        // A slow thread of ours.
        let worker = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                loop {
                    let next = {
                        let ready = held(&READY);
                        let (mut ready, _) = WORK
                            .wait_timeout_while(ready, std::time::Duration::from_millis(10), |r| r.is_empty())
                            .unwrap_or_else(|e| e.into_inner());
                        ready.pop_front()
                    };
                    match next {
                        Some(r) => {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            r.run();
                        }
                        None if stop.load(Acquire) => break,
                        None => {}
                    }
                }
            })
        };
        let topology = Plain::TOPOLOGY as u64;
        let (mut a, mut b) = (Front::default(), Front::default());
        a.begin_with_defer(0, std::ptr::null(), false);
        b.begin_with_defer(0, std::ptr::null(), false);
        b.put(topology, &[1]);
        b.hand_over();
        a.put(topology, &[2]);
        assert!(held(&LOG).is_empty());
        a.bound(bakes(BAKE));
        {
            let mut log = held(&LOG).clone();
            log.sort();
            assert_eq!(log, [(1, false), (2, false)]);
        }
        a.put(topology, &[3]);
        assert_eq!(held(&LOG).last(), Some(&(3, true)));
        b.put(topology, &[4]);
        a.bound(bakes(std::ptr::null()));
        a.put(topology, &[5]);
        assert_eq!(held(&LOG).len(), 3);
        a.close();
        b.close();
        a.recording.as_ref().unwrap().wait();
        b.recording.as_ref().unwrap().wait();
        let log = held(&LOG).clone();
        assert_eq!(log.len(), 5);
        assert!(log[3..].contains(&(4, false)) && log[3..].contains(&(5, false)));
        stop.store(true, Release);
        worker.join().unwrap();
    }

    /// With submit-deferred translation (`VICTORY_THIN_AT_SUBMIT=1`), chunks
    /// written during recording and `close()` stay queued on the recording and
    /// are not translated until submission (`kick`).
    #[test]
    fn deferred_recording_waits_for_submit_before_translating() {
        let _guard = held(&TEST_SERIAL);
        held(&LOG).clear();
        let before_len = 0;
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                loop {
                    let next = {
                        let ready = held(&READY);
                        let (mut ready, _) = WORK
                            .wait_timeout_while(ready, std::time::Duration::from_millis(5), |r| r.is_empty())
                            .unwrap_or_else(|e| e.into_inner());
                        ready.pop_front()
                    };
                    match next {
                        Some(r) => r.run(),
                        None if stop.load(Acquire) => break,
                        None => {}
                    }
                }
            })
        };
        let topology = Plain::TOPOLOGY as u64;
        let mut f = Front::default();
        f.begin_with_defer(0, std::ptr::null(), true);
        f.put(topology, &[42]);
        f.hand_over();
        f.put(topology, &[99]);
        f.close();
        let rec = f.recording.as_ref().unwrap().clone();
        // Give the worker ample time to pick up work if it were erroneously queued.
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(!rec.done(), "deferred recording must not translate before submit");
        assert!(
            !held(&LOG)[before_len..].iter().any(|&(v, _)| v == 42 || v == 99),
            "deferred calls must not run before submit"
        );
        // Submission kicks the recording onto READY.
        rec.kick();
        rec.wait();
        assert!(rec.done());
        let tail: Vec<u64> = held(&LOG)[before_len..].iter().map(|&(v, _)| v).collect();
        assert!(tail.contains(&42) && tail.contains(&99));
        stop.store(true, Release);
        worker.join().unwrap();
    }

    /// Every method of the tables that records is written down too: what is
    /// left in both tables alike records nothing.
    #[test]
    fn every_recording_method_is_written_down() {
        const NOTHING: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 28, 29, 33, 34, 73, 99, 124];
        let mine: Vec<usize> = MINE.iter().map(|m| m.0).collect();
        for (slot, _) in METHODS.iter().chain(MORE_METHODS.iter()) {
            assert!(mine.contains(slot) != NOTHING.contains(slot), "slot {slot}");
        }
        for &slot in &mine {
            assert!(
                METHODS.iter().chain(MORE_METHODS.iter()).any(|m| m.0 == slot),
                "slot {slot} is written down and not there"
            );
        }
    }

    /// Arguments come out of a stream as they went in.
    #[test]
    fn a_stream_gives_back_what_was_written() {
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(Plain::DRAW_INDEXED as u64, &[3, 1, 0, Word::word(-7i32), 5]);
        let viewport = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
        f.put_with(VIEWPORTS, &[1], &[bytes_of(viewport.as_ptr(), 6)]);
        f.put_with(COMPUTE_CONSTANTS, &[4 | 2 << 32, 3], &[bytes_of([7u32, 8, 9].as_ptr(), 3)]);
        let s = std::mem::take(&mut f.words);
        assert_eq!((s[0] & 0xffff, s[0] >> 16), (Plain::DRAW_INDEXED as u64, 5));
        assert_eq!(<i32 as Word>::unword(s[4]), -7);
        let w = &s[6..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16, w[1]), (VIEWPORTS, 4, 1));
        // SAFETY: what was written just now.
        assert_eq!(unsafe { *at::<[f32; 6]>(&w[1..], 1, 1) }, viewport);
        let w = &w[5..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16), (COMPUTE_CONSTANTS, 4));
        // SAFETY: as above.
        assert_eq!(unsafe { *at::<[u32; 3]>(&w[1..], 2, 3) }, [7, 8, 9]);
        assert!(at::<u32>(&w[1..], 2, 0).is_null());
    }

    /// Work of ours written down in a stream is taken out of it once: run
    /// on the list the stream is translated on, or dropped unrun when the
    /// recording was let go of (or there is no host list).
    #[test]
    fn external_work_is_taken_out_once() {
        use std::sync::atomic::AtomicUsize;
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));
        let make = || -> super::super::External {
            let guard = Counted(dropped.clone());
            let ran = ran.clone();
            Box::new(move |_| {
                let _kept = &guard;
                ran.fetch_add(1, Relaxed);
                true
            })
        };
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        f.put(Plain::TOPOLOGY as u64, &[4]);
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        let (calls, closed) = super::translate(std::ptr::null(), &s, || true);
        assert_eq!((calls, closed), (3, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 2));
        // Not let go of, but without a host list behind it: dropped unrun.
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        assert_eq!(super::translate(std::ptr::null(), &s, || false), (1, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 3));
        f.recording = None;
    }

    /// A view's record is the one at the call, also if its slot is written
    /// again right after.
    #[test]
    #[allow(unused_assignments)] // slot[1] is written only to show the record keeps what was there at the call
    fn a_target_is_the_one_at_the_call() {
        let mut slot = [0x5256_5476u64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let kept = record(slot.as_ptr() as u64);
        std::hint::black_box(&mut slot)[1] = 99;
        assert_eq!(kept[1], 2);
        assert_eq!(record(0), [0; RECORD]);
    }
}
