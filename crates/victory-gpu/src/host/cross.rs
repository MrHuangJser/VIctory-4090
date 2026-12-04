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
//! What is done:
//! 1. **Cross-shadow writer -> reader forwarding (`ops`)**: for every
//!    `(reader, writer, lo, hi)` overlap resolved in chronological flight order
//!    (`line.landing`, then `line.line`), `WriteEvent::Other` non-`Back` writes
//!    (`back_copy_ranges`, `texture_back_ranges`, `card_steps` copies,
//!    `Late::Write`) are preserved and awaited (`other_waits`), concurrent CPU
//!    writes in `[lo, hi)` are merged into `writer` first (`merge_under_writes`
//!    and `card_sync`), and a standalone `cross_copy` command list executes
//!    strictly after `card_sync` and strictly before `own.list()` / title
//!    `runs` / `card_check`, copying `[lo, hi)` directly on the GPU from
//!    `writer.buffer` to `reader.buffer` (`CopyBufferRegion`, zero CPU/GPU
//!    wait). If a carded reader already holds `card_before` piece hashes, its
//!    touched 64 KiB pieces are re-hashed into `before` at the end of
//!    `cross_copy`. Cases that cannot safely GPU-copy (in-place shadows,
//!    overlapping pending/current shader writes on the reader) fall back to
//!    waiting only for the conflicting writer flights to land.
//! 2. **Single-sided (non-carded) live-read protection (`noncarded_reads` &
//!    pooled `PreUpload`)**: under `VICTORY_LATE_WAIT=3`, single-sided buffers
//!    (`card == None`: 1 MiB BAR windows under `VICTORY_WINDOWS_BAR_MB`,
//!    `VICTORY_WC_BAR`, `< 64 KiB` buffers, and title views) share `Shadow::data`
//!    directly with the live GPU `Shadow::buffer`. Recording every flight's
//!    non-carded spans in `Flight::noncarded_reads` lets submission `F2` detect
//!    overlaps with still-executing `F1` (`host_done < F1.fence`) and route all
//!    dirty free-gap slices of clean front-only (Case A) and post-`Step::Copy`
//!    deferred (Case B) read-only shadows through one pooled `UPLOAD` buffer per
//!    submission (`CROSS_UPLOADS`, `MAX_POOLED_UPLOADS = 8`, `<= 4 MiB`),
//!    copied in strict GPU queue order after `F1` finishes with `0.00` fence
//!    waits (`a68x`: `0/204` `popwatch` blips, `0` drops on full 28-switch repro;
//!    `a69g`: `29.28 FPS`, `gpu_wait 1.10 ms`, `28,488 MB` peak commit;
//!    `a69h`/`a69i`: 2/2 consecutive `0`-drop pier QA passes).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

/// One reusable mapped `UPLOAD` buffer recycled via [`CROSS_UPLOADS`] after
/// its flight's GPU fence completes, avoiding per-frame D3D12 resource churn
/// and commit-memory bloat.
pub(super) struct PooledUpload {
    buffer: ID3D12Resource,
    ptr: *mut u8,
    cap: usize,
}

// SAFETY: `ID3D12Resource` is free-threaded COM and `ptr` is its persistent
// mapped upload address, accessed exclusively by the owning submission/pool.
unsafe impl Send for PooledUpload {}

/// One packed transient upload buffer servicing every conflicting non-carded
/// shadow in a single submission, with each dirty slice stored as
/// `(title_va_from, title_va_to, upload_off)`.
pub(super) struct PreUpload {
    pub(super) upload: PooledUpload,
    pub(super) items: Vec<(Arc<Shadow>, Vec<(usize, usize, usize)>)>,
}

// SAFETY: `PooledUpload` and `Arc<Shadow>` are `Send`.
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
    /// Conflicting non-`Back` in-flight writes (`back_copy_ranges`,
    /// `texture_back_ranges`, `card_steps` GPU copies, `Late::Write`, or
    /// non-shadow landing spans) that cannot be GPU-copied via `writer.buffer`
    /// and must finish landing before a reader refreshes their title range.
    pub(super) other_waits: Vec<(usize, usize)>,
}

impl Plan {
    pub(super) fn clear(&mut self) {
        self.ops.clear();
        self.uploads.clear();
        self.writers.clear();
        self.extra_ask.clear();
        self.waits.clear();
        self.other_waits.clear();
    }

    pub(super) fn has_waits(&self) -> bool {
        !self.waits.is_empty() || !self.other_waits.is_empty()
    }

    pub(super) fn has_gpu_work(&self) -> bool {
        !self.ops.is_empty() || !self.uploads.is_empty()
    }
}

struct Recorded {
    prelude: Prelude,
    _kept: Vec<Arc<Shadow>>,
    uploads: Vec<PooledUpload>,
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
}

