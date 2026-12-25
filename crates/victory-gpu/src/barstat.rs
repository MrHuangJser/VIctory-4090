//! `VICTORY_BARRIER_STATS=1`: what the host list's barriers are, and how many of the title's UAV barriers
//! are provably unnecessary. Diagnostics only: off by default, and then one cached flag read per
//! `ResourceBarrier` call and per dispatch.
//!
//! Every `ResourceBarrier` the layer records goes through [`rb`] (counted by kind). The title's own
//! UAV-type waits (its barriers, enhanced barrier groups and pipeline syncs: the places that record a
//! global or per-resource UAV barrier) and its dispatches are followed per command list by [`Track`].
//!
//! The estimate of redundant UAV barriers, per list, is conservative: a title wait between two
//! dispatches is redundant only if the later dispatch touches nothing the work since the last
//! *needed* wait touched, unless both only read it (reads and writes both count, so
//! read-after-write, write-after-write and write-after-read are all hazards). What a dispatch touches
//! is read from its bindings: the descriptor-table entries its shader names, its root views, and an
//! indirect dispatch's argument and count ranges. Anything else (bindings by title address, shaders
//! that index descriptors dynamically, views over memory the title placed, resources that alias
//! memory) is unknown, and an unknown dispatch, a draw, a copy or the start of a list in between
//! counts the wait as needed.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D12::*;

/// Whether `VICTORY_BARRIER_STATS` is on (read once).
#[inline]
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_BARRIER_STATS"))
}

const CALLS: usize = 0;
const GLOBAL_UAV: usize = 1;
const RES_UAV: usize = 2;
const TRANSITION: usize = 3;
const ALIASING: usize = 4;
const ENH_CALLS: usize = 5;
const ENH_GLOBAL: usize = 6;
const ENH_BUFFER: usize = 7;
const ENH_TEXTURE: usize = 8;
const DISPATCH_DIRECT: usize = 9;
const DISPATCH_INDIRECT: usize = 10;
const TITLE_WAITS: usize = 11;
const REDUNDANT: usize = 12;
const NEEDED: usize = 13;
const BACK_TO_BACK: usize = 14;
const UNKNOWN_BINDING: usize = 15;
const UNKNOWN_BETWEEN: usize = 16;
const UNKNOWN_END: usize = 17;
const RAW_TEX_BARRIERS: usize = 18;
const RAW_TEX_LAYOUT_UNDEFINED: usize = 19;
const RAW_TEX_FLAG_DISCARD: usize = 20;
const DEPTH_UNORDERED_GLOBAL: usize = 21;
const UAV_TO_OTHER_GLOBAL: usize = 22;
const NARROW_ENH_GLOBAL_REQ: usize = 23;
const NARROW_ENH_GLOBAL_EMIT: usize = 24;
const NARROW_ENH_BUF_REQ: usize = 25;
const NARROW_ENH_BUF_EMIT: usize = 26;
const GLOBAL_BOTH_ALL: usize = 27;
const GLOBAL_ONE_ALL: usize = 28;
const GLOBAL_NEITHER_ALL: usize = 29;
const TEX_TRANSITION_REPLACED: usize = 30;
const TEX_FIRST_TOUCH_DEFERRED: usize = 31;
const TEX_SAME_STATE_FALLBACK: usize = 32;
const RAW_TEX_DISCARD_CANDIDATE: usize = 33;
const RAW_TEX_DISCARD_OVERLAP: usize = 34;
const UAV_TO_OTHER_DEDUPED: usize = 35;
const COUNTERS: usize = 36;
/// Run histograms follow the counters: seven buckets each.
const BUCKETS: usize = 7;
const RUNS: usize = COUNTERS;
const RUNS_IF_DROPPED: usize = COUNTERS + BUCKETS;
const SLOTS: usize = COUNTERS + 2 * BUCKETS;

static COUNT: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

fn add(slot: usize, n: u64) {
    COUNT[slot].fetch_add(n, Relaxed);
}

fn bucket(run: u32) -> usize {
    match run {
        0..=1 => 0,
        2 => 1,
        3..=4 => 2,
        5..=8 => 3,
        9..=16 => 4,
        17..=32 => 5,
        _ => 6,
    }
}

/// Records `barriers` on `list`, counted by kind when the statistics are on.
///
/// # Safety
/// As `ID3D12GraphicsCommandList::ResourceBarrier`.
pub(crate) unsafe fn rb(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    if on() {
        add(CALLS, 1);
        for b in barriers {
            match b.Type {
                D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => add(TRANSITION, 1),
                D3D12_RESOURCE_BARRIER_TYPE_ALIASING => add(ALIASING, 1),
                D3D12_RESOURCE_BARRIER_TYPE_UAV => {
                    // SAFETY: the type says which member is set.
                    if unsafe { &b.Anonymous.UAV }.pResource.is_none() {
                        add(GLOBAL_UAV, 1);
                    } else {
                        add(RES_UAV, 1);
                    }
                }
                _ => {}
            }
        }
    }
    // SAFETY: the caller's.
    unsafe { list.ResourceBarrier(barriers) };
}

