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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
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

/// Whether thin command-list recording is active (on by default in production;
/// set `VICTORY_THIN=0` to disable).
pub(crate) fn wanted() -> bool {
    crate::prod_default!("VICTORY_THIN")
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
    /// Whether `COMPUTE_TABLE` was bound since the last `DISPATCH`/`RESET`
    /// (adds descriptor-table scan weight to the next compute dispatch).
    dirty_compute_table: bool,
    /// O(1) accumulated weighted translation cost for words in `self.words`.
    pending_cost: usize,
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
        self.dirty_compute_table = false;
        self.pending_cost = 0;
    }

    /// Begins a recording, with `pipeline` bound.
    pub(super) fn begin(&mut self, kind: u32, pipeline: This) {
        self.begin_with_defer(kind, pipeline, translate_at_submit());
    }

    /// Begins a recording with explicit submit-deferral policy (`defer`: do not
    /// push chunks to [`READY`] until [`submitted`]).
    fn begin_with_defer(&mut self, kind: u32, pipeline: This, defer: bool) {
        self.leave();
        let affinity = mix_affinity(std::ptr::from_ref(self) as usize);
        let recording = Arc::new(Recording::new(kind, affinity));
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
        if op == Plain::COMPUTE_TABLE as u64 {
            self.dirty_compute_table = true;
        } else if op == RESET || op == SOFT_RESET {
            self.dirty_compute_table = false;
        } else {
            let cost = work_op_weight(op, args, self.dirty_compute_table);
            if cost > 0 {
                self.pending_cost += cost;
                if op == Plain::DISPATCH as u64 || op == Plain::DISPATCH_X as u64 {
                    self.dirty_compute_table = false;
                }
            }
        }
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
        let cost = std::mem::take(&mut self.pending_cost);
        self.last = None;
        CHUNKS.fetch_add(1, Relaxed);
        if cost > 0 {
            recording.weight.fetch_add(cost, Relaxed);
        }
        let schedule = {
            let mut inner = held(&recording.inner);
            inner.words += word_count;
            inner.cost += cost;
            inner.chunks.push_back(words);
            inner.handed += 1;
            if self.defer_until_submit {
                false
            } else {
                !std::mem::replace(&mut inner.scheduled, true)
            }
        };
        if schedule {
            enqueue_one(recording.clone());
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
/// Per-worker affinity queues with work stealing so the same title command
/// lists (and split mega-list slices) consistently land on the same worker's
/// warm `ListViews` / `cbv_made` / `TLS_SHARED_ROOT_SRVS` / `TLS_PINNED`
/// caches without cross-thread descriptor locks, while idle workers still
/// steal heavy work immediately.
struct ReadyPool {
    lanes: Vec<VecDeque<Arc<Recording>>>,
    total: usize,
}

impl ReadyPool {
    const fn new() -> Self {
        Self { lanes: Vec::new(), total: 0 }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.total == 0
    }

    #[cfg(test)]
    fn pop_front(&mut self) -> Option<Arc<Recording>> {
        self.pop_for(0, false)
    }

    fn ensure_lanes(&mut self, n: usize) {
        let want = n.max(1);
        if self.lanes.len() < want {
            self.lanes.resize_with(want, VecDeque::new);
        }
    }

    fn push(&mut self, rec: Arc<Recording>, use_affinity: bool) {
        if self.lanes.is_empty() {
            self.ensure_lanes(WORKER_COUNT.load(Relaxed).max(1));
        }
        let lane = if use_affinity {
            rec.affinity % self.lanes.len()
        } else {
            0
        };
        crate::timeline::point("recording queued", std::sync::Arc::as_ptr(&rec) as u64);
        self.lanes[lane].push_back(rec);
        self.total += 1;
    }

    fn pop_for(&mut self, worker: usize, use_affinity: bool) -> Option<Arc<Recording>> {
        self.pop_for_mode(worker, use_affinity, true)
    }

    fn pop_for_mode(&mut self, worker: usize, use_affinity: bool, steal_by_weight: bool) -> Option<Arc<Recording>> {
        if self.total == 0 {
            return None;
        }
        // Cross-frame priority guard: prevent workers from running future-frame
        // submissions while an older submission (`min_seq`) still has unstarted
        // recordings waiting in another lane (`lane_wait: rec` starvation and
        // period-2 sawtooth). Allow a small 2-submission slack window so
        // adjacent submissions within the same frame keep L2/ListViews affinity.
        let min_seq = self
            .lanes
            .iter()
            .filter_map(|q| q.front().map(|r| r.sched_seq()))
            .min()?;
        let seq_limit = min_seq.saturating_add(2);
        if use_affinity
            && let Some(home) = self.lanes.get_mut(worker)
            && home.front().is_some_and(|r| r.sched_seq() <= seq_limit)
            && let Some(rec) = home.pop_front()
        {
            self.total -= 1;
            return Some(rec);
        }
        // Rescue the oldest submission first (lowest `submit_seq`), breaking
        // ties by highest estimated translation weight (LPT) and queue length.
        let best = if steal_by_weight {
            self.lanes
                .iter()
                .enumerate()
                .filter_map(|(idx, q)| {
                    q.front()
                        .map(|r| (idx, std::cmp::Reverse(r.sched_seq()), r.sched_weight(), q.len()))
                })
                .max_by_key(|&(_, rev_seq, w, len)| (rev_seq, w, len))
                .map(|(idx, _, _, _)| idx)?
        } else {
            self.lanes
                .iter()
                .enumerate()
                .filter_map(|(idx, q)| q.front().map(|r| (idx, std::cmp::Reverse(r.sched_seq()), q.len())))
                .max_by_key(|&(_, rev_seq, len)| (rev_seq, len))
                .map(|(idx, _, _)| idx)?
        };
        let rec = self.lanes[best].pop_front()?;
        self.total -= 1;
        Some(rec)
    }

    /// Removes and returns the heaviest unclaimed [`Recording`] in `self` that
    /// matches any element of `targets` by pointer identity. Used by
    /// `victory-submit` work-helping when blocked on a `Job::Lists` whose
    /// slices are still sitting in [`READY`] behind saturated CCD1 workers.
    fn pop_matching(&mut self, targets: &[Arc<Recording>], max_weight: usize) -> Option<Arc<Recording>> {
        if self.total == 0 || targets.is_empty() {
            return None;
        }
        let mut best: Option<(usize, usize, usize)> = None;
        for (lane_idx, q) in self.lanes.iter().enumerate() {
            for (pos, rec) in q.iter().enumerate() {
                if targets.iter().any(|t| Arc::ptr_eq(t, rec)) {
                    let w = rec.sched_weight();
                    if w <= max_weight && best.is_none_or(|(_, _, bw)| w > bw) {
                        best = Some((lane_idx, pos, w));
                    }
                }
            }
        }
        let (lane_idx, pos, _) = best?;
        let rec = self.lanes[lane_idx].remove(pos)?;
        self.total -= 1;
        Some(rec)
    }

    /// Removes and returns the oldest-`submit_seq` unclaimed [`Recording`] in
    /// `self` with `sched_seq() <= max_seq` and `sched_weight() <= max_weight`.
    /// Lets an otherwise-sleeping `victory-submit` thread help drain small
    /// same-frame recordings without ever getting stuck in a multi-ms monster
    /// list while the blocking recording finishes on CCD1.
    fn pop_small_ahead(&mut self, max_seq: u64, max_weight: usize) -> Option<Arc<Recording>> {
        if self.total == 0 {
            return None;
        }
        let mut best: Option<(usize, usize, u64, usize)> = None;
        for (lane_idx, q) in self.lanes.iter().enumerate() {
            for (pos, rec) in q.iter().enumerate() {
                let seq = rec.sched_seq();
                let w = rec.sched_weight();
                if seq <= max_seq && w <= max_weight {
                    let better = match best {
                        None => true,
                        Some((_, _, bseq, bw)) => seq < bseq || (seq == bseq && w > bw),
                    };
                    if better {
                        best = Some((lane_idx, pos, seq, w));
                    }
                }
            }
        }
        let (lane_idx, pos, _, _) = best?;
        let rec = self.lanes[lane_idx].remove(pos)?;
        self.total -= 1;
        Some(rec)
    }
}

/// Mode for `victory-submit` work-helping when blocked on `Job::Lists`
/// (`VICTORY_SUBMIT_HELP`: `0` = off, `1` = lightweight blocking `Job::Lists`
/// only (`weight <= 80`, preventing 10-20 ms mega-list stalls on `victory-submit`
/// that amplify Period-2 frametime sawtooth), `2` = blocking `Job::Lists` plus
/// small same-frame ahead recordings `weight <= 120`; default `1`).
fn submit_help_mode() -> u32 {
    static MODE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        std::env::var("VICTORY_SUBMIT_HELP")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(1)
            .min(2)
    })
}