// SAFETY: `Arc<Mutex<Option<Recorded>>>` is `Send`; D3D12 COM resources inside
// `Recorded` are recycled only after the flight's GPU fence completes.
unsafe impl Send for CrossWork {}

static CROSS_WORK: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());
static CROSS_UPLOADS: Mutex<Vec<PooledUpload>> = Mutex::new(Vec::new());

const MAX_POOLED_UPLOADS: usize = 8;

fn take_pooled_upload(host: &Host, need: usize) -> Option<PooledUpload> {
    {
        let mut pool = CROSS_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        let mut best: Option<(usize, usize)> = None;
        for (i, u) in pool.iter().enumerate() {
            if u.cap >= need && u.cap <= need.saturating_mul(4).max(256 << 10)
                && best.is_none_or(|(_, cap)| u.cap < cap)
            {
                best = Some((i, u.cap));
            }
        }
        if let Some((idx, _)) = best {
            return Some(pool.swap_remove(idx));
        }
    }
    let cap = need.next_power_of_two().max(64 << 10);
    let (buffer, ptr) = host.upload_buffer(cap as u64)?;
    Some(PooledUpload { buffer, ptr, cap })
}

fn return_pooled_uploads(uploads: Vec<PooledUpload>) {
    if uploads.is_empty() {
        return;
    }
    let mut pool = CROSS_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
    for u in uploads {
        if pool.len() < MAX_POOLED_UPLOADS && u.cap <= (4 << 20) {
            pool.push(u);
        }
    }
}

/// Since the last frame-rate line:
/// `[0]` GPU copy ops, `[1]` bytes copied, `[2]` submissions with cross_copy,
/// `[3]` fallback waits, `[4]` non-carded fence waits, `[5]` carded reader rehashes,
/// `[6]` non-carded GPU pre-uploads avoiding CPU fence waits,
/// `[7]` non-`Back` (`WriteEvent::Other`) overlap waits.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