/// An enhanced `Barrier` call with this many global, buffer and texture barriers.
pub(crate) fn enhanced(globals: usize, buffers: usize, textures: usize) {
    if on() {
        add(ENH_CALLS, 1);
        add(ENH_GLOBAL, globals as u64);
        add(ENH_BUFFER, buffers as u64);
        add(ENH_TEXTURE, textures as u64);
    }
}

/// Counts a raw `TitleTextureBarrier` prior to classification when
/// `VICTORY_BARRIER_STATS=1`: `layout_before == 0xFFFF_FFFF (UNDEFINED)` and
/// `flags & 0x1 (DISCARD)`.
#[inline]
pub(crate) fn note_raw_texture_barrier(layout_before: u32, flags: u32) {
    if on() {
        record_raw_texture_barrier(layout_before, flags);
    }
}

#[inline]
fn record_raw_texture_barrier(layout_before: u32, flags: u32) {
    const LAYOUT_UNDEFINED: u32 = 0xFFFF_FFFF;
    const FLAG_DISCARD: u32 = 0x1;
    let is_undefined = layout_before == LAYOUT_UNDEFINED;
    let is_discard = (flags & FLAG_DISCARD) != 0;
    add(RAW_TEX_BARRIERS, 1);
    if is_undefined {
        add(RAW_TEX_LAYOUT_UNDEFINED, 1);
    }
    if is_discard {
        add(RAW_TEX_FLAG_DISCARD, 1);
    }
    if is_undefined || is_discard {
        add(RAW_TEX_DISCARD_CANDIDATE, 1);
    }
    if is_undefined && is_discard {
        add(RAW_TEX_DISCARD_OVERLAP, 1);
    }
}

/// Counts emitted enhanced `D3D12_GLOBAL_BARRIER` sync-scope breakdown when
/// `VICTORY_BARRIER_STATS=1`: both sides `SYNC_ALL`, one side `SYNC_ALL`, or
/// neither side `SYNC_ALL` (`Order 1`).
#[inline]
pub(crate) fn note_enhanced_global_sync(sync_before_all: bool, sync_after_all: bool) {
    if on() {
        record_enhanced_global_sync(sync_before_all, sync_after_all);
    }
}

#[inline]
fn record_enhanced_global_sync(sync_before_all: bool, sync_after_all: bool) {
    match (sync_before_all, sync_after_all) {
        (true, true) => add(GLOBAL_BOTH_ALL, 1),
        (true, false) | (false, true) => add(GLOBAL_ONE_ALL, 1),
        (false, false) => add(GLOBAL_NEITHER_ALL, 1),
    }
}

/// Counts a narrow per-texture barrier successfully replaced by a targeted
/// legacy `TRANSITION` (`Order 1`).
#[inline]
pub(crate) fn note_tex_transition_replaced() {
    if on() {
        add(TEX_TRANSITION_REPLACED, 1);
    }
}

/// Counts a narrow per-texture barrier whose first touch in the list was
/// deferred to `plan_prelude` (`Order 1`).
#[inline]
pub(crate) fn note_tex_first_touch_deferred() {
    if on() {
        add(TEX_FIRST_TOUCH_DEFERRED, 1);
    }
}

/// Counts a narrow per-texture barrier that found the texture already in its
/// target state (`Order 1`).
#[inline]
pub(crate) fn note_tex_same_state_fallback() {
    if on() {
        add(TEX_SAME_STATE_FALLBACK, 1);
    }
}

/// Counts a `from_uav_to_other` fallback global barrier eliminated by the
/// same-batch full-resource `UAV -> non-UAV` dedup certificate (`Order 4`).
#[inline]
pub(crate) fn note_uav_to_other_deduped() {
    if on() {
        add(UAV_TO_OTHER_DEDUPED, 1);
    }
}

/// Counts a `depth_and_unordered` texture barrier fallback that triggered `push_global`.
#[inline]
pub(crate) fn note_depth_and_unordered_global() {
    if on() {
        add(DEPTH_UNORDERED_GLOBAL, 1);
    }
}

/// Counts a `from_uav_to_other` texture barrier that triggered `push_global`.
#[inline]
pub(crate) fn note_from_uav_to_other_global() {
    if on() {
        add(UAV_TO_OTHER_GLOBAL, 1);
    }
}

