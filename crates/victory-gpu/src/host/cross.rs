//! Cross-shadow GPU-to-GPU synchronisation when a submission refreshes a host
//! copy over title memory that an in-flight submission's shaders may still be
//! writing through a different host copy (`VICTORY_CROSS_SHADOW_SYNC`, default
//! on; `=0` disables).
//!
//! Why: a title frequently writes shader output (e.g. GPU culling / indirect
//! draw counts or skinning/heap writes) through one `Arc<Shadow>` while a
//! subsequent submission reads the same title address range through a second,
//! overlapping `Arc<Shadow>` (`Step::Refresh`). While the writer flight is
//! still in flight or being landed by the relay thread, title memory does not
//! hold the shader output yet, `blocked_with` skips `Step::Refresh`, and
//! `stale_under_flights` checks `writes_pending()` only on the reader copy
//! (which is `false`). The reader therefore refreshes stale bytes from title
//! memory, causing intermittent 1-frame object/foliage dropouts proportional
//! to relay landing latency (caught directly by `upcheck::reads` in run a58n;
//! verified fixed at `0/333` pier frames in a58o, `0/457` in a58q, `0` drops on
//! 30 s open-world walk in a59a, and near-zero release overhead in a60e).
//!
//! What is done: for every `(reader, writer, lo, hi)` overlap resolved in
//! chronological flight order (`line.landing`, then `line.line`), concurrent
//! CPU writes in `[lo, hi)` are merged into `writer` first (`merge_under_writes`
//! and `card_sync`), and a standalone `cross_copy` command list executes strictly
//! after `card_sync` and strictly before `own.list()` / title `runs` /
//! `card_check`, copying `[lo, hi)` directly on the GPU from `writer.buffer` to
//! `reader.buffer` (`CopyBufferRegion`, zero CPU/GPU wait). If a carded reader
//! already holds `card_before` piece hashes, its touched 64 KiB pieces are
//! re-hashed into `before` at the end of `cross_copy`. Cases that cannot safely
//! GPU-copy (in-place shadows, overlapping pending/current shader writes on the
//! reader) fall back to waiting only for the conflicting writer flights to land.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::*;
use crate::shadow::Shadow;

const PIECE: usize = 64 << 10;

/// Whether cross-shadow `Step::Refresh` GPU-to-GPU synchronisation is enabled
/// (`VICTORY_CROSS_SHADOW_SYNC=0` disables; on by default).
pub(super) fn on() -> bool {
    crate::toggled!("VICTORY_CROSS_SHADOW_SYNC")
}

/// One GPU-to-GPU copy from `writer.buffer` to `reader.buffer` covering title
/// memory `[lo, hi)`.
pub(super) struct CrossOp {
    pub(super) reader: Arc<Shadow>,
    pub(super) writer: Arc<Shadow>,
    pub(super) lo: usize,
    pub(super) hi: usize,
}

/// One GPU-ordered transient upload copy into a non-carded host buffer that
/// would otherwise race with an in-flight `cross_copy` on shared L0 memory.
pub(super) struct PreUpload {
    pub(super) dst: Arc<Shadow>,
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) upload: ID3D12Resource,
}

// SAFETY: `Arc<Shadow>` and `ID3D12Resource` are free-threaded COM/Send types.
unsafe impl Send for PreUpload {}

/// Planned cross-shadow actions for a single submission.
#[derive(Default)]
pub(super) struct Plan {
    /// GPU-copyable overlaps (disjoint per reader, ordered chronologically).
    pub(super) ops: Vec<CrossOp>,
    /// Transient upload copies replacing CPU refreshes on conflicting non-carded buffers.
    pub(super) uploads: Vec<PreUpload>,
    /// Coalesced unique `(writer, lo, hi)` spans derived once from `ops`.
    pub(super) writers: Vec<(Arc<Shadow>, usize, usize)>,
    /// Subset of `writers` (`(lo, hi)`) whose `writer.asked_ahead()` is true
    /// and whose originating `reader.asked_ahead()` was false, so `ask_first`
    /// may not have covered those title pages yet.
    pub(super) extra_ask: Vec<(usize, usize)>,
    /// Conflicting writer ranges that must land before preparing proceeds.
    pub(super) waits: Vec<(Arc<Shadow>, usize, usize)>,
}

impl Plan {
    pub(super) fn clear(&mut self) {
        self.ops.clear();
        self.uploads.clear();
        self.writers.clear();
        self.extra_ask.clear();
        self.waits.clear();
    }

    pub(super) fn has_gpu_work(&self) -> bool {
        !self.ops.is_empty() || !self.uploads.is_empty()
    }
}

struct Recorded {
    prelude: Prelude,
    _kept: Vec<Arc<Shadow>>,
    _uploads: Vec<ID3D12Resource>,
}

// SAFETY: D3D12 COM objects and `Arc<Shadow>` are free-threaded; the prelude
// is recorded once, owned exclusively by the `Flight` until its GPU fence
// completes, and then recycled into `CROSS_WORK`.
unsafe impl Send for Recorded {}

/// Hand-off slot allowing `victory-send` (`VICTORY_SUBMIT_SPLIT=1`) to record
/// the `cross_copy` command list off the `victory-submit` critical path while
/// `Flight` retains ownership for recycling once the GPU fence completes.
pub(super) struct CrossSlot(Arc<Mutex<Option<Recorded>>>);

/// Resources owned by a recorded (or pending-record) `cross_copy` command list
/// until its flight's GPU fence completes.
pub(super) struct CrossWork {
    recorded: Arc<Mutex<Option<Recorded>>>,
    /// Monotonic fence value signalled on [`CROSS_FENCE`] immediately after
    /// `cross_copy` executes (`0` when `noncarded_dsts` is empty).
    fence_val: u64,
    /// Non-carded reader ranges written on the GPU by `cross_copy`, guarded
    /// against CPU/GPU write races while `cross_copy` is still executing.
    noncarded_dsts: Arc<[(Arc<Shadow>, usize, usize)]>,
}