pub(super) fn note_fallback_wait() {
    STATS[3].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn note_other_wait() {
    STATS[7].fetch_add(1, Ordering::Relaxed);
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
/// `(lo, hi, writer_id, payload)` segments describing the latest writer at
/// every title address: `Some(payload)` (`writer_id != 0`) for a `Back`
/// shadow write, or `None` (`writer_id == 0`) for an `Other` write that cannot
/// be GPU-copied and therefore requires a landing wait if read. Walks `events`
/// newest-to-oldest maintaining a sorted disjoint `covered` set so repeated
/// whole-heap flights and hundreds of older 4-byte `Late::Write`s covered by a
/// newer flight are skipped in O(log K) without fragmenting active intervals.
fn resolve_latest_writers<T: Clone>(
    events: &[(WriteEvent<T>, usize, usize)],
) -> Vec<(usize, usize, usize, Option<T>)> {
    if events.is_empty() {
        return Vec::new();
    }
    let mut covered: Vec<(usize, usize)> = Vec::new();
    let mut out: Vec<(usize, usize, usize, Option<T>)> = Vec::new();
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
            if cursor < c_lo {
                match event {
                    WriteEvent::Back(wid, payload) => out.push((cursor, c_lo, *wid, Some(payload.clone()))),
                    WriteEvent::Other => out.push((cursor, c_lo, 0, None)),
                }
            }
            cursor = cursor.max(c_hi);
            end_idx += 1;
        }
        if cursor < hi {
            match event {
                WriteEvent::Back(wid, payload) => out.push((cursor, hi, *wid, Some(payload.clone()))),
                WriteEvent::Other => out.push((cursor, hi, 0, None)),
            }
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
    let mut coalesced: Vec<(usize, usize, usize, Option<T>)> = Vec::with_capacity(out.len());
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
/// overlapping `[from, to)` written by any shadow other than `reader_id`
/// (`Some(&payload)`) or by a non-`Back` event (`None`).
fn query_latest_writers<T>(
    latest: &[(usize, usize, usize, Option<T>)],
    reader_id: usize,
    from: usize,
    to: usize,
) -> impl Iterator<Item = (Option<&T>, usize, usize)> {
    let start = latest.partition_point(|s| s.1 <= from);
    latest[start..]
        .iter()
        .take_while(move |s| s.0 < to)
        .filter_map(move |(a, b, wid, payload)| {
            if *wid != 0 && *wid == reader_id {
                return None;
            }
            let lo = from.max(*a);
            let hi = to.min(*b);
            (lo < hi).then_some((payload.as_ref(), lo, hi))
        })
}

/// Resolves which latest chronological `Back` writer(s) cover `[r_from, r_to)`
/// of `reader_id` (excluding `Other` waits). Used directly by unit tests.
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
        .filter_map(|(p, lo, hi)| p.map(|v| (v.clone(), lo, hi)))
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
    if events.is_empty() {
        return out;
    }
    let _ = has_back;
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
        for (writer_opt, lo, hi) in query_latest_writers(&latest, reader_id, from, to) {
            let Some(&writer_idx) = writer_opt else {
                out.other_waits.push((lo, hi));
                continue;
            };
            let writer = &writer_shadows[writer_idx];
            let (w_start, w_size) = writer.span();
            let (lo, hi) = (lo.max(w_start as usize), hi.min((w_start + w_size) as usize));
            if lo >= hi {
                continue;
            }
            candidates.push((span_idx, writer_idx, lo, hi));
        }
    }
    if out.other_waits.len() > 1 {
        out.other_waits.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(out.other_waits.len());
        for (lo, hi) in out.other_waits.drain(..) {
            if let Some(prev) = merged.last_mut()
                && lo <= prev.1
            {
                prev.1 = prev.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        out.other_waits = merged;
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

/// Whether all conflicting writer flights in `waits` and `other_waits` have
/// finished landing (no longer present in either `line.landing` or `line.line`).
pub(super) fn waits_cleared(
    line: &Line,
    waits: &[(Arc<Shadow>, usize, usize)],
    other_waits: &[(usize, usize)],
) -> bool {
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
    for &(lo, hi) in other_waits {
        for w in &line.landing {
            if (w.shadow.is_none() || w.copy) && w.from < hi && w.to > lo {
                return false;
            }
        }
        for item in &line.line {
            match item {
                Late::Run(flight) => {
                    if flight.back_copy_ranges.iter().any(|&(a, b)| a < hi && b > lo)
                        || flight.texture_back_ranges.iter().any(|&(a, b)| a < hi && b > lo)
                        || flight
                            .own
                            .as_ref()
                            .is_some_and(|own| own.copied_ranges().iter().any(|&(_, a, b)| a < hi && b > lo))
                    {
                        return false;
                    }
                }
                Late::Write(at, _, bytes) if *bytes > 0 => {
                    if *at < hi && at.saturating_add(*bytes) > lo {
                        return false;
                    }
                }
                Late::Write(..) | Late::Signal(..) => {}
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

/// Collects every non-carded, non-in-place [`Shadow`] span read or written on
/// the GPU by a submission as `(shadow_ptr_key, lo, hi)` with zero `Arc` clones
/// and zero hash-map allocations (`batch.spans` is already deduplicated per
/// shadow). All referenced `Shadow`s remain alive via `Flight::lists`,
/// `Flight::back`, and `Flight::cross` until after `flight.fence` completes.
pub(super) fn collect_noncarded_reads(
    batch: &Batch,
    declared: &[Declared],
    picked_written: &[(Arc<Shadow>, usize, usize)],
    ops: &[CrossOp],
    uploads: &[PreUpload],
) -> Arc<[(usize, usize, usize)]> {
    if !on() {
        return Arc::from([]);
    }
    let mut out: Vec<(usize, usize, usize)> = Vec::with_capacity(batch.spans.len() / 2 + 8);
    for (shadow, from, to) in &batch.spans {
        if shadow.carded() || shadow.in_place() {
            continue;
        }
        let (start, size) = shadow.span();
        let lo = (*from).max(start as usize);
        let hi = (*to).min((start + size) as usize);
        if lo < hi {
            out.push((Arc::as_ptr(shadow) as usize, lo, hi));
        }
    }
    let mut add_extra = |shadow: &Arc<Shadow>, from: usize, to: usize| {
        if shadow.carded() || shadow.in_place() {
            return;
        }
        let (start, size) = shadow.span();
        let lo = from.max(start as usize);
        let hi = to.min((start + size) as usize);
        if lo >= hi {
            return;
        }
        let key = Arc::as_ptr(shadow) as usize;
        if let Some(entry) = out.iter_mut().find(|e| e.0 == key) {
            entry.1 = entry.1.min(lo);
            entry.2 = entry.2.max(hi);
        } else {
            out.push((key, lo, hi));
        }
    };
    for (shadow, ranges) in declared {
        for &(from, to) in ranges {
            add_extra(shadow, from, to);
        }
    }
    for &(ref shadow, at, len) in picked_written {
        add_extra(shadow, at, at.saturating_add(len));
    }
    for op in ops {
        add_extra(&op.reader, op.lo, op.hi);
        add_extra(&op.writer, op.lo, op.hi);
    }
    for u in uploads {
        for (dst, runs) in &u.items {
            for &(from, to, _) in runs {
                add_extra(dst, from, to);
            }
        }
    }
    out.into()
}

/// Resolves conflicts where a still-executing flight read or wrote a
/// single-sided (non-carded) host buffer (`shared_buffer`, `GPU_UPLOAD` BAR
/// window, `WC_BAR`, `<64 KiB` buffer, or `title view`) and has not yet
/// completed on the GPU (`host_done < flight.fence`), so a CPU refresh in this
/// submission would overwrite shared memory while the earlier flight's shaders
/// or `cross_copy` are still reading it.
///
/// Whenever the conflicting span is a clean front-of-submission refresh with no
/// pending shader writes on `dst`, copies the title bytes into a transient
/// pooled `UPLOAD` buffer (`uploads`) and marks the span in `batch.ahead` so
/// `cross_copy` uploads them in strict GPU queue order after `F1` finishes
/// (zero CPU/GPU stall). Falls back to returning `Some(max_host_fence)` only if
/// a conflict cannot be staged as a pre-upload.
pub(super) fn stage_noncarded_conflicts(
    host: &Host,
    batch: &mut Batch,
    writers: &[(Arc<Shadow>, usize, usize)],
    uploads: &mut Vec<PreUpload>,
) -> Option<u64> {
    if batch.spans.is_empty() && writers.is_empty() {
        return None;
    }
    // SAFETY: plain D3D12 fence completion query.
    let host_done = unsafe { host.fence.GetCompletedValue() };
    let (landing_ranges, flights): (Vec<(usize, usize)>, Vec<(u64, Arc<[(usize, usize, usize)]>)>) = {
        let line = super::line();
        let landing_ranges: Vec<(usize, usize)> = line.landing.iter().map(|w| (w.from, w.to)).collect();
        let flights = line
            .line
            .iter()
            .filter_map(|item| match item {
                Late::Run(flight) => {
                    if flight.noncarded_reads.is_empty() || fence_reached(host_done, flight.fence) {
                        return None;
                    }
                    Some((flight.fence, Arc::clone(&flight.noncarded_reads)))
                }
                _ => None,
            })
            .collect();
        (landing_ranges, flights)
    };
    if flights.is_empty() {
        return None;
    }
    if batch.ahead_snap.is_empty() && crate::watch::is_kept() {
        crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
    }
    const PAGE_MASK: usize = 4095;
    const MAX_SUBMISSION_UPLOAD_BYTES: usize = 8 << 20;
    let mut max_host: Option<u64> = None;

    // 1. Merge all active flights' `noncarded_reads` once per `batch.spans`
    // index (and check post-land `writers`), turning O(flights * reads) inner
    // work into at most one check per unique non-carded shadow in `batch.spans`.
    thread_local! {
        static SPAN_SLOT_TLS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
        static MERGED_TLS: std::cell::RefCell<Vec<(usize, u64, usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut span_slot = SPAN_SLOT_TLS.with_borrow_mut(std::mem::take);
    span_slot.clear();
    span_slot.resize(batch.spans.len(), u32::MAX);
    // `(span_idx, max_fence, union_lo, union_hi)`
    let mut merged = MERGED_TLS.with_borrow_mut(std::mem::take);
    merged.clear();
    let has_writers = !writers.is_empty();
    for (fence, reads) in flights {
        for &(key, lo, hi) in reads.iter() {
            if has_writers {
                for (w, w_lo, w_hi) in writers {
                    if Arc::as_ptr(w) as usize == key && !w.writes_pending_in(*w_lo, *w_hi) {
                        let (s_start, s_size) = w.span();
                        let (s_lo, s_hi) = (s_start as usize, (s_start + s_size) as usize);
                        let f_lo = (lo & !PAGE_MASK).max(s_lo);
                        let f_hi = (hi.saturating_add(PAGE_MASK) & !PAGE_MASK).min(s_hi);
                        let ov_lo = (w_lo & !PAGE_MASK).max(f_lo);
                        let ov_hi = (w_hi.saturating_add(PAGE_MASK) & !PAGE_MASK).min(f_hi);
                        if ov_lo < ov_hi {
                            let landing_touches =
                                !landing_ranges.is_empty() && landing_ranges.iter().any(|&(a, b)| a < ov_hi && b > ov_lo);
                            if landing_touches || !w.nothing_new_with(&batch.ahead_snap, ov_lo, ov_hi - ov_lo) {
                                max_host = Some(max_host.map_or(fence, |m| m.max(fence)));
                            }
                        }
                    }
                }
            }
            let Some(&idx) = batch.spans_at.get(&key) else {
                continue;
            };
            let slot = span_slot[idx];
            if slot == u32::MAX {
                span_slot[idx] = merged.len() as u32;
                merged.push((idx, fence, lo, hi));
            } else {
                let entry = &mut merged[slot as usize];
                entry.1 = entry.1.max(fence);
                entry.2 = entry.2.min(lo);
                entry.3 = entry.3.max(hi);
            }
        }
    }
    SPAN_SLOT_TLS.with_borrow_mut(|s| *s = span_slot);
    if merged.is_empty() {
        MERGED_TLS.with_borrow_mut(|m| *m = merged);
        return max_host;
    }

    // Lazily compute 64 KiB physical aliases of `front_title_writes` at most
    // once per submission, only if a conflicting shadow actually needs it.
    let mut alias_writes: Option<Vec<(usize, usize)>> = None;
    let has_title_writes = !batch.front_title_writes.is_empty();

    // 2. Classify each conflicting shadow quickly on this thread; run the
    // read-only `dirty_free_runs` probes in parallel across `shadow::wide_each_scoped`
    // when multiple shadows need inspection (`>= 4`), then pack into a single
    // pooled `UPLOAD` buffer for the entire submission.
    struct DirtyJob {
        idx: usize,
        key: usize,
        r_from: usize,
        r_to: usize,
        u_from: usize,
        u_to: usize,
        fence: u64,
        only_front: bool,
        is_case_a: bool,
    }
    struct DirtySlots(Vec<std::cell::UnsafeCell<Option<crate::shadow::DirtyRuns>>>);
    // SAFETY: each worker writes exclusively to its own index `i`.
    unsafe impl Sync for DirtySlots {}
    impl DirtySlots {
        unsafe fn write(&self, index: usize, value: crate::shadow::DirtyRuns) {
            // SAFETY: caller guarantees exclusive access to `index`.
            unsafe { *self.0[index].get() = Some(value) };
        }
    }
    let mut dirty_jobs: Vec<DirtyJob> = Vec::new();
    for &(idx, fence, f_lo_raw, f_hi_raw) in &merged {
        let (dst, r_from, r_to) = (&batch.spans[idx].0, batch.spans[idx].1, batch.spans[idx].2);
        let key = Arc::as_ptr(dst) as usize;
        let (s_start, s_size) = dst.span();
        let (s_lo, s_hi) = (s_start as usize, (s_start + s_size) as usize);
        let f_lo = (f_lo_raw & !PAGE_MASK).max(s_lo);
        let f_hi = (f_hi_raw.saturating_add(PAGE_MASK) & !PAGE_MASK).min(s_hi);
        let ov_lo = (r_from & !PAGE_MASK).max(f_lo);
        let ov_hi = (r_to.saturating_add(PAGE_MASK) & !PAGE_MASK).min(f_hi);
        if ov_lo >= ov_hi {
            continue;
        }
        let has_gpu_write = batch.pre_front_written.contains_key(&key);
        let has_post = batch.front_post_refresh.get(idx).copied().unwrap_or(true);
        let span_matches = batch.front_spans.get(idx).copied() == Some((key, r_from, r_to));
        let landing_touches =
            !landing_ranges.is_empty() && landing_ranges.iter().any(|&(a, b)| a < ov_hi && b > ov_lo);
        // Ultra-fast skip before touching `alias_writes`: when no `Step::Copy`
        // exists in this submission (`!has_title_writes`), a clean front-only
        // read-only shadow with no landing overlap needs zero further checks.
        if !has_title_writes
            && !has_gpu_write
            && !landing_touches
            && batch.pre_front_ready
            && !batch.front_has_run
            && !has_post
            && span_matches
            && dst.nothing_new_with(&batch.ahead_snap, ov_lo, ov_hi - ov_lo)
        {
            continue;
        }
        let title_hit = has_title_writes
            && batch.front_title_writes.iter().any(|&(a, b)| a < r_to && b > r_from);
        let alias_hit = if has_title_writes {
            let aliases = alias_writes.get_or_insert_with(|| {
                const BLOCK: usize = 64 << 10;
                crate::inplace::shown_elsewhere_in(
                    batch.front_title_writes.iter().map(|&(a, b)| (a / BLOCK * BLOCK, b)),
                )
                .into_iter()
                .flat_map(|(_, others)| others)
                .map(|other| (other, other.saturating_add(BLOCK)))
                .collect()
            });
            !aliases.is_empty() && aliases.iter().any(|&(a, b)| a < r_to && b > r_from)
        } else {
            false
        };
        let only_front = batch.pre_front_ready && !batch.front_has_run && !has_post && span_matches && !alias_hit;
        let (u_from, u_to) = (r_from.max(s_lo), r_to.min(s_hi));

        // Case A: clean front-only read-only shadow (no `Step::GpuWrite` in this
        // submission). Safe even when `landing_touches` is true: any `Other`
        // landing write was already awaited via `other_waits`, any `Back` write
        // on another shadow is copied on GPU by `cross_plan.ops`, and clearing
        // `front_spans` + inserting `ahead` stops `refresh_front` from racing
        // `F1` if `relay_land` finishes before `refresh_front`.
        if only_front && !has_gpu_write && !dst.in_place() && u_from < u_to {
            if !landing_touches && dst.nothing_new_with(&batch.ahead_snap, ov_lo, ov_hi - ov_lo) {
                continue;
            }
            dirty_jobs.push(DirtyJob {
                idx,
                key,
                r_from,
                r_to,
                u_from,
                u_to,
                fence,
                only_front: true,
                is_case_a: true,
            });
            continue;
        }

        // Case B: read-only shadow with a post-`Step::Copy`/`Placed` refresh in
        // `run_deferred` (`!has_gpu_write && !front_has_run`). Defer its refresh
        // out of `refresh_front` and `run_deferred` so `Step::Copy` updates
        // title memory first and `stage_deferred_preuploads` uploads the final
        // dirty slices on the GPU after `F1` finishes.
        if !has_gpu_write && !batch.front_has_run && !dst.in_place() && u_from < u_to {
            if batch.pre_front_ready && idx < batch.front_spans.len() {
                batch.front_spans[idx] = (key, usize::MAX, 0);
            }
            batch.deferred_preupload.insert(key, (dst.clone(), u_from, u_to, fence));
            continue;
        }

        // Case C: shadow is also written by shaders in this submission (`has_gpu_write`,
        // so `take_snapshots` may read `dst.data`) or submission has `Step::Run`.
        // Skip only when zero CPU bytes would be copied; otherwise wait on `fence`.
        if !landing_touches
            && batch.pre_front_ready
            && !batch.front_has_run
            && !title_hit
            && !alias_hit
            && !dst.in_place()
            && u_from < u_to
        {
            if dst.nothing_new_with(&batch.ahead_snap, ov_lo, ov_hi - ov_lo) {
                continue;
            }
            dirty_jobs.push(DirtyJob {
                idx,
                key,
                r_from,
                r_to,
                u_from,
                u_to,
                fence,
                only_front,
                is_case_a: false,
            });
            continue;
        }
        max_host = Some(max_host.map_or(fence, |m| m.max(fence)));
    }
    MERGED_TLS.with_borrow_mut(|m| *m = merged);

    struct Staged {
        idx: usize,
        key: usize,
        r_from: usize,
        r_to: usize,
        fence: u64,
        dst: Arc<Shadow>,
        dirty: crate::shadow::DirtyRuns,
    }
    let mut to_stage: Vec<Staged> = Vec::new();
    let mut total_upload_bytes = 0usize;
    if !dirty_jobs.is_empty() {
        let slots = DirtySlots((0..dirty_jobs.len()).map(|_| std::cell::UnsafeCell::new(None)).collect());
        let all_spans = &batch.spans;
        let ahead_snap = &batch.ahead_snap;
        let jobs_ref = &dirty_jobs;
        let probe = |lo: usize, hi: usize| {
            for i in lo..hi {
                let job = &jobs_ref[i];
                let dirty = all_spans[job.idx].0.dirty_free_runs(ahead_snap, job.u_from, job.u_to - job.u_from);
                // SAFETY: each index `i` is written exclusively by this worker.
                unsafe { slots.write(i, dirty) };
            }
        };
        if dirty_jobs.len() >= 4 {
            crate::shadow::wide_each_scoped(dirty_jobs.len(), 2, &probe);
        } else {
            probe(0, dirty_jobs.len());
        }
        for (job, cell) in dirty_jobs.into_iter().zip(slots.0) {
            let Some(dirty) = cell.into_inner() else {
                continue;
            };
            if job.is_case_a {
                if dirty.runs.is_empty() {
                    batch.front_spans[job.idx] = (job.key, usize::MAX, 0);
                    batch.ahead.insert(job.key, (job.r_from, job.r_to));
                    continue;
                }
                if total_upload_bytes.saturating_add(dirty.bytes) <= MAX_SUBMISSION_UPLOAD_BYTES {
                    total_upload_bytes += dirty.bytes;
                    to_stage.push(Staged {
                        idx: job.idx,
                        key: job.key,
                        r_from: job.r_from,
                        r_to: job.r_to,
                        fence: job.fence,
                        dst: batch.spans[job.idx].0.clone(),
                        dirty,
                    });
                } else {
                    max_host = Some(max_host.map_or(job.fence, |m| m.max(job.fence)));
                }
            } else if dirty.runs.is_empty() {
                if job.only_front {
                    batch.front_spans[job.idx] = (job.key, usize::MAX, 0);
                    batch.ahead.insert(job.key, (job.r_from, job.r_to));
                }
            } else {
                max_host = Some(max_host.map_or(job.fence, |m| m.max(job.fence)));
            }
        }
    }

    if !to_stage.is_empty() {
        if let Some(upload) = take_pooled_upload(host, total_upload_bytes) {
            let mut items: Vec<(Arc<Shadow>, Vec<(usize, usize, usize)>)> = Vec::with_capacity(to_stage.len());
            let mut copies: Vec<(usize, usize, usize)> = Vec::new();
            let mut off = 0usize;
            for s in to_stage {
                let mut runs = Vec::with_capacity(s.dirty.runs.len());
                for &(a, b) in &s.dirty.runs {
                    let len = b - a;
                    copies.push((a, off, len));
                    runs.push((a, b, off));
                    off += len;
                }
                s.dst.commit_dirty_runs(&s.dirty);
                batch.front_spans[s.idx] = (s.key, usize::MAX, 0);
                batch.ahead.insert(s.key, (s.r_from, s.r_to));
                items.push((s.dst, runs));
            }
            let base_ptr = upload.ptr as usize;
            if total_upload_bytes >= (64 << 10) && copies.len() >= 2 {
                let copies_ref = &copies;
                crate::shadow::wide_each_scoped(copies_ref.len(), 4, &|lo, hi| {
                    for &(a, dst_off, len) in &copies_ref[lo..hi] {
                        // SAFETY: disjoint non-overlapping slices inside `upload.ptr`.
                        let dst_ptr = unsafe { (base_ptr as *mut u8).add(dst_off) };
                        crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                    }
                });
            } else {
                for &(a, dst_off, len) in &copies {
                    // SAFETY: `upload.ptr` spans `upload.cap >= total_upload_bytes`,
                    // and `dst_off + len <= total_upload_bytes`.
                    let dst_ptr = unsafe { (base_ptr as *mut u8).add(dst_off) };
                    crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                }
            }
            STATS[6].fetch_add(items.len() as u64, Ordering::Relaxed);
            uploads.push(PreUpload { upload, items });
        } else {
            for s in to_stage {
                max_host = Some(max_host.map_or(s.fence, |m| m.max(s.fence)));
            }
        }
    }
    max_host
}

/// Stages non-carded shadows deferred out of `run_deferred` (Case B in
/// [`stage_noncarded_conflicts`]) right after all `Step::Copy` / `Step::Placed`
/// steps have updated title memory, packing their final dirty slices into a
/// single pooled GPU-ordered `PreUpload`. Falls back to returning
/// `Some((max_fence, fallback_ranges))` only if the upload cap or allocation fails.
pub(super) fn stage_deferred_preuploads(
    host: &Host,
    batch: &mut Batch,
    uploads: &mut Vec<PreUpload>,
) -> Option<(u64, Vec<(Arc<Shadow>, usize, usize)>)> {
    if batch.deferred_preupload.is_empty() {
        return None;
    }
    if batch.ahead_snap.is_empty() && crate::watch::is_kept() {
        crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
    }
    const MAX_DEFERRED_UPLOAD_BYTES: usize = 8 << 20;
    struct DeferredStaged {
        dst: Arc<Shadow>,
        from: usize,
        to: usize,
        fence: u64,
        dirty: crate::shadow::DirtyRuns,
    }
    let mut to_stage: Vec<DeferredStaged> = Vec::new();
    let mut fallback: Vec<(Arc<Shadow>, usize, usize)> = Vec::new();
    let mut max_fence = 0u64;
    let mut total_bytes = 0usize;
    for (_, (dst, from, to, fence)) in batch.deferred_preupload.drain() {
        let (s_start, s_size) = dst.span();
        let u_from = from.max(s_start as usize);
        let u_to = to.min((s_start + s_size) as usize);
        if u_from >= u_to {
            continue;
        }
        let dirty = dst.dirty_free_runs(&batch.ahead_snap, u_from, u_to - u_from);
        if dirty.runs.is_empty() {
            continue;
        }
        if total_bytes.saturating_add(dirty.bytes) <= MAX_DEFERRED_UPLOAD_BYTES {
            total_bytes += dirty.bytes;
            to_stage.push(DeferredStaged {
                dst,
                from: u_from,
                to: u_to,
                fence,
                dirty,
            });
        } else {
            max_fence = max_fence.max(fence);
            fallback.push((dst, u_from, u_to));
        }
    }
    if !to_stage.is_empty() {
        if let Some(upload) = take_pooled_upload(host, total_bytes) {
            let mut items: Vec<(Arc<Shadow>, Vec<(usize, usize, usize)>)> = Vec::with_capacity(to_stage.len());
            let mut off = 0usize;
            for s in to_stage {
                let mut runs = Vec::with_capacity(s.dirty.runs.len());
                for &(a, b) in &s.dirty.runs {
                    let len = b - a;
                    // SAFETY: `upload.ptr` spans `upload.cap >= total_bytes`,
                    // and `off + len <= total_bytes`.
                    let dst_ptr = unsafe { upload.ptr.add(off) };
                    crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                    runs.push((a, b, off));
                    off += len;
                }
                s.dst.commit_dirty_runs(&s.dirty);
                items.push((s.dst, runs));
            }
            STATS[6].fetch_add(items.len() as u64, Ordering::Relaxed);
            uploads.push(PreUpload { upload, items });
        } else {
            for s in to_stage {
                max_fence = max_fence.max(s.fence);
                fallback.push((s.dst, s.from, s.to));
            }
        }
    }
    (!fallback.is_empty()).then_some((max_fence, fallback))
}

/// Prepares lightweight metadata ([`CrossWork`], [`CrossSlot`]) for `ops` and
/// `uploads` on `victory-submit` without touching any D3D12 command lists,
/// allowing `victory-send` (`VICTORY_SUBMIT_SPLIT=1`) to record `cross_copy`
/// off the submission critical path via [`record_into`].
pub(super) fn prepare(
    ops: &[CrossOp],
    uploads: &[PreUpload],
) -> Option<(CrossWork, CrossSlot)> {
    if ops.is_empty() && uploads.is_empty() {
        return None;
    }
    let recorded = Arc::new(Mutex::new(None));
    let slot = CrossSlot(Arc::clone(&recorded));
    Some((CrossWork { recorded }, slot))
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
        UploadDst(usize, usize),
        OpReader(usize),
        OpWriter(usize),
    }
    let res_of = |r: BufRef| -> &ID3D12Resource {
        match r {
            BufRef::UploadDst(ui, ii) => &uploads[ui].items[ii].0.buffer,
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
            // batching all initial `COMMON -> COPY_DEST` transitions into one barrier
            // call and subtracting any byte ranges `ops` will overwrite right after.
            let mut init_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();
            for (ui, u) in uploads.iter().enumerate() {
                for (ii, (dst, _)) in u.items.iter().enumerate() {
                    let d_raw = dst.buffer.as_raw() as usize;
                    if let std::collections::hash_map::Entry::Vacant(e) = state_map.entry(d_raw) {
                        init_barriers.push(transition(&dst.buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST));
                        e.insert((BufRef::UploadDst(ui, ii), D3D12_RESOURCE_STATE_COPY_DEST));
                    }
                }
            }
            if !init_barriers.is_empty() {
                crate::barstat::rb(list, &init_barriers);
            }
            let mut segs: Vec<(usize, usize)> = Vec::new();
            let mut next_segs: Vec<(usize, usize)> = Vec::new();
            for u in uploads.iter() {
                for (dst, runs) in &u.items {
                    for &(run_from, run_to, src_off) in runs {
                        if run_to <= run_from {
                            continue;
                        }
                        segs.clear();
                        segs.push((run_from, run_to));
                        for op in ops {
                            if !Arc::ptr_eq(&op.reader, dst) || op.hi <= run_from || op.lo >= run_to {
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
                        for &(a, b) in &segs {
                            let len = (b - a) as u64;
                            list.CopyBufferRegion(
                                &dst.buffer,
                                dst.offset(a as u64),
                                &u.upload.buffer,
                                (src_off + (a - run_from)) as u64,
                                len,
                            );
                            bytes_copied += len;
                        }
                    }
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
                        crate::barstat::rb(list, &[transition(&op.reader.buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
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
    let mut kept_uploads: Vec<PooledUpload> = Vec::with_capacity(uploads.len());
    for u in uploads {
        for (dst, _) in u.items {
            if kept_ptrs.insert(Arc::as_ptr(&dst) as usize) {
                kept.push(dst);
            }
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
        uploads: kept_uploads,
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
) -> Option<(ID3D12CommandList, CrossWork)> {
    let (work, slot) = prepare(ops, &uploads)?;
    let cl = record_into(host, ops, uploads, slot)?;
    Some((cl, work))
}

/// Returns a completed flight's `cross_copy` allocator/list to `CROSS_WORK` and
/// releases its kept shadow references and transient upload buffers.
pub(super) fn give_back(work: CrossWork) {
    if let Some(rec) = work.recorded.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return_pooled_uploads(rec.uploads);
        CROSS_WORK.lock().unwrap_or_else(|e| e.into_inner()).push(rec.prelude);
    }
}

pub(super) fn log(frames: f64) {
    let s: [u64; 8] = std::array::from_fn(|i| STATS[i].swap(0, Ordering::Relaxed));
    if s.iter().all(|&n| n == 0) {
        return;
    }
    tracing::info!(
        "cross-shadow GPU syncs per frame (VICTORY_CROSS_SHADOW_SYNC=1): {:.2} ops ({:.1} KB) in {:.2} submissions; \
         {:.2} fallback waits ({:.2} other), {:.2} non-carded fence waits, {:.2} pre-uploads, {:.2} reader rehashes",
        s[0] as f64 / frames,
        s[1] as f64 / 1024.0 / frames,
        s[2] as f64 / frames,
        s[3] as f64 / frames,
        s[7] as f64 / frames,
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
                    .filter_map(|(w, lo, hi)| w.map(|&v| (v, lo, hi)))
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
                    .filter_map(|(w, lo, hi)| w.map(|&v| (v, lo, hi)))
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