/// Counts requested vs actually emitted global and buffer enhanced barriers in
/// `emit_narrow_barrier_groups` (capturing coalescing, subsumed-buffer pruning,
/// and legacy fallback).
#[inline]
pub(crate) fn note_narrow_enhanced(
    req_globals: usize,
    req_buffers: usize,
    emit_globals: usize,
    emit_buffers: usize,
) {
    if on() {
        record_narrow_enhanced(req_globals, req_buffers, emit_globals, emit_buffers);
    }
}

#[inline]
fn record_narrow_enhanced(
    req_globals: usize,
    req_buffers: usize,
    emit_globals: usize,
    emit_buffers: usize,
) {
    add(NARROW_ENH_GLOBAL_REQ, req_globals as u64);
    add(NARROW_ENH_BUF_REQ, req_buffers as u64);
    add(NARROW_ENH_GLOBAL_EMIT, emit_globals as u64);
    add(NARROW_ENH_BUF_EMIT, emit_buffers as u64);
}

/// Something a dispatch touches: a range of title memory, or a host texture.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Key {
    Range(u64, u64),
    Texture(usize),
}

impl Key {
    fn overlaps(self, other: Key) -> bool {
        match (self, other) {
            (Key::Range(a, b), Key::Range(c, d)) => a < d && c < b,
            (Key::Texture(a), Key::Texture(b)) => a == b,
            _ => false,
        }
    }
}

/// What a dispatch reads and writes (`true`: writes).
#[derive(Default)]
pub(crate) struct Access(pub(crate) Vec<(Key, bool)>);

impl Access {
    /// A range of title memory; at least one byte.
    pub(crate) fn range(&mut self, at: u64, len: u64, write: bool) {
        self.0.push((Key::Range(at, at.saturating_add(len.max(1))), write));
    }
}

/// Why a wait could not be judged.
#[derive(Clone, Copy)]
enum Why {
    Binding,
    Between,
    End,
}

/// The title's waits and dispatches in one command list.
pub(crate) struct Track {
    /// What dispatches touched since the last wait found needed.
    pending: Vec<(Key, bool)>,
    /// Work not seen, or a dispatch not understood, since that wait (a new list starts so: what ran before
    /// is unknown).
    unknown: bool,
    /// Title waits since the last dispatch or draw, and whether one of them waits for all resources.
    waiting: u32,
    waiting_global: bool,
    /// Dispatches since the last title wait; and since the last one found needed.
    run: u32,
    run_if_dropped: u32,
}

impl Default for Track {
    fn default() -> Self {
        Track { pending: Vec::new(), unknown: true, waiting: 0, waiting_global: false, run: 0, run_if_dropped: 0 }
    }
}

impl Track {
    /// The title waits for earlier shader writes (all resources, or one).
    pub(crate) fn wait(&mut self, global: bool) {
        add(TITLE_WAITS, 1);
        if self.run > 0 {
            add(RUNS + bucket(self.run), 1);
            self.run = 0;
        }
        self.waiting += 1;
        self.waiting_global |= global;
    }

    /// A dispatch (`None`: what it touches is not known).
    pub(crate) fn dispatch(&mut self, access: Option<Access>, indirect: bool) {
        add(if indirect { DISPATCH_INDIRECT } else { DISPATCH_DIRECT }, 1);
        if self.waiting > 0 {
            match &access {
                None => self.settle(Some(Why::Binding)),
                Some(_) if self.unknown => self.settle(Some(Why::Between)),
                Some(a) => {
                    let conflict = a.0.iter().any(|&(k, w)| self.pending.iter().any(|&(p, pw)| (w || pw) && k.overlaps(p)));
                    if conflict {
                        self.settle(None);
                    } else {
                        add(REDUNDANT, u64::from(self.waiting));
                        self.waiting = 0;
                    }
                }
            }
        }
        self.run += 1;
        self.run_if_dropped += 1;
        match access {
            Some(a) => {
                for (k, w) in a.0 {
                    match self.pending.iter_mut().find(|(p, _)| *p == k) {
                        Some(p) => p.1 |= w,
                        None => self.pending.push((k, w)),
                    }
                }
                // Too many to follow: from here on, unknown.
                if self.pending.len() > 512 {
                    self.pending.clear();
                    self.unknown = true;
                }
            }
            None => self.unknown = true,
        }
    }

    /// Work other than a dispatch that may touch anything (a draw, a copy).
    pub(crate) fn other_work(&mut self) {
        if self.waiting > 0 {
            self.settle(Some(Why::Between));
        }
        self.unknown = true;
    }