// SAFETY: `Arc<Mutex<Option<Recorded>>>` and `Vec<(Arc<Shadow>, usize, usize)>`
// are `Send`; D3D12 COM resources inside `Recorded` are recycled only after the
// flight's GPU fence completes.
unsafe impl Send for CrossWork {}

struct CrossFence {
    fence: ID3D12Fence,
    next: AtomicU64,
}

// SAFETY: `ID3D12Fence` is free-threaded COM.
unsafe impl Send for CrossFence {}
// SAFETY: `ID3D12Fence` is free-threaded COM.
unsafe impl Sync for CrossFence {}

static CROSS_FENCE: OnceLock<Option<CrossFence>> = OnceLock::new();

fn cross_fence(device: &ID3D12Device) -> Option<&'static CrossFence> {
    CROSS_FENCE
        .get_or_init(|| {
            // SAFETY: plain D3D12 fence creation.
            unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }
                .inspect_err(|e| tracing::warn!(error = %e, "no dedicated fence for cross-shadow GPU copies"))
                .ok()
                .map(|fence| CrossFence {
                    fence,
                    next: AtomicU64::new(0),
                })
        })
        .as_ref()
}

pub(super) fn signal(device: &ID3D12Device, queue: &ID3D12CommandQueue, value: u64) {
    if value == 0 {
        return;
    }
    if let Some(cf) = cross_fence(device) {
        // SAFETY: `queue` and `cf.fence` are live D3D12 objects.
        let _ = unsafe { queue.Signal(&cf.fence, value) };
    }
}

pub(super) fn wait_fence(device: &ID3D12Device, target: u64, event: HANDLE) {
    if target == 0 {
        return;
    }
    if let Some(cf) = cross_fence(device) {
        // SAFETY: `cf.fence` is live and `event` is owned/serialised by the caller under `submitted`.
        unsafe { wait_host_fence(&cf.fence, target, event, "cross_noncarded") };
    }
}

static CROSS_WORK: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());

/// Since the last frame-rate line:
/// `[0]` GPU copy ops, `[1]` bytes copied, `[2]` submissions with cross_copy,
/// `[3]` fallback waits, `[4]` non-carded fence waits, `[5]` carded reader rehashes,
/// `[6]` non-carded GPU pre-uploads avoiding CPU fence waits.
static STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

pub(super) fn note_fallback_wait() {
    STATS[3].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn note_noncarded_wait() {
    STATS[4].fetch_add(1, Ordering::Relaxed);
}

/// An in-flight write event in chronological order, used by the pure-Rust
/// interval resolver.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WriteEvent<T> {
    /// Declared shader write (`flight.back`) through a host copy.
    Back(usize, T),
    /// Non-back write (`card_steps` copy, texture/buffer read-back, or
    /// bottom-of-pipe write) that supersedes older `Back` writes on its span.
    Other,
}

/// Resolves chronological `events` once into sorted, disjoint, coalesced
/// `(lo, hi, writer_id, payload)` segments describing the latest `Back` writer
/// at every title address (with `Other` events leaving gaps). Walks `events`
/// newest-to-oldest maintaining a sorted disjoint `covered` set so repeated
/// whole-heap flights and hundreds of older 4-byte `Late::Write`s covered by a
/// newer flight are skipped in O(log K) without fragmenting active intervals.
fn resolve_latest_writers<T: Clone>(
    events: &[(WriteEvent<T>, usize, usize)],
) -> Vec<(usize, usize, usize, T)> {
    if events.is_empty() {
        return Vec::new();
    }
    let mut covered: Vec<(usize, usize)> = Vec::new();
    let mut out: Vec<(usize, usize, usize, T)> = Vec::new();
    for (event, w_from, w_to) in events.iter().rev() {
        let (lo, hi) = (*w_from, *w_to);
        if lo >= hi {
            continue;
        }
        let idx = covered.partition_point(|c| c.1 <= lo);
        if let Some(&(c_lo, c_hi)) = covered.get(idx)
            && c_lo <= lo
            && hi <= c_hi
        {
            continue;
        }
        let mut cursor = lo;
        let mut end_idx = idx;
        while end_idx < covered.len() && covered[end_idx].0 < hi {
            let (c_lo, c_hi) = covered[end_idx];
            if cursor < c_lo
                && let WriteEvent::Back(wid, payload) = event
            {
                out.push((cursor, c_lo, *wid, payload.clone()));
            }
            cursor = cursor.max(c_hi);
            end_idx += 1;
        }
        if cursor < hi
            && let WriteEvent::Back(wid, payload) = event
        {
            out.push((cursor, hi, *wid, payload.clone()));
        }
        let mut merge_start = idx;
        let mut merge_end = end_idx;
        let mut new_lo = lo;
        let mut new_hi = hi;
        if merge_start > 0 && covered[merge_start - 1].1 == new_lo {
            merge_start -= 1;
            new_lo = covered[merge_start].0;
        }
        if merge_end > merge_start {
            new_lo = new_lo.min(covered[merge_start].0);
            new_hi = new_hi.max(covered[merge_end - 1].1);
        }
        if merge_end < covered.len() && covered[merge_end].0 == new_hi {
            new_hi = covered[merge_end].1;
            merge_end += 1;
        }
        covered.splice(merge_start..merge_end, std::iter::once((new_lo, new_hi)));
    }
    if out.is_empty() {
        return out;
    }
    out.sort_unstable_by_key(|s| s.0);
    let mut coalesced: Vec<(usize, usize, usize, T)> = Vec::with_capacity(out.len());
    for (lo, hi, wid, payload) in out {
        if let Some(prev) = coalesced.last_mut()
            && prev.2 == wid
            && prev.1 == lo
        {
            prev.1 = hi;
        } else {
            coalesced.push((lo, hi, wid, payload));
        }
    }
    coalesced
}