/// `[0]` blocking recordings helped, `[1]` small ahead recordings helped, `[2]` microseconds spent helping.
static HELPED_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn helped_stats_take() -> [u64; 3] {
    [0, 1, 2].map(|i| HELPED_STATS[i].swap(0, Relaxed))
}

/// When a blocking submission is waiting (`SUBMITTING > 0`), workers draining
/// non-submitted background recordings (`submit_seq == 0`) yield after this
/// many chunks (`1`) so required submission work never waits behind multi-chunk
/// future-frame lists (`PriorityMode::Demand`).
const WORKER_QUANTUM: usize = 1;
static SUBMITTING: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PriorityMode {
    Normal,
    Demand,
}

#[inline]
fn demand_mode_for(submitting: usize, enabled: bool) -> PriorityMode {
    if enabled && submitting > 0 { PriorityMode::Demand } else { PriorityMode::Normal }
}

fn demand_enabled() -> bool {
    crate::toggled!("VICTORY_THIN_DEMAND")
}

struct SubmittingGuard;
impl SubmittingGuard {
    fn enter() -> Self {
        SUBMITTING.fetch_add(1, AcqRel);
        Self
    }
}
impl Drop for SubmittingGuard {
    fn drop(&mut self) {
        SUBMITTING.fetch_sub(1, AcqRel);
    }
}