    /// The waits since the last dispatch are over: the first is needed (`why`: not provably, and for what
    /// reason), the others repeat it.
    fn settle(&mut self, why: Option<Why>) {
        let n = u64::from(self.waiting);
        match why {
            None => add(NEEDED, 1),
            Some(Why::Binding) => add(UNKNOWN_BINDING, 1),
            Some(Why::Between) => add(UNKNOWN_BETWEEN, 1),
            Some(Why::End) => add(UNKNOWN_END, 1),
        }
        add(BACK_TO_BACK, n - 1);
        if self.waiting_global {
            self.pending.clear();
            self.unknown = false;
        }
        if self.run_if_dropped > 0 {
            add(RUNS_IF_DROPPED + bucket(self.run_if_dropped), 1);
            self.run_if_dropped = 0;
        }
        self.waiting = 0;
        self.waiting_global = false;
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        if !on() {
            return;
        }
        if self.waiting > 0 {
            self.settle(Some(Why::End));
        }
        if self.run > 0 {
            add(RUNS + bucket(self.run), 1);
        }
        if self.run_if_dropped > 0 {
            add(RUNS_IF_DROPPED + bucket(self.run_if_dropped), 1);
        }
    }
}

/// The line of the frame-rate report: since the last, per frame.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let c: Vec<f64> = COUNT.iter().map(|c| c.swap(0, Relaxed) as f64 / frames).collect();
    let hist = |at: usize| {
        const NAMES: [&str; BUCKETS] = ["1", "2", "3-4", "5-8", "9-16", "17-32", "33+"];
        (0..BUCKETS).map(|i| format!("{}:{:.1}", NAMES[i], c[at + i])).collect::<Vec<_>>().join(" ")
    };
    tracing::info!(
        "barrier stats per frame (VICTORY_BARRIER_STATS=1): ResourceBarrier calls {:.0} with barriers: global UAV {:.0}, \
         per-resource UAV {:.0}, transition {:.0}, aliasing {:.0}; enhanced Barrier calls {:.0} with global {:.0} \
         (both_all {:.1}, one_all {:.1}, neither_all {:.1}), buffer {:.0}, texture {:.0}; \
         raw tex barriers {:.1} (layout_undefined {:.1}, flag_discard {:.1}, discard_cand {:.1}, discard_overlap {:.1}); \
         narrow tex outcomes: replaced {:.1}, first_touch_deferred {:.1}, same_state_fallback {:.1}, uav_deduped {:.1}; \
         narrow push_global: depth_and_unordered {:.1}, from_uav_to_other {:.1}; \
         narrow enhanced req/emit: global {:.1}/{:.1}, buffer {:.1}/{:.1}; \
         dispatches {:.0} direct + {:.0} indirect; title UAV-type waits (barrier, barrier group, pipeline sync) \
         {:.0}: redundant {:.0} (the next dispatch touches nothing the dispatches since the last needed wait touched, unless \
         both only read it; hazards counted: read after write, write after write, write after read), needed {:.0} (it does), \
         unknown {:.0} bindings + {:.0} draw/copy/list start between + {:.0} at list end (counted as needed), back-to-back \
         repeats of a needed wait {:.0}; dispatches per run with no title wait between: [{}]; if redundant waits were \
         dropped: [{}]; unknown = by-address, dynamically indexed or placed views; host-made waits (clamp passes, copies) \
         are in the counts but not judged",
        c[CALLS],
        c[GLOBAL_UAV],
        c[RES_UAV],
        c[TRANSITION],
        c[ALIASING],
        c[ENH_CALLS],
        c[ENH_GLOBAL],
        c[GLOBAL_BOTH_ALL],
        c[GLOBAL_ONE_ALL],
        c[GLOBAL_NEITHER_ALL],
        c[ENH_BUFFER],
        c[ENH_TEXTURE],
        c[RAW_TEX_BARRIERS],
        c[RAW_TEX_LAYOUT_UNDEFINED],
        c[RAW_TEX_FLAG_DISCARD],
        c[RAW_TEX_DISCARD_CANDIDATE],
        c[RAW_TEX_DISCARD_OVERLAP],
        c[TEX_TRANSITION_REPLACED],
        c[TEX_FIRST_TOUCH_DEFERRED],
        c[TEX_SAME_STATE_FALLBACK],
        c[UAV_TO_OTHER_DEDUPED],
        c[DEPTH_UNORDERED_GLOBAL],
        c[UAV_TO_OTHER_GLOBAL],
        c[NARROW_ENH_GLOBAL_REQ],
        c[NARROW_ENH_GLOBAL_EMIT],
        c[NARROW_ENH_BUF_REQ],
        c[NARROW_ENH_BUF_EMIT],
        c[DISPATCH_DIRECT],
        c[DISPATCH_INDIRECT],
        c[TITLE_WAITS],
        c[REDUNDANT],
        c[NEEDED],
        c[UNKNOWN_BINDING],
        c[UNKNOWN_BETWEEN],
        c[UNKNOWN_END],
        c[BACK_TO_BACK],
        hist(RUNS),
        hist(RUNS_IF_DROPPED),
    );
}

#[cfg(test)]
#[path = "../tests/unit/barstat.rs"]
mod tests;