/// Binary-searches the sorted disjoint `latest` writer map for intervals
/// overlapping `[from, to)` written by any shadow other than `reader_id`.
fn query_latest_writers<T>(
    latest: &[(usize, usize, usize, T)],
    reader_id: usize,
    from: usize,
    to: usize,
) -> impl Iterator<Item = (&T, usize, usize)> {
    let start = latest.partition_point(|s| s.1 <= from);
    latest[start..]
        .iter()
        .take_while(move |s| s.0 < to)
        .filter_map(move |(a, b, wid, payload)| {
            if *wid == reader_id {
                return None;
            }
            let lo = from.max(*a);
            let hi = to.min(*b);
            (lo < hi).then_some((payload, lo, hi))
        })
}

/// Resolves which latest chronological `Back` writer(s) cover `[r_from, r_to)`
/// of `reader_id`. Used directly by unit tests to verify chronological
/// resolution semantics.
#[cfg(test)]
fn resolve_reader_overlaps<T: Clone>(
    reader_id: usize,
    r_from: usize,
    r_to: usize,
    events: &[(WriteEvent<T>, usize, usize)],
) -> Vec<(T, usize, usize)> {
    if r_from >= r_to || events.is_empty() {
        return Vec::new();
    }
    let latest = resolve_latest_writers(events);
    query_latest_writers(&latest, reader_id, r_from, r_to)
        .map(|(p, lo, hi)| (p.clone(), lo, hi))
        .collect()
}