/// Called by `victory-submit` right before sleeping on a blocked `Job::Lists`.
/// Translates one unclaimed recording on `victory-submit`'s otherwise-idle core
/// and returns `true` if work was done (or `recs` already finished), so
/// `Lane::step` re-checks readiness immediately without Condvar sleep latency.
pub(crate) fn help_translate_one(recs: &[Arc<Recording>]) -> bool {
    let _submitting = SubmittingGuard::enter();
    let mode = submit_help_mode();
    if mode == 0 {
        return false;
    }
    if recs.iter().all(|r| r.done()) {
        return true;
    }
    let (picked, is_ahead) = {
        let mut ready = held(&READY);
        let max_blk_w = if mode >= 2 { usize::MAX } else { 80 };
        if let Some(rec) = ready.pop_matching(recs, max_blk_w) {
            (Some(rec), false)
        } else if mode >= 2 {
            let max_seq = recs
                .iter()
                .filter(|r| !r.done())
                .map(|r| r.sched_seq())
                .max()
                .unwrap_or(0)
                .saturating_add(6);
            (ready.pop_small_ahead(max_seq, 120), true)
        } else {
            (None, false)
        }
    };
    let Some(rec) = picked else {
        return false;
    };
    let t0 = std::time::Instant::now();
    rec.run();
    HELPED_STATS[usize::from(is_ahead)].fetch_add(1, Relaxed);
    HELPED_STATS[2].fetch_add(t0.elapsed().as_micros() as u64, Relaxed);
    true
}

#[inline]
fn mix_affinity(ptr: usize) -> usize {
    let x = (ptr >> 6).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^ (x >> 32)
}

fn affinity_enabled() -> bool {
    crate::toggled!("VICTORY_THIN_AFFINITY")
}

fn enqueue_one(rec: Arc<Recording>) {
    let mut ready = held(&READY);
    ready.push(rec, affinity_enabled());
}

/// Monotonic submission batch sequence for oldest-submission-first priority in
/// [`ReadyPool::pop_for_mode`].
static SUBMIT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Recordings with words to translate.
static READY: Mutex<ReadyPool> = Mutex::new(ReadyPool::new());
static WORKER_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(8);
static WORK: Condvar = Condvar::new();
/// The recordings begun, for [`Front::bound`] (some are gone).
static LIVE: Mutex<Vec<std::sync::Weak<Recording>>> = Mutex::new(Vec::new());
/// Lists of ours nobody uses, closed (capped so loading spikes return surplus
/// backing `List`s and their pooled `HostList`s rather than growing without bound).
/// Cap on cached closed backing `List`s (`M4`: tightened to 192 on <= 32 GiB
/// hosts so idle `HostList` / `ID3D12CommandAllocator` pairs stay bounded).
fn backs_cap_for(limited_ram: bool) -> usize {
    if limited_ram { 192 } else { 512 }
}