/// Computes the cross-shadow sync plan against all in-flight and currently
/// landing flights in [`LINE`] for a submission's refreshed `batch` and `runs`.
/// Drops the [`LINE`] lock immediately after snapshotting active writers so no
/// downstream lock (`list.deferred()`, `shadow.pending`) is ever nested under `LINE`.
pub(super) fn plan(batch: &Batch, runs: &[&HostList]) -> Plan {
    let mut out = Plan::default();
    if !on() || batch.spans.is_empty() {
        return out;
    }
    let mut batch_min = usize::MAX;
    let mut batch_max = 0usize;
    for (reader, r_from, r_to) in &batch.spans {
        let (r_start, r_size) = reader.span();
        let from = (*r_from).max(r_start as usize);
        let to = (*r_to).min((r_start + r_size) as usize);
        if from < to {
            batch_min = batch_min.min(from);
            batch_max = batch_max.max(to);
        }
    }
    if batch_min >= batch_max {
        return out;
    }
    let mut writer_shadows: Vec<Arc<Shadow>> = Vec::new();
    let mut writer_map: std::collections::HashMap<usize, usize, std::hash::BuildHasherDefault<AddressHash>> =
        std::collections::HashMap::with_capacity_and_hasher(16, Default::default());
    let mut intern_writer = |shadow: &Arc<Shadow>| -> (usize, usize) {
        let ptr = Arc::as_ptr(shadow) as usize;
        let idx = *writer_map.entry(ptr).or_insert_with(|| {
            let idx = writer_shadows.len();
            writer_shadows.push(shadow.clone());
            idx
        });
        (ptr, idx)
    };
    let mut events: Vec<(WriteEvent<usize>, usize, usize)> = Vec::new();
    let mut has_back = false;
    {
        let line = super::line();
        // 1. Flights currently being landed by the relay worker (chronologically oldest).
        for w in &line.landing {
            let lo = w.from.max(batch_min);
            let hi = w.to.min(batch_max);
            if lo >= hi {
                continue;
            }
            if let Some(shadow) = &w.shadow
                && !w.copy
            {
                let (ptr, idx) = intern_writer(shadow);
                events.push((WriteEvent::Back(ptr, idx), lo, hi));
                has_back = true;
            } else {
                events.push((WriteEvent::Other, lo, hi));
            }
        }
        // 2. Flights still queued in `line.line`, front-to-back (zero nested locks).
        for item in &line.line {
            match item {
                Late::Run(flight) => {
                    for (shadow, ranges) in &flight.back {
                        let mut interned: Option<(usize, usize)> = None;
                        for &(from, to) in ranges {
                            let lo = from.max(batch_min);
                            let hi = to.min(batch_max);
                            if lo < hi {
                                let (ptr, idx) = *interned.get_or_insert_with(|| intern_writer(shadow));
                                events.push((WriteEvent::Back(ptr, idx), lo, hi));
                                has_back = true;
                            }
                        }
                    }
                    for &(from, to) in &flight.back_copy_ranges {
                        let lo = from.max(batch_min);
                        let hi = to.min(batch_max);
                        if lo < hi {
                            events.push((WriteEvent::Other, lo, hi));
                        }
                    }
                    for &(from, to) in &flight.texture_back_ranges {
                        let lo = from.max(batch_min);
                        let hi = to.min(batch_max);
                        if lo < hi {
                            events.push((WriteEvent::Other, lo, hi));
                        }
                    }
                    if let Some(own) = &flight.own {
                        for &(_, from, to) in own.copied_ranges() {
                            let lo = from.max(batch_min);
                            let hi = to.min(batch_max);
                            if lo < hi {
                                events.push((WriteEvent::Other, lo, hi));
                            }
                        }
                    }
                }
                Late::Write(at, _, bytes) if *bytes > 0 => {
                    let lo = (*at).max(batch_min);
                    let hi = at.saturating_add(*bytes).min(batch_max);
                    if lo < hi {
                        events.push((WriteEvent::Other, lo, hi));
                    }
                }
                Late::Write(..) | Late::Signal(..) => {}
            }
        }
    }
    if !has_back {
        return out;
    }
    let latest = resolve_latest_writers(&events);
    if latest.is_empty() {
        return out;
    }
    let latest_min = latest[0].0;
    let latest_max = latest[latest.len() - 1].1;

    // Store compact indices without cloning `Arc<Shadow>` until committing ops/waits.
    let mut candidates: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (span_idx, (reader, r_from, r_to)) in batch.spans.iter().enumerate() {
        let (r_start, r_size) = reader.span();
        let (from, to) = ((*r_from).max(r_start as usize), (*r_to).min((r_start + r_size) as usize));
        if from >= to || to <= latest_min || from >= latest_max {
            continue;
        }
        let reader_id = Arc::as_ptr(reader) as usize;
        for (&writer_idx, lo, hi) in query_latest_writers(&latest, reader_id, from, to) {
            let writer = &writer_shadows[writer_idx];
            let (w_start, w_size) = writer.span();
            let (lo, hi) = (lo.max(w_start as usize), hi.min((w_start + w_size) as usize));
            if lo >= hi {
                continue;
            }
            candidates.push((span_idx, writer_idx, lo, hi));
        }
    }
    if candidates.is_empty() {
        return out;
    }
    // Only scan `runs` for `Step::GpuWrite` on candidate readers that might
    // actually be written in this submission (`!pre_front_ready` or
    // `front_given[span_idx] != 0`), avoiding ~100 deferred() locks/frame.
    let mut reader_ptrs: Vec<usize> = candidates
        .iter()
        .filter(|&&(span_idx, ..)| !batch.pre_front_ready || batch.front_given.get(span_idx).copied().unwrap_or(1) != 0)
        .map(|&(span_idx, ..)| Arc::as_ptr(&batch.spans[span_idx].0) as usize)
        .collect();
    reader_ptrs.sort_unstable();
    reader_ptrs.dedup();
    let mut reader_writes: Vec<(usize, usize, usize)> = Vec::new();
    if !reader_ptrs.is_empty() {
        for list in runs {
            let def = list.deferred();
            if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len())
                && !summary.gpu_writes.iter().any(|k| reader_ptrs.binary_search(k).is_ok())
            {
                continue;
            }
            for step in &def.copies {
                if let Step::GpuWrite(shadow, at, len) = step
                    && *len > 0
                {
                    let ptr = Arc::as_ptr(shadow) as usize;
                    if reader_ptrs.binary_search(&ptr).is_ok() {
                        reader_writes.push((ptr, *at, at.saturating_add(*len)));
                    }
                }
            }
        }
    }
    out.ops.reserve(candidates.len());
    for (span_idx, writer_idx, lo, hi) in candidates {
        let reader = &batch.spans[span_idx].0;
        let writer = &writer_shadows[writer_idx];
        let r_ptr = Arc::as_ptr(reader) as usize;
        let written_now = if reader_writes.is_empty() {
            false
        } else {
            let (check_lo, check_hi) = if reader.carded() {
                let start = reader.span().0 as usize;
                let rel_lo = lo.saturating_sub(start) / PIECE * PIECE;
                let rel_hi = hi.saturating_sub(start).next_multiple_of(PIECE);
                (start.saturating_add(rel_lo), start.saturating_add(rel_hi))
            } else {
                (lo, hi)
            };
            reader_writes
                .iter()
                .any(|&(ptr, a, b)| ptr == r_ptr && a < check_hi && b > check_lo)
        };
        if reader.in_place()
            || writer.in_place()
            || reader.writes_pending_in(lo, hi)
            || written_now
        {
            out.waits.push((writer.clone(), lo, hi));
        } else {
            if !reader.asked_ahead() && writer.asked_ahead() {
                out.extra_ask.push((lo, hi));
            }
            out.ops.push(CrossOp {
                reader: reader.clone(),
                writer: writer.clone(),
                lo,
                hi,
            });
        }
    }
    out.writers = coalesced_writer_ranges(&out.ops);
    if out.extra_ask.len() > 1 {
        out.extra_ask.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(out.extra_ask.len());
        for (lo, hi) in out.extra_ask.drain(..) {
            if let Some(prev) = merged.last_mut()
                && lo <= prev.1
            {
                prev.1 = prev.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        out.extra_ask = merged;
    }
    out
}

/// Whether all conflicting writer flights in `waits` have finished landing
/// (no longer present in either `line.landing` or `line.line`).
pub(super) fn waits_cleared(line: &Line, waits: &[(Arc<Shadow>, usize, usize)]) -> bool {
    for (writer, lo, hi) in waits {
        for w in &line.landing {
            if !w.copy
                && w.from < *hi
                && w.to > *lo
                && w.shadow.as_ref().is_some_and(|s| Arc::ptr_eq(s, writer))
            {
                return false;
            }
        }
        for item in &line.line {
            let Late::Run(flight) = item else {
                continue;
            };
            for (shadow, ranges) in &flight.back {
                if Arc::ptr_eq(shadow, writer) && ranges.iter().any(|&(a, b)| a < *hi && b > *lo) {
                    return false;
                }
            }
        }
    }
    true
}

/// Coalesces `ops` into sorted, disjoint `(writer, lo, hi)` spans per unique
/// `writer` shadow, merging only truly overlapping or directly adjacent spans
/// (`lo <= prev.2`) so `watch::ask_more`, `merge_under_writes`, and post-land
/// writer updates never bridge unrelated megabytes of a large GPU heap.
fn coalesced_writer_ranges(ops: &[CrossOp]) -> Vec<(Arc<Shadow>, usize, usize)> {
    if ops.is_empty() {
        return Vec::new();
    }
    let mut items: Vec<(usize, usize, usize, usize)> = ops
        .iter()
        .enumerate()
        .map(|(idx, op)| (Arc::as_ptr(&op.writer) as usize, op.lo, op.hi, idx))
        .collect();
    items.sort_unstable_by_key(|&(ptr, lo, hi, _)| (ptr, lo, hi));
    let mut out: Vec<(Arc<Shadow>, usize, usize)> = Vec::new();
    let mut last_ptr = 0usize;
    for (ptr, lo, hi, idx) in items {
        if let Some(prev) = out.last_mut()
            && last_ptr == ptr
            && lo <= prev.2
        {
            prev.2 = prev.2.max(hi);
        } else {
            last_ptr = ptr;
            out.push((ops[idx].writer.clone(), lo, hi));
        }
    }
    out
}

/// Resolves conflicts where a still-executing `cross_copy` wrote a non-carded
/// host buffer that this submission's CPU refresh (`batch.spans`) would
/// overwrite on shared L0 memory.
///
/// Whenever the conflicting span is a clean front-of-submission refresh
/// (`batch.pre_front_ready && front_given[idx] == 0`), copies the title bytes
/// into a transient pooled `UPLOAD` buffer (`uploads`) and marks the span in
/// `batch.ahead` so `cross_copy` uploads them in strict GPU queue order with
/// zero CPU/GPU stall. Falls back to returning `Some((is_cross_fence, target))`
/// only if a conflict cannot be staged as a pre-upload.
pub(super) fn stage_noncarded_conflicts(
    host: &Host,
    batch: &mut Batch,
    uploads: &mut Vec<PreUpload>,
) -> Option<(bool, u64)> {
    if batch.spans.is_empty() {
        return None;
    }
    // SAFETY: plain D3D12 fence completion queries.
    let cross_done = cross_fence(&host.device).map(|cf| unsafe { cf.fence.GetCompletedValue() });
    let host_done = unsafe { host.fence.GetCompletedValue() };
    let flights: Vec<(bool, u64, Arc<[(Arc<Shadow>, usize, usize)]>)> = {
        let line = super::line();
        line.line
            .iter()
            .filter_map(|item| match item {
                Late::Run(flight) => {
                    let cross = flight.cross.as_ref()?;
                    if cross.noncarded_dsts.is_empty() {
                        return None;
                    }
                    if cross.fence_val != 0
                        && let Some(cd) = cross_done
                    {
                        if fence_reached(cd, cross.fence_val) {
                            return None;
                        }
                        return Some((true, cross.fence_val, Arc::clone(&cross.noncarded_dsts)));
                    }
                    if fence_reached(host_done, flight.fence) {
                        return None;
                    }
                    Some((false, flight.fence, Arc::clone(&cross.noncarded_dsts)))
                }
                _ => None,
            })
            .collect()
    };
    if flights.is_empty() {
        return None;
    }
    let mut staged_keys: Vec<usize> = Vec::new();
    let mut max_cross: Option<u64> = None;
    let mut max_host: Option<u64> = None;
    for (is_cross, fence, dsts) in flights {
        let mut need_wait = false;
        for (dst, lo, hi) in dsts.iter() {
            let key = Arc::as_ptr(dst) as usize;
            let Some(&idx) = batch.spans_at.get(&key) else {
                continue;
            };
            let (r_from, r_to) = (batch.spans[idx].1, batch.spans[idx].2);
            let ov_lo = r_from.max(*lo);
            let ov_hi = r_to.min(*hi);
            if ov_lo >= ov_hi || dst.nothing_new(ov_lo, ov_hi - ov_lo) {
                continue;
            }
            if staged_keys.contains(&key) {
                continue;
            }
            let (s_start, s_size) = dst.span();
            let (u_from, u_to) = (r_from.max(s_start as usize), r_to.min((s_start + s_size) as usize));
            let len = u_to.saturating_sub(u_from);
            let can_stage = len > 0
                && len <= (1 << 20)
                && !dst.in_place()
                && batch.pre_front_ready
                && batch.front_given.get(idx).copied().unwrap_or(1) == 0
                && batch.front_spans.get(idx).copied() == Some((key, r_from, r_to));
            if can_stage
                && let Some((upload, ptr)) = host.upload_buffer(len as u64)
            {
                crate::host::copy_mapped(ptr, u_from as *const u8, len, false);
                batch.front_spans[idx] = (key, usize::MAX, 0);
                batch.ahead.insert(key, (r_from, r_to));
                uploads.push(PreUpload {
                    dst: dst.clone(),
                    from: u_from,
                    to: u_to,
                    upload,
                });
                staged_keys.push(key);
                STATS[6].fetch_add(1, Ordering::Relaxed);
            } else {
                need_wait = true;
                break;
            }
        }
        if need_wait {
            if is_cross {
                max_cross = Some(max_cross.map_or(fence, |m| m.max(fence)));
            } else {
                max_host = Some(max_host.map_or(fence, |m| m.max(fence)));
            }
        }
    }
    if let Some(hf) = max_host {
        Some((false, hf))
    } else {
        max_cross.map(|cf| (true, cf))
    }
}

/// Prepares lightweight metadata (`fence_val`, [`CrossWork`], [`CrossSlot`])
/// for `ops` and `uploads` on `victory-submit` without touching any D3D12
/// command lists, allowing `victory-send` (`VICTORY_SUBMIT_SPLIT=1`) to record
/// `cross_copy` off the submission critical path via [`record_into`].
pub(super) fn prepare(
    host: &Host,
    ops: &[CrossOp],
    uploads: &[PreUpload],
) -> Option<(u64, CrossWork, CrossSlot)> {
    if ops.is_empty() && uploads.is_empty() {
        return None;
    }
    let mut noncarded_dsts: Vec<(Arc<Shadow>, usize, usize)> = Vec::new();
    for u in uploads {
        if !u.dst.carded() {
            noncarded_dsts.push((u.dst.clone(), u.from, u.to));
        }
    }
    for op in ops {
        if !op.reader.carded() {
            noncarded_dsts.push((op.reader.clone(), op.lo, op.hi));
        }
    }
    let fence_val = if !noncarded_dsts.is_empty()
        && let Some(cf) = cross_fence(&host.device)
    {
        cf.next.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        0
    };
    let recorded = Arc::new(Mutex::new(None));
    let slot = CrossSlot(Arc::clone(&recorded));
    Some((
        fence_val,
        CrossWork {
            recorded,
            fence_val,
            noncarded_dsts: noncarded_dsts.into(),
        },
        slot,
    ))
}

/// Records the standalone `cross_copy` command list for `uploads` and `ops`
/// (to execute strictly after `card_sync` and strictly before `own.list()` and
/// `runs`) and parks its prelude/shadows inside `slot` for recycling when the
/// flight lands. Safe to invoke on `victory-send` (`VICTORY_SUBMIT_SPLIT=1`).
pub(super) fn record_into(
    host: &Host,
    ops: &[CrossOp],
    uploads: Vec<PreUpload>,
    slot: CrossSlot,
) -> Option<ID3D12CommandList> {
    if ops.is_empty() && uploads.is_empty() {
        return None;
    }
    let prelude = CROSS_WORK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop()
        .or_else(|| host.make_prelude());
    let Some(prelude) = prelude else {
        fail(format_args!("no host list for cross-shadow GPU synchronisation"));
    };
    let (allocator, list) = &prelude;
    let mut bytes_copied = 0u64;
    let mut rehashed = 0u64;
    // Resource pointer -> `(resource_ref, current_state)` via index into
    // `uploads` or `ops` so we can transition every touched buffer back to `COMMON`.
    #[derive(Clone, Copy)]
    enum BufRef {
        UploadDst(usize),
        OpReader(usize),
        OpWriter(usize),
    }
    let res_of = |r: BufRef| -> &ID3D12Resource {
        match r {
            BufRef::UploadDst(i) => &uploads[i].dst.buffer,
            BufRef::OpReader(i) => &ops[i].reader.buffer,
            BufRef::OpWriter(i) => &ops[i].writer.buffer,
        }
    };
    // SAFETY: `prelude` came from `CROSS_WORK` (only returned after its GPU
    // fence completed) or was freshly created; every `Shadow` buffer and
    // transient `PreUpload` buffer is live and kept in `Recorded` until this
    // flight's GPU fence completes, starts in `COMMON` (`GENERIC_READ` for
    // uploads), and every offset+length lies inside its buffer.
    let recorded = unsafe {
        (|| -> windows::core::Result<ID3D12CommandList> {
            allocator.Reset()?;
            list.Reset(allocator, None)?;
            let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
            // Flush prior shader UAV writes on the queue before reading them.
            if !ops.is_empty() {
                crate::barstat::rb(list, &[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                            pResource: std::mem::ManuallyDrop::new(None),
                        }),
                    },
                }]);
            }
            let mut state_map: std::collections::HashMap<
                usize,
                (BufRef, D3D12_RESOURCE_STATES),
                std::hash::BuildHasherDefault<AddressHash>,
            > = std::collections::HashMap::with_capacity_and_hasher(
                ops.len() + uploads.len() + 2,
                Default::default(),
            );
            // 1. Pre-uploads replacing CPU refreshes on conflicting non-carded buffers,
            // subtracting any byte ranges that `ops` will overwrite right after so
            // no WAW CopyBufferRegion overlap occurs on the same command list.
            let mut segs: Vec<(usize, usize)> = Vec::new();
            let mut next_segs: Vec<(usize, usize)> = Vec::new();
            for (ui, u) in uploads.iter().enumerate() {
                segs.clear();
                segs.push((u.from, u.to));
                for op in ops {
                    if !Arc::ptr_eq(&op.reader, &u.dst) || op.hi <= u.from || op.lo >= u.to {
                        continue;
                    }
                    next_segs.clear();
                    for &(a, b) in &segs {
                        if b <= op.lo || a >= op.hi {
                            next_segs.push((a, b));
                        } else {
                            if a < op.lo {
                                next_segs.push((a, op.lo));
                            }
                            if op.hi < b {
                                next_segs.push((op.hi, b));
                            }
                        }
                    }
                    std::mem::swap(&mut segs, &mut next_segs);
                    if segs.is_empty() {
                        break;
                    }
                }
                if segs.is_empty() {
                    continue;
                }
                let d_raw = u.dst.buffer.as_raw() as usize;
                match state_map.entry(d_raw) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        let cur = &mut e.get_mut().1;
                        if *cur != D3D12_RESOURCE_STATE_COPY_DEST {
                            crate::barstat::rb(list, &[transition(&u.dst.buffer, *cur, D3D12_RESOURCE_STATE_COPY_DEST)]);
                            *cur = D3D12_RESOURCE_STATE_COPY_DEST;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert((BufRef::UploadDst(ui), D3D12_RESOURCE_STATE_COPY_DEST));
                    }
                }
                for &(a, b) in &segs {
                    let len = (b - a) as u64;
                    list.CopyBufferRegion(
                        &u.dst.buffer,
                        u.dst.offset(a as u64),
                        &u.upload,
                        (a - u.from) as u64,
                        len,
                    );
                    bytes_copied += len;
                }
            }
            // 2. Cross-shadow GPU-to-GPU copies from in-flight writers to readers.
            for (i, op) in ops.iter().enumerate() {
                let w_raw = op.writer.buffer.as_raw() as usize;
                match state_map.entry(w_raw) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        let cur = &mut e.get_mut().1;
                        if *cur != D3D12_RESOURCE_STATE_COPY_SOURCE {
                            crate::barstat::rb(list, &[transition(&op.writer.buffer, *cur, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            *cur = D3D12_RESOURCE_STATE_COPY_SOURCE;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert((BufRef::OpWriter(i), D3D12_RESOURCE_STATE_COPY_SOURCE));
                    }
                }
                let r_raw = op.reader.buffer.as_raw() as usize;
                match state_map.entry(r_raw) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        let cur = &mut e.get_mut().1;
                        if *cur != D3D12_RESOURCE_STATE_COPY_DEST {
                            crate::barstat::rb(list, &[transition(&op.reader.buffer, *cur, D3D12_RESOURCE_STATE_COPY_DEST)]);
                            *cur = D3D12_RESOURCE_STATE_COPY_DEST;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert((BufRef::OpReader(i), D3D12_RESOURCE_STATE_COPY_DEST));
                    }
                }
                let len = (op.hi - op.lo) as u64;
                list.CopyBufferRegion(
                    &op.reader.buffer,
                    op.reader.offset(op.lo as u64),
                    &op.writer.buffer,
                    op.writer.offset(op.lo as u64),
                    len,
                );
                bytes_copied += len;
            }
            // If any carded reader already has `card_before` piece hashes, re-hash
            // its touched 64 KiB pieces so future `card_check` passes do not treat
            // these forwarded bytes as shader writes of a later submission.
            if let Some(shared) = CARD_SHARED.get() {
                let mut to_rehash: Vec<(&Shadow, Vec<(usize, usize)>)> = Vec::new();
                for op in ops {
                    if op.reader.card_before_gpu().is_none() {
                        continue;
                    }
                    let start = op.reader.span().0 as usize;
                    let rel = (op.lo.saturating_sub(start), op.hi.saturating_sub(start));
                    if rel.0 >= rel.1 {
                        continue;
                    }
                    let ptr = std::ptr::from_ref::<Shadow>(&op.reader);
                    match to_rehash.iter_mut().find(|(s, _)| std::ptr::from_ref(*s) == ptr) {
                        Some((_, ranges)) => ranges.push(rel),
                        None => to_rehash.push((&op.reader, vec![rel])),
                    }
                }
                if !to_rehash.is_empty() {
                    let mut to_srv: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(to_rehash.len());
                    for (reader, _) in &to_rehash {
                        let raw = reader.buffer.as_raw() as usize;
                        if let Some((_, cur)) = state_map.get_mut(&raw)
                            && *cur != D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                        {
                            to_srv.push(transition(&reader.buffer, *cur, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE));
                            *cur = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
                        }
                    }
                    if !to_srv.is_empty() {
                        crate::barstat::rb(list, &to_srv);
                    }
                    let differs_gpu = shared.differs_vram.GetGPUVirtualAddress();
                    list.SetComputeRootSignature(&shared.root);
                    list.SetPipelineState(&shared.pso);
                    list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                    for (reader, rel_ranges) in to_rehash {
                        let Some(before_gpu) = reader.card_before_gpu() else {
                            continue;
                        };
                        let size = reader.card_hash_size();
                        let runs = reader.card_piece_runs(&rel_ranges);
                        if runs.is_empty() {
                            continue;
                        }
                        list.SetComputeRootShaderResourceView(1, reader.buffer_gpu());
                        list.SetComputeRootUnorderedAccessView(2, before_gpu);
                        for run in runs {
                            card_pass(list, &run, size as u32, 0, 0);
                        }
                        rehashed += 1;
                    }
                }
            }
            // Return every touched buffer to `COMMON` so downstream lists see the
            // expected initial state regardless of batch boundaries.
            let done: Vec<D3D12_RESOURCE_BARRIER> = state_map
                .values()
                .filter(|(_, cur)| *cur != D3D12_RESOURCE_STATE_COMMON)
                .map(|&(buf, cur)| transition(res_of(buf), cur, D3D12_RESOURCE_STATE_COMMON))
                .collect();
            if !done.is_empty() {
                crate::barstat::rb(list, &done);
            }
            crate::cardmeter::end(list, timed);
            list.Close()?;
            list.cast()
        })()
    };
    let cl = match recorded {
        Ok(cl) => cl,
        Err(e) => fail(format_args!("cross-shadow GPU copy list could not be recorded ({e})")),
    };
    let mut kept_ptrs: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>> =
        std::collections::HashSet::with_capacity_and_hasher(ops.len() + uploads.len() + 2, Default::default());
    let mut kept: Vec<Arc<Shadow>> = Vec::with_capacity(ops.len() + uploads.len() + 2);
    let mut kept_uploads: Vec<ID3D12Resource> = Vec::with_capacity(uploads.len());
    for u in uploads {
        if kept_ptrs.insert(Arc::as_ptr(&u.dst) as usize) {
            kept.push(u.dst);
        }
        kept_uploads.push(u.upload);
    }
    for op in ops {
        if kept_ptrs.insert(Arc::as_ptr(&op.reader) as usize) {
            kept.push(op.reader.clone());
        }
        if kept_ptrs.insert(Arc::as_ptr(&op.writer) as usize) {
            kept.push(op.writer.clone());
        }
    }
    *slot.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Recorded {
        prelude,
        _kept: kept,
        _uploads: kept_uploads,
    });
    STATS[0].fetch_add(ops.len() as u64, Ordering::Relaxed);
    STATS[1].fetch_add(bytes_copied, Ordering::Relaxed);
    STATS[2].fetch_add(1, Ordering::Relaxed);
    STATS[5].fetch_add(rehashed, Ordering::Relaxed);
    Some(cl)
}

/// Immediate prepare + record for the non-split (`publish == false`) path.
pub(super) fn record(
    host: &Host,
    ops: &[CrossOp],
    uploads: Vec<PreUpload>,
) -> Option<(ID3D12CommandList, u64, CrossWork)> {
    let (fence_val, work, slot) = prepare(host, ops, &uploads)?;
    let cl = record_into(host, ops, uploads, slot)?;
    Some((cl, fence_val, work))
}

/// Returns a completed flight's `cross_copy` allocator/list to `CROSS_WORK` and
/// releases its kept shadow references and transient upload buffers.
pub(super) fn give_back(work: CrossWork) {
    if let Some(rec) = work.recorded.lock().unwrap_or_else(|e| e.into_inner()).take() {
        CROSS_WORK.lock().unwrap_or_else(|e| e.into_inner()).push(rec.prelude);
    }
}

pub(super) fn log(frames: f64) {
    let s: [u64; 7] = std::array::from_fn(|i| STATS[i].swap(0, Ordering::Relaxed));
    if s.iter().all(|&n| n == 0) {
        return;
    }
    tracing::info!(
        "cross-shadow GPU syncs per frame (VICTORY_CROSS_SHADOW_SYNC=1): {:.2} ops ({:.1} KB) in {:.2} submissions; \
         {:.2} fallback waits, {:.2} non-carded fence waits, {:.2} pre-uploads, {:.2} reader rehashes",
        s[0] as f64 / frames,
        s[1] as f64 / 1024.0 / frames,
        s[2] as f64 / frames,
        s[3] as f64 / frames,
        s[4] as f64 / frames,
        s[6] as f64 / frames,
        s[5] as f64 / frames,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_writer_clamped_to_reader_span() {
        let events = vec![(WriteEvent::Back(2, "w2"), 100, 300)];
        let got = resolve_reader_overlaps(1, 150, 250, &events);
        assert_eq!(got, vec![("w2", 150, 250)]);
    }

    #[test]
    fn later_reader_write_subtracts_older_writer() {
        let events = vec![
            (WriteEvent::Back(2, "w2"), 100, 300),
            (WriteEvent::Back(1, "r1"), 150, 220),
        ];
        let got = resolve_reader_overlaps(1, 0, 400, &events);
        assert_eq!(got, vec![("w2", 100, 150), ("w2", 220, 300)]);
    }

    #[test]
    fn later_other_writer_replaces_middle_and_adjacent_same_writer_coalesces() {
        let events = vec![
            (WriteEvent::Back(2, "w2"), 100, 200),
            (WriteEvent::Back(2, "w2"), 200, 300),
            (WriteEvent::Back(3, "w3"), 140, 260),
            (WriteEvent::Other, 180, 210),
        ];
        let got = resolve_reader_overlaps(1, 50, 350, &events);
        assert_eq!(
            got,
            vec![
                ("w2", 100, 140),
                ("w3", 140, 180),
                ("w3", 210, 260),
                ("w2", 260, 300),
            ]
        );
    }

    #[test]
    fn same_writer_overlapping_flights_coalesce() {
        let events = vec![
            (WriteEvent::Back(2, "w2"), 100, 200),
            (WriteEvent::Back(2, "w2"), 180, 260),
        ];
        let got = resolve_reader_overlaps(1, 0, 500, &events);
        assert_eq!(got, vec![("w2", 100, 260)]);
    }

    #[test]
    fn older_reader_write_overridden_by_newer_other_writer() {
        let events = vec![
            (WriteEvent::Back(1, "r1"), 100, 300),
            (WriteEvent::Back(2, "w2"), 120, 200),
        ];
        let got = resolve_reader_overlaps(1, 0, 400, &events);
        assert_eq!(got, vec![("w2", 120, 200)]);
    }

    #[test]
    fn reverse_covered_resolver_matches_bytewise_oracle() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_u64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };
        const DOMAIN: usize = 256;
        for _ in 0..100 {
            let n_events = (next_u64() % 40) as usize;
            let mut events = Vec::with_capacity(n_events);
            let mut oracle = [0usize; DOMAIN];
            for _ in 0..n_events {
                let a = (next_u64() % DOMAIN as u64) as usize;
                let b = (a + 1 + (next_u64() % (DOMAIN - a) as u64) as usize).min(DOMAIN);
                let kind = next_u64() % 5;
                if kind == 0 {
                    events.push((WriteEvent::Other, a, b));
                    for slot in &mut oracle[a..b] {
                        *slot = 0;
                    }
                } else {
                    let wid = kind as usize; // 1..=4
                    events.push((WriteEvent::Back(wid, wid), a, b));
                    for slot in &mut oracle[a..b] {
                        *slot = wid;
                    }
                }
            }
            let latest = resolve_latest_writers(&events);
            for reader in 1..=5usize {
                let r_from = (next_u64() % DOMAIN as u64) as usize;
                let r_to = (r_from + (next_u64() % (DOMAIN - r_from + 1) as u64) as usize).min(DOMAIN);
                let got: Vec<(usize, usize, usize)> = query_latest_writers(&latest, reader, r_from, r_to)
                    .map(|(&w, lo, hi)| (w, lo, hi))
                    .collect();
                let clamped_events: Vec<_> = events
                    .iter()
                    .filter_map(|(ev, a, b)| {
                        let lo = (*a).max(r_from);
                        let hi = (*b).min(r_to);
                        (lo < hi).then(|| (ev.clone(), lo, hi))
                    })
                    .collect();
                let latest_clamped = resolve_latest_writers(&clamped_events);
                let got_clamped: Vec<(usize, usize, usize)> = query_latest_writers(&latest_clamped, reader, r_from, r_to)
                    .map(|(&w, lo, hi)| (w, lo, hi))
                    .collect();
                let mut expected: Vec<(usize, usize, usize)> = Vec::new();
                for (pos, &w) in oracle.iter().enumerate().take(r_to).skip(r_from) {
                    if w != 0 && w != reader {
                        if let Some(prev) = expected.last_mut()
                            && prev.0 == w
                            && prev.2 == pos
                        {
                            prev.2 = pos + 1;
                        } else {
                            expected.push((w, pos, pos + 1));
                        }
                    }
                }
                assert_eq!(got, expected);
                assert_eq!(got_clamped, expected);
            }
        }
    }
}