fn backs_cap() -> usize {
    backs_cap_for(crate::residency::limited_host_ram())
}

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
    affinity: usize,
    /// Lock-free scheduling weight (weighted op cost, or word fallback) read
    /// by [`ReadyPool::pop_for_mode`] when stealing heavy work across lanes.
    weight: AtomicUsize,
    /// Monotonic submission batch sequence for oldest-submission-first priority
    /// in [`ReadyPool::pop_for_mode`].
    submit_seq: AtomicU64,
    inner: Mutex<Inner>,
    /// Translated to its end.
    done: AtomicBool,
    moved: Condvar,
    abandoned: AtomicBool,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Vec<u64>>,
    /// Total words handed over.
    words: usize,
    /// O(1) estimated weighted op cost (used for LPT scheduling and
    /// bounded small-list coalescing).
    cost: usize,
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
    fn new(kind: u32, affinity: usize) -> Self {
        Recording {
            kind,
            affinity,
            weight: AtomicUsize::new(1),
            submit_seq: AtomicU64::new(0),
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
        }
    }

    #[inline]
    fn sched_weight(&self) -> usize {
        self.weight.load(Relaxed)
    }

    #[inline]
    fn sched_seq(&self) -> u64 {
        self.submit_seq.load(Relaxed)
    }

    /// Marks this recording ready for worker translation if it has buffered
    /// chunks waiting (`VICTORY_THIN_AT_SUBMIT`). Returns `Some(weight)` when
    /// it should be enqueued onto [`READY`] (used for LPT ordering).
    fn mark_ready(&self) -> Option<usize> {
        if self.done() {
            return None;
        }
        let mut inner = held(&self.inner);
        if inner.chunks.is_empty() || std::mem::replace(&mut inner.scheduled, true) {
            None
        } else {
            let w = inner.cost.max((inner.words / 64).max(1));
            self.weight.store(w, Relaxed);
            Some(w)
        }
    }

    #[cfg(test)]
    fn kick(self: &Arc<Self>) {
        if self.mark_ready().is_some() {
            enqueue_one(self.clone());
            WORK.notify_one();
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// Waits until it is translated.
    pub(crate) fn wait(&self) {
        if self.done() {
            return;
        }
        let _submitting = SubmittingGuard::enter();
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

    /// Translates what there is. Under `PriorityMode::Demand` (`SUBMITTING > 0`),
    /// yields after [`WORKER_QUANTUM`] chunk when draining a non-submitted
    /// background recording (`submit_seq == 0`) so required submission work is
    /// picked up immediately.
    fn run(self: &Arc<Self>) {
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
        let mut chunks_done = 0usize;
        loop {
            let (chunk, back_now) = {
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
                (chunk, inner.back)
            };
            // Allocate/pop backing list strictly outside `self.inner` lock so
            // `BACKS` / `HostList` creation never stalls recording threads.
            let back = if back_now != 0 {
                back_now as This
            } else {
                let made = back_list(self.kind) as usize;
                held(&self.inner).back = made;
                made as This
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
            chunks_done += 1;
            if !closed
                && chunks_done >= WORKER_QUANTUM
                && self.sched_seq() == 0
                && demand_mode_for(SUBMITTING.load(Acquire), demand_enabled()) == PriorityMode::Demand
                && !held(&self.inner).chunks.is_empty()
            {
                enqueue_one(self.clone());
                WORK.notify_one();
                return;
            }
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
        let back_now = held(&self.inner).back;
        let back = if back_now != 0 {
            back_now as This
        } else {
            let made = back_list(self.kind) as usize;
            held(&self.inner).back = made;
            made as This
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

/// Puts a closed backing list back in [`BACKS`] up to [`backs_cap`]; beyond
/// that, returns any warm `HostList` it holds to `list::IDLE` and frees the
/// `Box<List>`.
fn recycle_back(back: usize) {
    let cap = backs_cap();
    let mut backs = held(&BACKS);
    if backs.len() < cap {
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

/// Releases cold backing lists sitting at the bottom of the [`BACKS`] LIFO
/// stack down to `keep`, freeing their held `HostList` and bloated
/// `ID3D12CommandAllocator` instances asynchronously off critical threads.
#[cfg(windows)]
pub(super) fn trim_backs(keep: usize) {
    let drained: Vec<usize> = {
        let mut backs = held(&BACKS);
        let excess = backs.len().saturating_sub(keep);
        if excess == 0 {
            return;
        }
        backs.drain(..excess).collect()
    };
    #[cfg(not(test))]
    {
        let mut hosts = Vec::with_capacity(drained.len());
        for back in drained {
            // SAFETY: each entry was created by `Box::into_raw(super::boxed(...))`
            // and uniquely owned by `BACKS` prior to removal above.
            let mut boxed = unsafe { Box::from_raw(back as *mut List) };
            if let Some(host) = boxed.host.take() {
                hosts.push(host);
            }
        }
        if !hosts.is_empty() {
            super::drop_idle_hosts(hosts);
        }
    }
    #[cfg(test)]
    let _ = drained;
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
    WORKER_COUNT.store(threads, Relaxed);
    held(&READY).ensure_lanes(threads);
    let use_affinity = affinity_enabled();
    for i in 0..threads {
        let worker = move || {
            crate::cores::keep_list_worker("victory-list");
            crate::queue::no_drain_here();
            loop {
                let recording = {
                    let mut ready = held(&READY);
                    loop {
                        match ready.pop_for(i, use_affinity) {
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

/// Estimated CPU translation weight of a work op calibrated from `p01-cpu-prof`
/// (`Draw` ~13 us = 1, `DispatchMesh` = 2, `ExecuteIndirect` = 3 — `execute_indirect`
/// passes `max_command_count` directly to D3D12 in O(1) CPU time so it must NOT
/// scale with `max`, `Dispatch` = 3 or 5 after a `COMPUTE_TABLE` switch).
#[inline]
fn work_op_weight(op: u64, _w: &[u64], dirty_compute_table: bool) -> usize {
    if op == Plain::DRAW as u64 || op == Plain::DRAW_INDEXED as u64 {
        1
    } else if op == Plain::DISPATCH_MESH as u64 || op == Plain::DISPATCH_MESH_X as u64 {
        2
    } else if op == Plain::EXECUTE_INDIRECT as u64 {
        3
    } else if op == Plain::DISPATCH as u64 || op == Plain::DISPATCH_X as u64 {
        if dirty_compute_table { 5 } else { 3 }
    } else {
        0
    }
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

/// Splits a giant deferred Direct or Compute recording (`kind == 0 || kind == 2`,
/// `>= 240` draw/dispatch ops, `>= 2400` words) into `2..=6` independent
/// `Recording`s with exact state-restore preludes so multiple `victory-list-*`
/// threads translate it in parallel. (Live A/B runs `opt45` and `opt45b` proved
/// lowering split thresholds for medium `Dispatch`/`ExecuteIndirect` lists
/// fragments GPU lists and inflates `cross-shadow` GPU syncs + `title_gpu` by
/// +1.7..+5.2 ms; unlocking `kind == 2` targets 18–27 ms single-thread async
/// compute/indirect stragglers observed in `7768`/`18420` `rec_max`.)
fn split_recording(rec: Arc<Recording>) -> Vec<Arc<Recording>> {
    const MIN_WORDS: usize = 2_400;
    const MIN_WORK_OPS: usize = 240;
    const TARGET_OPS_PER_SLICE: usize = 180;
    const MAX_SLICES: usize = 6;

    if (rec.kind != 0 && rec.kind != 2) || rec.done() {
        return vec![rec];
    }
    let (work_ops, chunks): (usize, Vec<Vec<u64>>) = {
        let mut inner = held(&rec.inner);
        if inner.scheduled || inner.back != 0 || inner.words < MIN_WORDS || inner.chunks.is_empty() {
            drop(inner);
            return vec![rec];
        }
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
        held(&rec.inner).chunks.extend(chunks);
        return vec![rec];
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    give_back(chunks);

    let mut out = Vec::with_capacity(parts.len());
    for (slice_idx, words) in parts.into_iter().enumerate() {
        let wlen = words.len();
        let sub = Arc::new(Recording::new(rec.kind, rec.affinity.wrapping_add(slice_idx)));
        sub.weight.store((wlen / 64).max(1), Relaxed);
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

/// Whether consecutive small closed Direct recordings within the same
/// `ExecuteCommandLists` submission are coalesced into one `HostList` separated
/// by [`SOFT_RESET`] (`VICTORY_THIN_COALESCE_LISTS`, default on via `toggled!`).
///
/// Uses weighted translation cost (`MAX_SINGLE_COST = 40`, `MAX_MERGED_COST = 80`,
/// `PARALLEL_FLOOR = 8`) so cheap setup/draw lists share a `HostList` (saving
/// `CommandAllocator` commit RAM, `Reset`/`Close`, and descriptor table churn)
/// without ever serializing heavy `Dispatch` or `ExecuteIndirect` lists onto
/// one worker thread.
fn coalesce_lists() -> bool {
    crate::toggled!("VICTORY_THIN_COALESCE_LISTS")
}

#[derive(Clone, Copy)]
struct CoalescePolicy {
    weighted: bool,
    adaptive_cap: bool,
    max_single: usize,
    max_single_words: usize,
    tiny_limit: usize,
    tiny_words: usize,
    max_merged: usize,
    max_merged_words: usize,
    max_merged_lists: usize,
    parallel_floor: usize,
}

impl CoalescePolicy {
    const WEIGHTED: Self = Self {
        weighted: true,
        adaptive_cap: true,
        max_single: 30,
        max_single_words: 1_200,
        tiny_limit: 10,
        tiny_words: 320,
        max_merged: 48,
        max_merged_words: 2_400,
        max_merged_lists: 8,
        parallel_floor: 8,
    };

    #[cfg(test)]
    const UNWEIGHTED_OPT44: Self = Self {
        weighted: false,
        adaptive_cap: false,
        max_single: 48,
        max_single_words: 1_200,
        tiny_limit: 12,
        tiny_words: 320,
        max_merged: 112,
        max_merged_words: 2_400,
        max_merged_lists: 8,
        parallel_floor: 6,
    };
}

struct SmallMeta {
    cost: usize,
    words: usize,
    tiny: bool,
}

/// Scans a closed deferred Direct recording to determine if it is eligible for
/// same-submission coalescing with adjacent small lists.
fn inspect_small_recording(rec: &Arc<Recording>, policy: CoalescePolicy) -> Option<SmallMeta> {
    if rec.kind != 0 || rec.done() {
        return None;
    }
    let inner = held(&rec.inner);
    if inner.scheduled
        || inner.back != 0
        || inner.chunks.is_empty()
        || inner.words > policy.max_single_words
        || (policy.weighted && inner.cost > policy.max_single)
    {
        return None;
    }
    let first_word = *inner.chunks.front()?.first()?;
    if (first_word & 0xffff) != RESET {
        return None;
    }
    let last_word = *inner.chunks.back()?.last()?;
    if last_word != CLOSE {
        return None;
    }
    let mut cost = 0usize;
    let mut resets = 0usize;
    let mut closes = 0usize;
    let mut dirty_compute_table = false;
    for chunk in &inner.chunks {
        let mut i = 0;
        while i < chunk.len() {
            let head = chunk[i];
            let (op, len) = (head & 0xffff, (head >> 16) as usize);
            if i + 1 + len > chunk.len() || is_unsplittable_op(op) || op == SOFT_RESET {
                return None;
            }
            let w = &chunk[i + 1..i + 1 + len];
            if op == RESET {
                resets += 1;
                dirty_compute_table = false;
            } else if op == CLOSE {
                closes += 1;
            } else if op == Plain::COMPUTE_TABLE as u64 {
                dirty_compute_table = true;
            } else if policy.weighted {
                let c = work_op_weight(op, w, dirty_compute_table);
                if c > 0 {
                    cost += c;
                    if cost > policy.max_single {
                        return None;
                    }
                    if op == Plain::DISPATCH as u64 || op == Plain::DISPATCH_X as u64 {
                        dirty_compute_table = false;
                    }
                }
            } else if is_split_work_op(op) {
                cost += 1;
                if cost > policy.max_single {
                    return None;
                }
            }
            i += 1 + len;
        }
    }
    if resets != 1 || closes != 1 {
        return None;
    }
    Some(SmallMeta {
        cost,
        words: inner.words,
        tiny: cost <= policy.tiny_limit && inner.words <= policy.tiny_words,
    })
}

fn coalesce_recordings(items: Vec<(Arc<Recording>, bool)>) -> Vec<Arc<Recording>> {
    coalesce_recordings_with(items, CoalescePolicy::WEIGHTED)
}

/// Coalesces consecutive eligible small Direct recordings inside one submission
/// into shared [`Recording`] streams separated by [`SOFT_RESET`], preserving
/// exact submission order and keeping at least `policy.parallel_floor`
/// recordings whenever medium lists can run in parallel across worker cores.
fn coalesce_recordings_with(items: Vec<(Arc<Recording>, bool)>, policy: CoalescePolicy) -> Vec<Arc<Recording>> {
    if items.len() < 2 {
        return items.into_iter().map(|(r, _)| r).collect();
    }

    let metas: Vec<Option<SmallMeta>> = items
        .iter()
        .map(|(r, ok)| if *ok { inspect_small_recording(r, policy) } else { None })
        .collect();

    // Adaptive makespan-preserving bucket cap (Graham's list-scheduling bound):
    // never let a coalesced small-list bucket exceed `max(total_cost / W, max_rec / 2)`
    // (clamped to `[tiny_limit, policy.max_merged]`), so small-list coalescing can
    // never become the critical-path straggler in a submission while still folding
    // setup/draw lists whenever heavier work or surplus lists exist.
    let workers = WORKER_COUNT.load(Relaxed).max(1);
    let effective_max_merged = if policy.adaptive_cap {
        let mut total_cost = 0usize;
        let mut max_cost = 0usize;
        for ((rec, _), meta) in items.iter().zip(&metas) {
            let c = meta.as_ref().map_or_else(|| rec.sched_weight(), |m| m.cost);
            total_cost += c;
            if c > max_cost {
                max_cost = c;
            }
        }
        let lb_share = (total_cost / workers).max(max_cost / 2);
        lb_share.clamp(policy.tiny_limit, policy.max_merged)
    } else {
        policy.max_merged
    };

    struct Acc {
        rec: Arc<Recording>,
        cost: usize,
        words: usize,
        lists: usize,
        tiny: bool,
    }

    let mut remaining = items.len();
    let mut out: Vec<Arc<Recording>> = Vec::with_capacity(items.len());
    let mut acc: Option<Acc> = None;

    let flush_acc = |acc: &mut Option<Acc>, out: &mut Vec<Arc<Recording>>| {
        if let Some(a) = acc.take() {
            if a.lists > 1 {
                THIN_COALESCED[0].fetch_add(a.lists as u64, Relaxed);
                THIN_COALESCED[1].fetch_add(1, Relaxed);
            }
            out.push(a.rec);
        }
    };

    for ((rec, _), meta) in items.into_iter().zip(metas) {
        let Some(m) = meta else {
            flush_acc(&mut acc, &mut out);
            out.push(rec);
            continue;
        };
        if let Some(a) = acc.as_mut() {
            let below_floor_ok = if policy.adaptive_cap {
                a.cost + m.cost <= policy.tiny_limit && a.words + m.words <= policy.tiny_words
            } else {
                a.tiny && m.tiny
            };
            let can_merge = a.rec.kind == rec.kind
                && a.lists < policy.max_merged_lists
                && a.cost + m.cost <= effective_max_merged
                && a.words + m.words <= policy.max_merged_words
                && (remaining > policy.parallel_floor || below_floor_ok);
            if can_merge {
                // Stitch `rec` onto `a.rec`: strip trailing `CLOSE` from `a.rec`,
                // flip leading `RESET` of `rec` to `SOFT_RESET`, append chunks O(1).
                let (mut next_chunks, next_cost) = {
                    let mut next_inner = held(&rec.inner);
                    let chunks = std::mem::take(&mut next_inner.chunks);
                    let next_cost = next_inner.cost;
                    next_inner.words = 0;
                    next_inner.cost = 0;
                    next_inner.handed = 0;
                    (chunks, next_cost)
                };
                let mut merged = false;
                if let Some(first_chunk) = next_chunks.front_mut()
                    && let Some(first_head) = first_chunk.first_mut()
                    && (*first_head & 0xffff) == RESET
                {
                    let mut acc_inner = held(&a.rec.inner);
                    if let Some(last_chunk) = acc_inner.chunks.back_mut()
                        && last_chunk.last() == Some(&CLOSE)
                    {
                        last_chunk.pop();
                        if last_chunk.is_empty() {
                            acc_inner.chunks.pop_back();
                        }
                        *first_head = SOFT_RESET | (*first_head & !0xffff);
                        acc_inner.chunks.append(&mut next_chunks);
                        acc_inner.words = acc_inner.words.saturating_sub(1) + m.words;
                        acc_inner.cost += next_cost;
                        acc_inner.handed = acc_inner.chunks.len() as u64;
                        a.rec
                            .weight
                            .store(acc_inner.cost.max((acc_inner.words / 64).max(1)), Relaxed);
                        merged = true;
                    }
                }
                if merged {
                    a.cost += m.cost;
                    a.words += m.words;
                    a.lists += 1;
                    a.tiny = a.cost <= policy.tiny_limit && a.words <= policy.tiny_words;
                    remaining -= 1;
                    continue;
                }
                // Fallback if chunks changed unexpectedly: put back and flush.
                {
                    let mut next_inner = held(&rec.inner);
                    next_inner.chunks = next_chunks;
                    next_inner.words = m.words;
                    next_inner.cost = next_cost;
                    next_inner.handed = next_inner.chunks.len() as u64;
                }
            }
            flush_acc(&mut acc, &mut out);
        }
        acc = Some(Acc { rec, cost: m.cost, words: m.words, lists: 1, tiny: m.tiny });
    }
    flush_acc(&mut acc, &mut out);
    out
}

/// The recordings of submitted lists, in order (one that was not begun is left
/// out). When [`translate_at_submit`] is active, all recordings in the
/// submission are scheduled onto [`READY`] together right here so workers
/// translate them in parallel only after the title has finalised their
/// descriptors and upload data.
pub(crate) fn submitted(lists: &[This]) -> Arc<[Arc<Recording>]> {
    let mut to_schedule: Vec<(usize, Arc<Recording>)> = Vec::new();
    let mut staged: Vec<(Arc<Recording>, bool, bool)> = Vec::with_capacity(lists.len());
    let do_split = split_large();
    let do_coalesce = coalesce_lists();
    let mut dup_mask: Vec<bool> = if do_coalesce && lists.len() > 1 {
        let mut d = vec![false; lists.len()];
        for i in 0..lists.len() {
            if lists[i].is_null() {
                continue;
            }
            for j in (i + 1)..lists.len() {
                if lists[i] == lists[j] {
                    d[i] = true;
                    d[j] = true;
                }
            }
        }
        d
    } else {
        Vec::new()
    };
    let _ = &mut dup_mask;
    for (idx, &l) in lists.iter().enumerate() {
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
            let can_coalesce = do_coalesce && parts.len() == 1 && !dup_mask.get(idx).copied().unwrap_or(false);
            for part in parts {
                staged.push((part, true, can_coalesce));
            }
        } else {
            staged.push((rec, false, false));
        }
    }
    let recs: Vec<Arc<Recording>> = if do_coalesce && staged.len() >= 2 {
        let mut defer_flags: Vec<(Arc<Recording>, bool)> = Vec::with_capacity(staged.len());
        let mut out = Vec::with_capacity(staged.len());
        // Flush deferred contiguous runs through `coalesce_recordings` while keeping
        // non-deferred recordings untouched at their exact positions.
        let mut run: Vec<(Arc<Recording>, bool)> = Vec::new();
        for (rec, deferred, can_c) in staged {
            if deferred {
                run.push((rec, can_c));
            } else {
                if !run.is_empty() {
                    for merged in coalesce_recordings(std::mem::take(&mut run)) {
                        defer_flags.push((merged.clone(), true));
                        out.push(merged);
                    }
                }
                out.push(rec);
            }
        }
        if !run.is_empty() {
            for merged in coalesce_recordings(run) {
                defer_flags.push((merged.clone(), true));
                out.push(merged);
            }
        }
        for (part, _) in defer_flags {
            if let Some(weight) = part.mark_ready() {
                to_schedule.push((weight, part));
            }
        }
        out
    } else {
        let mut out = Vec::with_capacity(staged.len());
        for (part, deferred, _) in staged {
            if deferred
                && let Some(weight) = part.mark_ready()
            {
                to_schedule.push((weight, part.clone()));
            }
            out.push(part);
        }
        out
    };
    let recs: Arc<[Arc<Recording>]> = recs.into();
    let n = to_schedule.len();
    if n > 0 {
        let batch_seq = SUBMIT_SEQ.fetch_add(1, Relaxed);
        for (_, rec) in &to_schedule {
            rec.submit_seq.store(batch_seq, Relaxed);
        }
        if n > 1 {
            // Longest-Processing-Time-first (LPT): enqueue heavy recordings
            // first so giant indirect/draw lists start on the first idle
            // workers instead of sitting at the tail and stalling `lane_wait: rec`.
            to_schedule.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        }
        {
            let use_affinity = affinity_enabled();
            let mut ready = held(&READY);
            for (_, rec) in to_schedule {
                ready.push(rec, use_affinity);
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
        let co0 = THIN_COALESCED[0].swap(0, Relaxed) as f64 / frames;
        let co1 = THIN_COALESCED[1].swap(0, Relaxed) as f64 / frames;
        let sr = std::mem::take(&mut *held(&REC_MAX_INFO));
        let ck: Vec<f64> = crate::descriptor::host::LIST_COLD_KIND
            .iter()
            .map(|a| a.swap(0, Relaxed) as f64 / frames)
            .collect();
        let pb: Vec<f64> = crate::descriptor::host::PB_COLD_PROF
            .iter()
            .map(|a| a.swap(0, Relaxed) as f64 / frames)
            .collect();
        tracing::info!(
            "thin_prof/f (thread-ms / calls): draw={:.1}ms/{:.0} dispatch={:.1}ms/{:.0} indirect={:.1}ms/{:.0} bind={:.1}ms/{:.0} [pipe={:.1} tbl={:.1} vc={:.1} rtv={:.1} bar={:.1} st={:.1}] reset_close={:.1}ms/{:.0} hwrt={:.1}ms/{:.0} other={:.1}ms/{:.0} | rec_max={:.2}ms[c={} ind={:.1}/{}, drw={:.1}/{}, dsp={:.1}/{}, rc={:.1}, hwrt={:.1}, maxop={:.2}ms/op={}] (>2ms={:.1}/f >5ms={:.1}/f split={:.1}->{:.1}/f coal={:.1}->{:.1}/f) | cold/f(ot={:.0} ob={:.0} pt={:.0} pb={:.0} exact={:.0} ep={:.2} ov={:.2}) | pb_prof/f(copy={:.1}ms ins={:.1}ms evict={:.1}ms ev_tot={:.0} ev_unused={:.0} hot={:.0})",
            p[0], c[0], p[1], c[1], p[2], c[2], bind_ms, bind_c, p[3], p[4], p[5], p[6], p[7], p[8], p[9], c[9], p[10], c[10], p[11], c[11],
            max_rec_ms, sr.calls, sr.ind_us as f64 / 1000.0, sr.ind_n, sr.drw_us as f64 / 1000.0, sr.drw_n,
            sr.dsp_us as f64 / 1000.0, sr.dsp_n, sr.rc_us as f64 / 1000.0, sr.hwrt_us as f64 / 1000.0,
            sr.max_op_us as f64 / 1000.0, sr.max_op, slow2, slow5, sp0, sp1, co0, co1,
            ck[0], ck[1], ck[2], ck[3], ck[6], ck[4], ck[5],
            pb[0] / 1e6, pb[1] / 1e6, pb[2] / 1e6, pb[3], pb[4], pb[5]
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
static THIN_COALESCED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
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
    } else if op == RESET || op == SOFT_RESET || op == CLOSE {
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
    crate::prod_default!("VICTORY_THIN_COALESCE")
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
/// Lightweight boundary between consecutive small Direct guest recordings
/// coalesced onto one open `HostList` (`VICTORY_THIN_COALESCE_LISTS`).
const SOFT_RESET: u64 = after(19);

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
    #[cfg(windows)]
    if count > 0 && crate::barriers::title_enhanced() {
        thread_local! {
            static ENH_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let wrote = ENH_BUF.with_borrow_mut(|buf| {
            buf.clear();
            if crate::barriers::serialize_groups(count, groups, buf) {
                front(this).put_with(
                    BARRIER_GROUPS,
                    &[(buf.len() as u64) | (1u64 << 62)],
                    &[buf.as_slice()],
                );
                true
            } else {
                false
            }
        });
        if wrote {
            return;
        }
    }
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

/// Whether consecutive narrow `BARRIER_GROUPS` calls separated only by pure
/// CPU state-setting ops are coalesced into one `replay_narrow_barrier_groups`
/// flush right before the next executing GPU command (`VICTORY_COALESCE_BARRIERS`,
/// default ON via `toggled!`).
#[cfg(windows)]
fn coalesce_barriers() -> bool {
    crate::toggled!("VICTORY_COALESCE_BARRIERS")
}

/// True for thin-tape opcodes that only update CPU-side `draw::State` or upload
/// retention lists without emitting any GPU command or D3D12 barrier.
#[cfg(windows)]
const fn is_pure_state_op(op: u64) -> bool {
    op == Plain::TOPOLOGY as u64
        || op == Plain::STENCIL_REF as u64
        || op == Plain::DEPTH_BOUNDS as u64
        || op == Plain::COMPUTE_TABLE as u64
        || op == Plain::GRAPHICS_TABLE as u64
        || op == Plain::COMPUTE_CONSTANT as u64
        || op == Plain::GRAPHICS_CONSTANT as u64
        || op == Plain::COMPUTE_VIEW as u64
        || op == Plain::GRAPHICS_VIEW as u64
        || op == Plain::SET_PIPELINE as u64
        || op == Plain::SAMPLE_MASK as u64
        || op == UPLOAD
        || op == VIEWPORTS
        || op == SCISSORS
        || op == BLEND_FACTOR
        || op == HEAPS
        || op == COMPUTE_CONSTANTS
        || op == GRAPHICS_CONSTANTS
        || op == INDEX_BUFFER
        || op == VERTEX_BUFFERS
        || op == TARGETS
}

#[cfg(windows)]
thread_local! {
    static PENDING_NARROW: std::cell::RefCell<Vec<super::CompactBarrier>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn translate_prof(list: This, stream: &[u64], left: impl Fn() -> bool) -> (u64, bool, Option<ChunkProf>) {
    let (mut i, mut calls, mut closed) = (0, 0, false);
    let mut skip = left();
    let prof = crate::asked_for!("VICTORY_PROF_REFRESH");
    #[cfg(windows)]
    let coal_bar = coalesce_barriers();
    #[cfg(windows)]
    let mut pending_narrow: Vec<super::CompactBarrier> =
        PENDING_NARROW.with_borrow_mut(|v| {
            v.clear();
            std::mem::take(v)
        });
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
        #[cfg(windows)]
        if coal_bar && op == BARRIER_GROUPS && !skip && w.first().is_some_and(|&h| h & (1u64 << 63) != 0) {
            let cnt = (w[0] & 0xFFFF_FFFF) as usize;
            if cnt == 0 {
                super::replay_narrow_barrier_groups(list, 0, std::ptr::null());
            } else {
                let src: *const super::CompactBarrier = at_or(w, 1);
                // SAFETY: `barrier_groups` serialized `cnt` `CompactBarrier` records inline after `w[0]`.
                pending_narrow.extend_from_slice(unsafe { std::slice::from_raw_parts(src, cnt) });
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
            }
            continue;
        }
        #[cfg(windows)]
        if !pending_narrow.is_empty() && !is_pure_state_op(op) {
            if !skip {
                super::replay_narrow_barrier_groups(list, pending_narrow.len(), pending_narrow.as_ptr());
            }
            pending_narrow.clear();
        }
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
                SOFT_RESET => {
                    super::soft_reset(list, w[0] as This);
                }
                CLOSE => {
                    super::close(list);
                    closed = true;
                }
                BARRIER => {
                    super::barrier(list, n as u32, at_or(w, 1));
                }
                BARRIER_GROUPS => {
                    #[cfg(windows)]
                    if w[0] & (1u64 << 62) != 0 {
                        let byte_len = (w[0] & 0xFFFF_FFFF) as usize;
                        let ptr: *const u8 = at_or(w, 1);
                        // SAFETY: `barrier_groups` serialized `byte_len` bytes inline after `w[0]`.
                        let bytes = unsafe { std::slice::from_raw_parts(ptr, byte_len) };
                        super::replay_enhanced_barrier_groups(list, bytes);
                    } else if w[0] & (1u64 << 63) != 0 {
                        super::replay_narrow_barrier_groups(list, (w[0] & 0xFFFF_FFFF) as usize, at_or(w, 1));
                    } else {
                        super::barrier_groups(list, n as u32, std::ptr::null());
                    }
                    #[cfg(not(windows))]
                    super::barrier_groups(list, n as u32, std::ptr::null());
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
    #[cfg(windows)]
    {
        if !pending_narrow.is_empty() && !skip {
            super::replay_narrow_barrier_groups(list, pending_narrow.len(), pending_narrow.as_ptr());
        }
        pending_narrow.clear();
        PENDING_NARROW.with_borrow_mut(|v| {
            if v.capacity() < pending_narrow.capacity() {
                *v = pending_narrow;
            }
        });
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
#[path = "../../tests/unit/list/thin/repeat_tests.rs"]
mod repeat_tests;

#[cfg(test)]
#[path = "../../tests/unit/list/thin.rs"]
mod tests;
