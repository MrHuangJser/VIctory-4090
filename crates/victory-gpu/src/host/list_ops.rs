//! `HostList` recording, barrier-transition, prelude-building, indirect/batch
//! finalisation, and submission-close operations extracted from `host.rs`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::*;

/// Compact operation tags for [`OpRing`] (zero-alloc cold `Close()` crash trail).
pub(crate) const OP_COPY_TEX_REG: u8 = 1;
pub(crate) const OP_COPY_RES: u8 = 2;
pub(crate) const OP_COPY_BUF: u8 = 3;
pub(crate) const OP_BARRIER: u8 = 4;
pub(crate) const OP_RB: u8 = 5;
pub(crate) const OP_CLEAR_RTV: u8 = 6;
pub(crate) const OP_CLEAR_DSV: u8 = 7;
pub(crate) const OP_CLEAR_UAV: u8 = 8;
pub(crate) const OP_COPY_TWIN_TEX: u8 = 9;

/// Lock-free 16-entry ring buffer of the most recent D3D12 commands recorded
/// into a [`HostList`]. Zero heap allocations and ~1 ns (`Relaxed` atomics) on
/// the hot path; formatted only on the cold `HostList::close()` failure path.
pub(crate) struct OpRing {
    entries: [[AtomicU64; 2]; 16],
    cursor: AtomicUsize,
}

impl OpRing {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 16],
            cursor: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub(crate) fn record(&self, tag: u8, a: u64, b: u64) {
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed) & 15;
        let packed = (u64::from(tag) << 56) | (a & 0x00ff_ffff_ffff_ffff);
        self.entries[idx][0].store(packed, Ordering::Relaxed);
        self.entries[idx][1].store(b, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn reset(&self) {
        self.cursor.store(0, Ordering::Relaxed);
    }

    /// Returns up to the last 16 recorded `(tag, a, b)` entries in chronological order.
    pub(crate) fn dump(&self) -> Vec<(u8, u64, u64)> {
        let total = self.cursor.load(Ordering::Relaxed);
        let count = total.min(16);
        let start = total.saturating_sub(count);
        let mut out = Vec::with_capacity(count);
        for i in start..total {
            let slot = &self.entries[i & 15];
            let p = slot[0].load(Ordering::Relaxed);
            let b = slot[1].load(Ordering::Relaxed);
            let tag = (p >> 56) as u8;
            let a = p & 0x00ff_ffff_ffff_ffff;
            out.push((tag, a, b));
        }
        out
    }

    pub(crate) fn format_dump(&self) -> String {
        let entries = self.dump();
        if entries.is_empty() {
            return String::from("<none>");
        }
        let mut s = String::new();
        for (i, (tag, a, b)) in entries.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            let name = match *tag {
                OP_COPY_TEX_REG => "CopyTexReg",
                OP_COPY_RES => "CopyRes",
                OP_COPY_BUF => "CopyBuf",
                OP_BARRIER => "Barrier",
                OP_RB => "RB",
                OP_CLEAR_RTV => "ClearRTV",
                OP_CLEAR_DSV => "ClearDSV",
                OP_CLEAR_UAV => "ClearUAV",
                OP_COPY_TWIN_TEX => "CopyTwinTex",
                _ => "Op",
            };
            use std::fmt::Write;
            let _ = write!(s, "{name}({a:#x},{b:#x})");
        }
        s
    }
}

/// Deduplicated retention set for Enhanced title textures referenced by a
/// [`HostList`] (`P0-3`). Uses a 64-bit bloom + `last` pointer fast-check +
/// `HashSet<usize>` to prevent redundant `Arc::clone` traffic when high-frequency
/// SRV/UAV/RTV/DSV bindings touch the same texture repeatedly in one list.
#[derive(Default)]
pub(crate) struct EnhancedKeep {
    items: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    seen: std::collections::HashSet<usize>,
    bloom: u64,
    last: usize,
}

impl EnhancedKeep {
    #[inline]
    fn bloom_bits(key: usize) -> u64 {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (1u64 << ((h >> 58) & 63)) | (1u64 << ((h >> 52) & 63))
    }

    /// Inserts `copy` if not already retained, returning `true` when added.
    #[inline]
    pub(crate) fn insert(&mut self, copy: &std::sync::Arc<crate::resource::HostTexture>) -> bool {
        let key = std::sync::Arc::as_ptr(copy) as usize;
        if self.last == key {
            return false;
        }
        let bits = Self::bloom_bits(key);
        if (self.bloom & bits) == bits && self.seen.contains(&key) {
            self.last = key;
            return false;
        }
        self.bloom |= bits;
        self.last = key;
        self.seen.insert(key);
        self.items.push(copy.clone());
        true
    }

    #[inline]
    pub(crate) fn iter(&self) -> std::slice::Iter<'_, std::sync::Arc<crate::resource::HostTexture>> {
        self.items.iter()
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.seen.clear();
        self.bloom = 0;
        self.last = 0;
    }

    /// Pure key-dedup helper for Tier 1 unit tests (identical bloom + set logic).
    #[cfg(test)]
    pub(crate) fn insert_key_for_test(&mut self, key: usize) -> bool {
        if self.last == key {
            return false;
        }
        let bits = Self::bloom_bits(key);
        if (self.bloom & bits) == bits && self.seen.contains(&key) {
            self.last = key;
            return false;
        }
        self.bloom |= bits;
        self.last = key;
        self.seen.insert(key);
        true
    }

    #[cfg(test)]
    pub(crate) fn seen_len(&self) -> usize {
        self.seen.len()
    }
}

/// Whether per-`(depth, twin)` selective invalidation is active for depth-twin
/// Enhanced UAV sync (`VICTORY_TWIN_VERSIONING`, default on; `=0` reverts to
/// whole-list clear on any discard/layout invalidation).
#[inline]
pub(crate) fn twin_versioning_on() -> bool {
    crate::toggled!("VICTORY_TWIN_VERSIONING")
}

/// Per-`(depth_raw, twin_raw)` sync table for depth-twin UAV handoff under
/// Enhanced Barriers (`VICTORY_TWIN_VERSIONING`). Selective invalidation by
/// `tex_raw` drops only entries naming that texture instead of clearing the
/// entire command list's synced pairs.
#[derive(Default)]
pub(crate) struct SyncedTwins {
    pairs: std::collections::HashMap<(usize, usize), bool>,
}

impl SyncedTwins {
    #[inline]
    pub(crate) fn is_synced(&self, depth_raw: usize, twin_raw: usize, to_twin: bool) -> bool {
        self.pairs.get(&(depth_raw, twin_raw)).copied() == Some(to_twin)
    }

    #[inline]
    pub(crate) fn mark_synced(&mut self, depth_raw: usize, twin_raw: usize, to_twin: bool) {
        self.pairs.insert((depth_raw, twin_raw), to_twin);
    }

    /// Invalidates every entry whose depth or colour-twin raw handle equals
    /// `tex_raw`, returning how many entries were dropped.
    pub(crate) fn invalidate_for(&mut self, tex_raw: usize) -> usize {
        let before = self.pairs.len();
        self.pairs.retain(|&(d, t), _| d != tex_raw && t != tex_raw);
        before - self.pairs.len()
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.pairs.clear();
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.pairs.len()
    }
}

/// Whether `HostList::take_coming` waits at submission (`execute_parts_inner` /
/// `submit`) instead of blocking `HostList::close` on a `victory-list-*` worker
/// (`VICTORY_COMING_AT_SUBMIT`, default on; `a143b` measured up to 20.6 ms
/// blocked inside `Close` waiting on `heap_buffer_pass`).
pub(super) fn coming_at_submit() -> bool {
    crate::toggled!("VICTORY_COMING_AT_SUBMIT")
}

/// Whether `HostList::defer_refresh` coalesces disjoint offsets of the same
/// `Shadow` into its single active `Step::Refresh` entry when no write/copy/run
/// has intervened (`VICTORY_COALESCE_SHADOW_REFRESH`, default on via `toggled!`).
/// `Batch::copy_spans` already merges all refreshes of each `Shadow` into one
/// `(min_from, max_to)` bounding span, so coalescing inside `defer_refresh`
/// produces identical submission spans while eliminating repeated `Arc::clone`
/// atomic churn, `HashSet` inserts, and `self.deferred()` lock traffic.
#[inline]
fn coalesce_shadow_refresh_on() -> bool {
    crate::toggled!("VICTORY_COALESCE_SHADOW_REFRESH")
}

impl HostList {
    /// Records a lightweight operation tag and two payload words into the
    /// per-list 16-entry ring buffer for cold `Close()` failure diagnostics.
    #[inline]
    pub(crate) fn record_op(&self, tag: u8, a: u64, b: u64) {
        self.op_ring.record(tag, a, b);
    }

    /// The timestamp heap and its read-back buffer (diagnostics, timing on).
    #[cfg(feature = "diagnostics")]
    pub(super) fn stamps(&self) -> Option<&(ID3D12QueryHeap, ID3D12Resource)> {
        if !timing() && !gpu_times() {
            return None;
        }
        self.stamps
            .get_or_init(|| {
                let device = &host()?.device;
                let mut heap: Option<ID3D12QueryHeap> = None;
                let mut back: Option<ID3D12Resource> = None;
                let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: u64::from(STAMPS) * 8,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                };
                // SAFETY: plain object creation.
                unsafe {
                    device
                        .CreateQueryHeap(
                            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS, NodeMask: 0 },
                            &mut heap,
                        )
                        .ok()?;
                    device
                        .CreateCommittedResource(
                            &readback,
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut back,
                        )
                        .ok()?;
                }
                Some((heap?, back?))
            })
            .as_ref()
    }

    /// The noted commands that took longest on the GPU, longest first, as
    /// (milliseconds, text) (diagnostics, timing on, after the list ran).
    #[cfg(feature = "diagnostics")]
    pub(super) fn slowest(&self, frequency: u64, n: usize) -> Vec<(f64, String)> {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let (Some((_, back)), count) = (self.stamps(), notes.len().min(STAMPS as usize - 1)) else {
            return Vec::new();
        };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
        // SAFETY: a read-back buffer the finished list resolved into.
        let stamps: Vec<u64> = unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return Vec::new();
            }
            let s = std::slice::from_raw_parts(data.cast::<u64>(), count + 1).to_vec();
            back.Unmap(0, None);
            s
        };
        let mut times: Vec<(f64, String)> = (0..count)
            .map(|i| {
                let ticks = stamps[i + 1].saturating_sub(stamps[i]);
                (ticks as f64 * 1e3 / frequency.max(1) as f64, notes[i].0.chars().take(300).collect())
            })
            .collect();
        times.sort_by(|a, b| b.0.total_cmp(&a.0));
        times.truncate(n);
        times
    }

    /// Every noted command's time on the card to the sums by pipeline, once
    /// the list's last submission ran (`VICTORY_GPU_TIMES`). Of a list sent
    /// twice since its reset only the last run counts, and a list closed
    /// and never sent counts nothing: its first and last stamps are zeroed
    /// once read.
    #[cfg(feature = "diagnostics")]
    pub(super) fn times_taken(&self) {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let count = notes.len().min(STAMPS as usize - 1);
        let (Some((_, back)), Some(host), 1..) = (self.stamps(), host(), count) else {
            return;
        };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
        // SAFETY: a read-back buffer the finished list resolved into; the
        // card writes it again only after the next close.
        let stamps: Vec<u64> = unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return;
            }
            let mapped = std::slice::from_raw_parts_mut(data.cast::<u64>(), count + 1);
            let stamps = mapped.to_vec();
            (mapped[0], mapped[count]) = (0, 0);
            back.Unmap(0, Some(&range));
            stamps
        };
        if stamps[0] == 0 || stamps[count] == 0 {
            return;
        }
        // SAFETY: a plain query.
        let frequency = unsafe { host.queue.GetTimestampFrequency() }.unwrap_or(1).max(1);
        for (i, (op, _)) in notes.iter().take(count).enumerate() {
            let ticks = stamps[i + 1].saturating_sub(stamps[i]);
            crate::copystat::command_took(op, ticks as f64 * 1e3 / frequency as f64);
        }
    }

    pub(crate) fn close(&self) {
        let _closing = crate::timeline::span("closing a host list");
        self.left_open[0].store(0, Ordering::Release);
        self.leave_mesh();
        self.flush_pending_barriers();
        if self.has_twins.load(Ordering::Relaxed) {
            let _ = self.twins_to_depth(false);
        }
        self.textures_back();
        if close_lean() >= 2 {
            self.deferred().indirect_readable = 0;
        } else {
            let scratch = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((scratch, _)) = scratch {
                self.indirect_common(&scratch);
            }
        }
        self.batches_common();
        self.between_common();
        self.placed_cbv_common();
        self.card_budget_out();
        if !coming_at_submit() && self.has_coming.load(Ordering::Acquire) {
            self.take_coming();
        }
        self.deferred().build_summary();
        if self.marker_open.swap(false, Ordering::Relaxed) {
            markers::end_list(&self.list, true);
        }
        let pmeter = std::mem::replace(
            &mut *self.pipeline_meter.lock().unwrap_or_else(|e| e.into_inner()),
            crate::cardmeter::Span::NONE,
        );
        if !pmeter.is_none() {
            crate::cardmeter::end(&self.list, pmeter);
        }
        let span = std::mem::replace(
            &mut *self.meter.lock().unwrap_or_else(|e| e.into_inner()),
            crate::cardmeter::Span::NONE,
        );
        if !span.is_none() {
            if crate::cardmeter::names_on() {
                crate::cardmeter::end_named(
                    &self.list,
                    span,
                    &self.pipelines.lock().unwrap_or_else(|e| e.into_inner()),
                );
            } else {
                crate::cardmeter::end(&self.list, span);
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some((heap, back)) = self.stamps() {
            let count = (self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32).min(STAMPS - 1);
            // SAFETY: an open list, our heap and read-back buffer.
            unsafe {
                self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, count);
                self.list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count + 1, back, 0);
            }
        }
        #[cfg(feature = "diagnostics")]
        self.wbi_close();
        // SAFETY: our list.
        if let Err(e) = unsafe { self.list.Close() } {
            // Cold crash path only (0 ns on normal frames): capture list
            // metadata and any D3D12 InfoQueue message before aborting.
            let states_n = self.states.lock().unwrap_or_else(|e| e.into_inner()).len();
            let (copies_n, texture_backs_n) = {
                let d = self.deferred();
                (d.copies.len(), d.texture_backs.len())
            };
            let debug_msg = host().and_then(|h| h.log_messages());
            let recent_ops = self.op_ring.format_dump();
            tracing::error!(
                is_compute = self.is_compute,
                title_calls = self.title_calls(),
                states = states_n,
                copies = copies_n,
                texture_backs = texture_backs_n,
                has_twins = self.has_twins.load(Ordering::Relaxed),
                recent_ops = %recent_ops,
                debug = ?debug_msg,
                "host command list Close() failure context"
            );
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
    }

    /// `work` finds, on a thread of ours, refreshes that belong at this
    /// place among the list's steps; they are there when the list is closed.
    pub(crate) fn refreshes_coming(
        &self,
        work: impl FnOnce() -> std::sync::Arc<aside::ComingBundle> + Send + 'static,
    ) {
        if self.has_coming.load(Ordering::Acquire) {
            self.take_coming();
        }
        let at = self.deferred().copies.len();
        let coming = aside::begin(work);
        *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = Some((at, coming));
        self.has_coming.store(true, Ordering::Release);
    }

    /// The refreshes that were still to come are put among the steps: at the
    /// list's close, or when it is submitted with `VICTORY_COMING_AT_SUBMIT=1`.
    pub(super) fn take_coming(&self) {
        if !self.has_coming.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some((at, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let prof = crate::watch::prof_refresh();
        let t_w = prof.then(std::time::Instant::now);
        let bundle = coming.wait();
        if let Some(t) = t_w {
            JOB_GAP_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if bundle.spans.is_empty() {
            return;
        }
        let t_m = prof.then(std::time::Instant::now);
        let mut deferred = self.deferred();
        let at = at.min(deferred.copies.len());
        // O(1) zero-splice attachment storing the exact insertion point `at`
        // so `victory-submit` never splices 10,725 `Step::Refresh` entries,
        // clones `Arc<Shadow>` handles, or rebuilds `DeferredSummary`.
        let can_attach = !cfg!(feature = "diagnostics") && deferred.coming_bundle.is_none();
        if can_attach {
            deferred.coming_bundle = Some((at, bundle));
            deferred.refreshed_last.clear();
            self.bump_refresh_gen();
        } else {
            let added = bundle.spans.len();
            deferred.copies.reserve(added);
            deferred.copies.splice(
                at..at,
                bundle
                    .spans
                    .iter()
                    .map(|(shadow, from, to, _)| Step::Refresh(shadow.clone(), *from, to - from)),
            );
            deferred.refreshed_last.clear();
            self.bump_refresh_gen();
            deferred.build_summary();
        }
        if let Some(t) = t_m {
            JOB_GAP_PROF[6].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }

    /// A new host list for one of the title's lists (`crate::list::detach`),
    /// open and empty as it was made or reset: left so, for the title's next
    /// call on its list, a reset, which then has nothing to undo.
    ///
    /// Each of the title's lists got a new host list at every submission,
    /// closed at once on the submitting thread (an empty list's close, some
    /// 5 us in the driver, 200 a frame) and reset again by the title's reset
    /// (allocator and list) after the reset that made it ready for reuse.
    pub(crate) fn leave_open(&self) {
        // (The marks first: a reset that sees the list left open sees them.)
        self.left_open[1].store(self.epoch() + 1, Ordering::Relaxed);
        self.left_open[0].store(self.title_calls() + 1, Ordering::Release);
        FRESH_OPEN[0].fetch_add(1, Ordering::Relaxed);
    }

    /// A host list taken from one of the title's lists to run
    /// (`crate::list::detach`): closed first if it was left open
    /// ([`HostList::leave_open`]), as it is when the title submits its list
    /// again without a reset.
    pub(crate) fn close_if_left_open(&self) {
        if self.left_open[0].load(Ordering::Acquire) != 0 {
            FRESH_OPEN[2].fetch_add(1, Ordering::Relaxed);
            self.close();
        }
    }

    /// Whether the list is as [`HostList::leave_open`] left it: nothing was
    /// recorded into it since, as far as its title calls and its epoch say.
    /// It is no longer marked so; one left open that something was recorded
    /// into is closed here, for the reset that follows.
    fn still_left_open(&self) -> bool {
        let calls = self.left_open[0].swap(0, Ordering::AcqRel);
        let epoch = self.left_open[1].swap(0, Ordering::Relaxed);
        if calls == 0 {
            return false;
        }
        if calls == self.title_calls() + 1 && epoch == self.epoch() + 1 {
            return true;
        }
        FRESH_OPEN[2].fetch_add(1, Ordering::Relaxed);
        // SAFETY: our list, open; what went into it goes with the reset.
        let _ = unsafe { self.list.Close() };
        false
    }

    /// Its submission has landed: the card read its scratch chunks for the last time, so
    /// the next lists may take them now ([`spare_what_fits`]) rather than at its reset,
    /// after the bury lag (16 or 64 submissions, [`bury_lag`]; a list held its chunks all
    /// that time, 130 MB for 42 landed lists in the memory bench at only 8 lists a frame).
    pub(crate) fn release_scratch(&self) {
        let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        (scratch.current, scratch.used) = (0, 0);
        let chunks = std::mem::take(&mut scratch.chunks);
        scratch.chunks = spare_what_fits(chunks);
    }

    /// Its prelude to [`PRELUDES`] (or gone, past [`PRELUDES_KEPT`]). Only
    /// after the list's last submission finished.
    pub(crate) fn give_prelude(&self) {
        if !self.has_prelude.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some(prelude) = self.prelude.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        crate::cardmeter::cancel_list(&(prelude.0).1);
        let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() < PRELUDES_KEPT {
            kept.push(prelude);
        } else {
            drop(kept);
            drop(prelude);
            PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Returns this list's read-back buffers straight to the pool. Call only
    /// after every submission of the list has finished on the card (or if the
    /// list was never submitted).
    pub(crate) fn recycle_read_backs(&self) {
        let (backs, texture_backs) = {
            let mut deferred = self.deferred();
            (
                std::mem::take(&mut deferred.backs),
                std::mem::take(&mut deferred.texture_backs),
            )
        };
        for (buffer, _, _) in backs {
            buffer.recycle();
        }
        for back in texture_backs {
            back.recycle();
        }
    }

    /// Only after the list's last submission finished (every one is waited
    /// for).
    pub(crate) fn reset(&self) {
        // Before the epoch moves on below.
        let left_open = self.still_left_open();
        self.reset_gen.store(next_epoch(), Ordering::Relaxed);
        self.bump_refresh_gen();
        self.has_pending_writes.store(false, Ordering::Relaxed);
        self.has_in_list_writes.store(false, Ordering::Relaxed);
        self.pass_state.store(false, Ordering::Relaxed);
        self.batch_write_state.store(0, Ordering::Relaxed);
        self.bump_write_epoch();
        self.bump_root_bind_epoch();
        self.changed_something();
        self.has_placed.store(false, Ordering::Relaxed);
        self.mesh_bound.store(false, Ordering::Relaxed);
        self.marker_open.store(false, Ordering::Relaxed);
        self._alive.used();
        // Fast path for lists already reset into `IDLE` and left open with zero
        // recorded commands (`recycle()` -> `fresh_list()` -> `leave_open()` ->
        // `list::reset()`): all per-list collections and D3D12 allocators are
        // already clean, so avoid locking 8 empty mutexes a second time.
        if left_open {
            FRESH_OPEN[1].fetch_add(1, Ordering::Relaxed);
            let mut m = self.meter.lock().unwrap_or_else(|e| e.into_inner());
            if m.is_none() {
                let kind = if self.is_compute {
                    crate::cardmeter::Kind::ComputeLists
                } else {
                    crate::cardmeter::Kind::Lists
                };
                *m = crate::cardmeter::begin(&self.list, kind);
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _resetting = crate::timeline::span("resetting a host list");
        self.upscale.store(0, Ordering::Relaxed);
        let abandoned_hudless = self.take_hudless();
        if abandoned_hudless != 0 {
            crate::streamline::hudless_cancelled(abandoned_hudless);
        }
        // A list closed and never submitted: the pass may still be writing
        // its descriptors.
        if self.has_coming.swap(false, Ordering::AcqRel)
            && let Some((_, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            coming.wait();
        }
        self.recycle_read_backs();
        self.deferred().clear();
        self.op_ring.reset();
        self.states.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if self.has_enhanced.swap(false, Ordering::Relaxed) {
            self.enhanced_stated.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.enhanced_keep.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        if self.has_pending_barriers.swap(false, Ordering::Relaxed) {
            self.pending_barriers.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.synced_twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if self.has_card_const.swap(false, Ordering::Relaxed) {
            self.card_const.lock().unwrap_or_else(|e| e.into_inner()).reset();
        }
        if self.has_card_scatter.swap(false, Ordering::Relaxed) {
            self.card_const_scatter.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.bump_tex_write_epoch();
        self.bump_tlas_epoch();
        if self.has_twins.swap(false, Ordering::Relaxed) {
            self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.has_prelude_uploads.store(false, Ordering::Relaxed);
        self.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
        #[cfg(feature = "diagnostics")]
        self.indirects.lock().unwrap_or_else(|e| e.into_inner()).clear();
        #[cfg(feature = "diagnostics")]
        if gpu_times() && !timing() {
            self.times_taken();
        }
        #[cfg(feature = "diagnostics")]
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        for scratch in [&self.scratch, &self.shared_scratch] {
            let (chunks, shared) = {
                let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
                (s.current, s.used) = (0, 0);
                // Every submission of the list has run: nothing reads its
                // scratch memory any more, and the next list to ask takes it.
                let chunks = std::mem::take(&mut s.chunks);
                (chunks, s.shared)
            };
            if !chunks.is_empty() {
                give_chunks_to(chunks, shared);
            }
        }
        // Nor reads the scratch buffers of its batched clamps, which its
        // last recording left in the common state (`batches_common`): the
        // next list to batch takes them. A list kept its own for good, those
        // of its busiest recording: with some 1,500 lists alive that was
        // 12,719 buffers, 3.2 GB of the card by the system's count (256 KiB
        // each), in eight minutes of play on a 16 GB card (2026-11-27,
        // `VICTORY_INDIRECT_BATCH=1`), past its budget and 200 ms a frame on
        // the card from there. (Letting a list's own go after 128 recordings
        // without use still had the card 1.5 GB over its budget for a minute
        // where every list was busy in turn.)
        {
            let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
            args.1 = 0;
            let mut given = std::mem::take(&mut args.0);
            drop(args);
            if !given.is_empty() {
                let mut spares = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner());
                let room = BATCH_SPARES_KEPT.saturating_sub(spares.len());
                let gone = given.split_off(room.min(given.len()));
                spares.append(&mut given);
                drop(spares);
                if !gone.is_empty() {
                    retire_resources(gone);
                }
            }
        }
        // Nor runs its prelude: the next submission to need one takes it.
        self.give_prelude();
        // Open and empty since it was made or last reset: the allocator holds
        // nothing, the list nothing recorded (`HostList::leave_open`).
        if left_open {
            FRESH_OPEN[1].fetch_add(1, Ordering::Relaxed);
        } else {
            // Cancel any unsubmitted cardmeter spans left over from an abandoned
            // recording of this list (no-op if the list was already submitted).
            crate::cardmeter::cancel_list(&self.list);
            *self.meter.lock().unwrap_or_else(|e| e.into_inner()) = crate::cardmeter::Span::NONE;
            *self.pipeline_meter.lock().unwrap_or_else(|e| e.into_inner()) = crate::cardmeter::Span::NONE;
            // (`VICTORY_ALLOCATOR_TRIM=1`: an old allocator is taken anew
            // here, where it holds nothing that runs; memory stack by
            // skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0.)
            let cur_calls = self.title_calls.load(Ordering::Relaxed);
            let prev_calls = self.last_reset_calls.swap(cur_calls, Ordering::Relaxed);
            let peak_hit = allocator_peak_exceeded(prev_calls, cur_calls);
            let old_alloc = {
                let mut allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
                let (allocator, made) = &mut *allocator;
                let old_alloc =
                    allocator_refresh_typed(allocator, made, peak_hit, &ALLOCATOR_TRIMS[0], self.is_compute);
                // SAFETY: the list is not executing; a fresh allocator is new
                // and empty.
                if old_alloc.is_none() && let Err(e) = unsafe { allocator.Reset() } {
                    fail(format_args!("{}", reset_error("allocator", &e)));
                }
                // SAFETY: the list is not executing and its allocator is ready.
                if let Err(e) = unsafe { self.list.Reset(&*allocator, None) } {
                    fail(format_args!("{}", reset_error("list", &e)));
                }
                old_alloc
            };
            drop(old_alloc);
            #[cfg(feature = "diagnostics")]
            {
                self.wbi_list.store(wbi::alloc_and_begin_list(&self.list), Ordering::Release);
                self.wbi_ops.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }
        // The list is open and empty. One left open was begun when it was reset
        // before (the commands of that reset are still in it); any other has
        // lost the timestamp it was begun with.
        let mut m = self.meter.lock().unwrap_or_else(|e| e.into_inner());
        if !left_open || m.is_none() {
            let kind = if self.is_compute {
                crate::cardmeter::Kind::ComputeLists
            } else {
                crate::cardmeter::Kind::Lists
            };
            *m = crate::cardmeter::begin(&self.list, kind);
        }
        drop(m);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::ResetNs, started.elapsed().as_nanos() as u64);
    }

    /// Minimal D3D12-only reset for `card_steps` `own.list` recorded off-line on
    /// `victory-send` without disturbing `deferred()` (already populated on
    /// `victory-submit`).
    pub(super) fn reset_d3d12_for_card_steps(&self) {
        self.left_open[0].store(0, Ordering::Release);
        crate::cardmeter::cancel_list(&self.list);
        *self.meter.lock().unwrap_or_else(|e| e.into_inner()) = crate::cardmeter::Span::NONE;
        *self.pipeline_meter.lock().unwrap_or_else(|e| e.into_inner()) = crate::cardmeter::Span::NONE;
        let old_alloc = {
            let mut allocator = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
            let (allocator, made) = &mut *allocator;
            let old_alloc = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[0]);
            // SAFETY: the list is not executing; a fresh allocator is new and empty.
            if old_alloc.is_none() && let Err(e) = unsafe { allocator.Reset() } {
                fail(format_args!("{}", reset_error("allocator", &e)));
            }
            // SAFETY: the list is not executing and its allocator is ready.
            if let Err(e) = unsafe { self.list.Reset(&*allocator, None) } {
                fail(format_args!("{}", reset_error("list", &e)));
            }
            old_alloc
        };
        drop(old_alloc);
        #[cfg(feature = "diagnostics")]
        {
            self.wbi_list.store(wbi::alloc_and_begin_list(&self.list), Ordering::Release);
            self.wbi_ops.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        *self.meter.lock().unwrap_or_else(|e| e.into_inner()) =
            crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists);
    }

    /// Minimal D3D12-only close for `card_steps` `own.list` recorded off-line on
    /// `victory-send`.
    pub(super) fn close_d3d12_for_card_steps(&self) {
        self.left_open[0].store(0, Ordering::Release);
        let span = std::mem::replace(
            &mut *self.meter.lock().unwrap_or_else(|e| e.into_inner()),
            crate::cardmeter::Span::NONE,
        );
        crate::cardmeter::end(&self.list, span);
        // SAFETY: the list was reset and recorded exclusively by `victory-send`.
        if let Err(e) = unsafe { self.list.Close() } {
            fail(format_args!("card_steps command list could not be closed ({e})"));
        }
    }

    /// Something changed in this list that bringing a draw's textures and
    /// buffers up to date depends on: a texture's state, a twin, what was
    /// refreshed.
    pub(crate) fn changed_something(&self) {
        self.epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// See [`HostList::changed_something`].
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// Bumps [`HostList::write_epoch`] on list reset or any step that writes
    /// title memory (`deferred.title_written()`).
    pub(crate) fn bump_write_epoch(&self) {
        self.write_epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// Monotonic epoch bumped only on reset or title-memory writes.
    pub(crate) fn write_epoch(&self) -> u64 {
        self.write_epoch.load(Ordering::Relaxed)
    }

    /// Globally-unique token bumped only on list creation or [`HostList::reset`].
    #[inline]
    pub(crate) fn reset_gen(&self) -> u64 {
        self.reset_gen.load(Ordering::Relaxed)
    }

    /// Current monotonic token for [`HostList::defer_refresh`] and `filled_held`
    /// validity (bumped on list reset and every title-memory write).
    #[inline]
    pub(crate) fn refresh_gen(&self) -> u64 {
        self.refresh_gen.load(Ordering::Acquire)
    }

    /// Invalidates the thread-local [`HostList::defer_refresh`] fast-hit cache
    /// whenever `refreshed_last` or `in_list_writes` changes.
    #[inline]
    pub(crate) fn bump_refresh_gen(&self) {
        self.refresh_gen.store(next_epoch(), Ordering::Release);
    }

    /// A title call that may record into the list (all but indirect
    /// executions and calls that only change what the next draw or dispatch
    /// binds, `crate::list`): the indirect execution held back, if one is,
    /// is recorded first ([`crate::indirect::merge`]).
    pub(crate) fn title_call(&self) {
        self.title_call_keeping_mesh();
        self.leave_mesh();
    }

    /// As [`HostList::title_call`], for a call that records no work of its
    /// own past a bound mesh pipeline (a mesh dispatch, state that goes
    /// straight onto the list): the mesh pipeline stays bound.
    pub(crate) fn title_call_keeping_mesh(&self) {
        self.flush_pending_barriers();
        self.title_calls.fetch_add(1, Ordering::Relaxed);
    }

    /// Title barrier call: counts the call and exits any bound mesh pipeline
    /// without flushing `pending_barriers`, so consecutive `BarrierX` calls
    /// coalesce inside `pending_barriers` until the next GPU command.
    pub(crate) fn title_call_barrier(&self) {
        self.title_calls.fetch_add(1, Ordering::Relaxed);
        self.leave_mesh();
    }

    /// A mesh pipeline was just bound on the list.
    pub(crate) fn mesh_bound(&self) {
        crate::mesh_rest::note_mesh_bind();
        if crate::mesh_rest::mode() != crate::mesh_rest::Mode::Off {
            self.mesh_bound.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a mesh pipeline is currently bound on this list.
    #[inline]
    pub(crate) fn is_mesh_bound(&self) -> bool {
        self.mesh_bound.load(Ordering::Relaxed)
    }

    /// If a mesh pipeline is bound, the rest pipeline in its place
    /// ([`crate::mesh_rest`]): before anything else is recorded.
    pub(crate) fn leave_mesh(&self) {
        if self.is_compute {
            return;
        }
        if !self.mesh_bound.load(Ordering::Relaxed) || !self.mesh_bound.swap(false, Ordering::Relaxed) {
            return;
        }
        if crate::mesh_rest::record(&self.list) {
            self.rests.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The times the rest pipeline took a mesh pipeline's place in the list.
    pub(crate) fn rests(&self) -> u64 {
        self.rests.load(Ordering::Relaxed)
    }

    /// The title calls recorded into the list so far.
    #[allow(dead_code)]
    pub(crate) fn title_calls(&self) -> u64 {
        self.title_calls.load(Ordering::Relaxed)
    }

    /// Monotonic token bumped on list reset and every Enhanced texture write
    /// layout transition (shared contract with descriptor-table caching).
    #[inline]
    pub(crate) fn tex_write_epoch(&self) -> u32 {
        self.tex_write_epoch.load(Ordering::Relaxed)
    }

    /// Bumps [`Self::tex_write_epoch`].
    #[inline]
    pub(crate) fn bump_tex_write_epoch(&self) {
        self.tex_write_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Monotonic token bumped on list reset and every HWRT TLAS build/update
    /// (shared contract with descriptor-table caching).
    #[inline]
    pub(crate) fn tlas_epoch(&self) -> u32 {
        self.tlas_epoch.load(Ordering::Relaxed)
    }

    /// Bumps [`Self::tlas_epoch`].
    #[inline]
    pub(crate) fn bump_tlas_epoch(&self) {
        self.tlas_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Current lightweight root-bind invalidation epoch (`#2095` `P0-3`).
    #[inline]
    pub(crate) fn root_bind_epoch(&self) -> u64 {
        self.root_bind_epoch.load(Ordering::Relaxed)
    }

    /// Bumps [`Self::root_bind_epoch`] on GPU barriers and same-shadow buffer
    /// writes so `DATA_STATIC_WHILE_SET_AT_EXECUTE` root CBVs re-bind cleanly
    /// without thrashing `fresh_tables` or `DEFER_REFRESH_TLS` (`#2095` `P0-3`).
    #[inline]
    pub(crate) fn bump_root_bind_epoch(&self) {
        self.root_bind_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns `true` (and clears the flag) iff an internal depth-plane pass
    /// (`pass_plane`) clobbered host graphics bindings since the last check
    /// (`#2095` `P0-1`).
    #[inline]
    pub(crate) fn take_pass_state(&self) -> bool {
        self.pass_state.load(Ordering::Relaxed) && self.pass_state.swap(false, Ordering::Relaxed)
    }

    /// Clears all cached `SyncedTwins` proofs when a bindless/multi-mip UAV
    /// write, UAV clear, or list boundary may have updated any depth twin
    /// (`#2095` `P0-2`). Fast-exits with one Relaxed load when no twins exist.
    #[inline]
    pub(crate) fn invalidate_all_twins(&self) {
        if !self.has_twins.load(Ordering::Relaxed) {
            return;
        }
        self.synced_twins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Selectively invalidates synced depth-twin pairs referencing `tex_raw`
    /// under `VICTORY_TWIN_VERSIONING` (or clears all pairs when `=0`).
    pub(crate) fn invalidate_twin_for(&self, tex_raw: usize) {
        let mut synced = self.synced_twins.lock().unwrap_or_else(|e| e.into_inner());
        if twin_versioning_on() {
            synced.invalidate_for(tex_raw);
        } else {
            synced.clear();
        }
    }

    /// Keeps an Enhanced title texture alive on this list until `reset()`
    /// without inserting it into the legacy `self.states` map. Deduplicated via
    /// [`EnhancedKeep`] so repeated draw/table binds never clone the `Arc` again.
    pub(crate) fn keep_enhanced(&self, copy: &std::sync::Arc<crate::resource::HostTexture>) {
        self.has_enhanced.store(true, Ordering::Relaxed);
        self.enhanced_keep
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(copy);
    }

    /// Fast-path retention check for Enhanced title textures on hot draw/table
    /// bind paths (`draw.rs`, `draw/table_cache.rs`): returns `true` iff
    /// `resource` resolves to an Enhanced `HostTexture` (which is retained on
    /// `self` until `reset()`), bypassing `PENDING_STATE_BARRIERS` and
    /// `HostList::transition` completely.
    ///
    /// Uses a 64-entry direct-mapped TLS cache keyed by
    /// `(list_ptr, reset_gen, host_serial)` (where `host_serial` is read
    /// lock-free via `resource::made_enhanced_serial`, never reused across
    /// `want_level` replacement or `Box<Resource>` reallocation) so repeated
    /// binds within one list recording avoid `Resource::host` locking,
    /// `HostList::enhanced_keep` locking, and `Arc::clone` traffic with zero ABA.
    #[inline]
    pub(crate) fn keep_enhanced_title(&self, resource: crate::object::This) -> bool {
        if resource.is_null() {
            return false;
        }
        const CACHE_LEN: usize = 64;
        thread_local! {
            static ENHANCED_KEEP_TLS: std::cell::RefCell<[(usize, u64, u64); CACHE_LEN]> =
                const { std::cell::RefCell::new([(0, 0, 0); CACHE_LEN]) };
        }
        let list_ptr = std::ptr::from_ref(self) as usize;
        let reset_gen = self.reset_gen();
        let serial = crate::resource::made_enhanced_serial(resource);
        if serial != 0 {
            let slot = (((serial as usize).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ list_ptr) >> 6)
                & (CACHE_LEN - 1);
            let hit = ENHANCED_KEEP_TLS
                .with(|c| c.borrow()[slot] == (list_ptr, reset_gen, serial));
            if hit {
                return true;
            }
        }
        let Some(copy) = crate::resource::host_copy(resource) else {
            return false;
        };
        if !copy.is_enhanced() {
            return false;
        }
        self.keep_enhanced(&copy);
        let copy_serial = copy.serial;
        if copy_serial != 0 {
            let slot = (((copy_serial as usize).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ list_ptr) >> 6)
                & (CACHE_LEN - 1);
            ENHANCED_KEEP_TLS.with(|c| {
                c.borrow_mut()[slot] = (list_ptr, reset_gen, copy_serial);
            });
        }
        true
    }

    /// Computes the live per-subresource Enhanced layouts of `tex` at the
    /// current recording point of this list by overlaying this list's
    /// `enhanced_stated` entries onto `tex.layouts()` without mutating `tex`.
    pub(crate) fn layouts_of_now(
        &self,
        tex: &crate::resource::HostTexture,
    ) -> Vec<([u32; 6], u32)> {
        let base = tex.layouts();
        if !self.has_enhanced.load(Ordering::Relaxed) {
            return base;
        }
        let target = std::ptr::from_ref(tex) as usize;
        let stated = self.enhanced_stated.lock().unwrap_or_else(|e| e.into_inner());
        let mut ours: Vec<([u32; 6], u32)> = Vec::new();
        for (copy, sub, [_, after], _) in stated.iter() {
            if std::sync::Arc::as_ptr(copy) as usize == target {
                ours.push((*sub, *after));
            }
        }
        drop(stated);
        if ours.is_empty() {
            return base;
        }
        crate::resource::Layouts::apply_entries(tex.shape(), &base, ours)
    }

    /// Records an Enhanced layout transition `[before, after]` for `copy`
    /// (`sub`) on this list, applied to `copy.layouts` in submission order.
    /// Consecutive transitions on the same texture with identical `sub` or
    /// `WHOLE` coalesce in-place to reduce `enhanced_stated` growth and
    /// `apply_enhanced_layouts` lock traffic on `victory-submit`.
    pub(crate) fn stated(
        &self,
        copy: &std::sync::Arc<crate::resource::HostTexture>,
        sub: [u32; 6],
        layout: [u32; 2],
        written: bool,
    ) {
        self.has_enhanced.store(true, Ordering::Relaxed);
        {
            let mut stated = self.enhanced_stated.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((prev_copy, prev_sub, prev_layout, prev_written)) = stated.last_mut()
                && std::sync::Arc::ptr_eq(prev_copy, copy)
                && (sub == crate::barriers::WHOLE || *prev_sub == sub)
            {
                *prev_sub = sub;
                prev_layout[1] = layout[1];
                *prev_written |= written;
            } else {
                stated.push((copy.clone(), sub, layout, written));
            }
        }
        if written {
            self.bump_tex_write_epoch();
        }
    }

    /// Applies all recorded Enhanced layout transitions on this list to each
    /// `HostTexture`'s tracked layout table in exact submission order.
    pub(super) fn apply_enhanced_layouts(&self) {
        if !self.has_enhanced.load(Ordering::Relaxed) {
            return;
        }
        let stated = self.enhanced_stated.lock().unwrap_or_else(|e| e.into_inner());
        for (copy, sub, [_, after], _) in stated.iter() {
            copy.set_layout(*sub, *after);
        }
    }

    /// Queues Enhanced Barriers into this list's coalescing [`barriers::Batch`],
    /// flushing the previous batch first when a hazard/overlap boundary occurs.
    pub(crate) fn queue_barriers(
        &self,
        globals: &[crate::barriers::Global],
        textures: &[crate::barriers::Texture],
    ) {
        let mut batch = self.pending_barriers.lock().unwrap_or_else(|e| e.into_inner());
        if !batch.try_merge(globals, textures) {
            if let Some(l7) = self.enhanced_list7() {
                batch.record(l7);
            }
            batch.clear();
            let _ = batch.try_merge(globals, textures);
        }
        if !batch.is_empty() {
            self.has_pending_barriers.store(true, Ordering::Relaxed);
        }
    }

    /// Flushes any pending coalesced Enhanced Barriers onto `self.list7`.
    #[inline]
    pub(crate) fn flush_pending_barriers(&self) {
        if !self.has_pending_barriers.load(Ordering::Relaxed)
            || !self.has_pending_barriers.swap(false, Ordering::AcqRel)
        {
            return;
        }
        let mut batch = self.pending_barriers.lock().unwrap_or_else(|e| e.into_inner());
        if !batch.is_empty() {
            if let Some(l7) = self.enhanced_list7() {
                batch.record(l7);
            }
            batch.clear();
        }
    }

    /// Enhanced UAV entry for a depth texture with a colour twin: copies
    /// `depth -> twin` unless `VICTORY_TWIN_VERSIONING` proves the pair is
    /// already synced toward `twin`.
    pub(crate) fn twin_in(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &std::sync::Arc<crate::resource::Twin>,
        _sub: [u32; 6],
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        let depth_raw = depth.texture.as_raw() as usize;
        let twin_raw = twin.colour.texture.as_raw() as usize;
        if twin_versioning_on()
            && self
                .synced_twins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_synced(depth_raw, twin_raw, true)
        {
            return;
        }
        self.flush_pending_barriers();
        self.twin_copy(depth, twin, true);
        if let Some(plane) = &twin.plane {
            self.settle(plane, UNORDERED_ACCESS);
        }
        self.synced_twins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mark_synced(depth_raw, twin_raw, true);
        self.has_twins.store(true, Ordering::Relaxed);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        u.behind[1] = Some(false);
        self.changed_something();
    }

    /// Enhanced UAV exit for a depth texture with a colour twin: copies
    /// `twin -> depth` (and runs `pass_plane` on Direct) unless
    /// `VICTORY_TWIN_VERSIONING` proves the pair is already synced toward `depth`.
    pub(crate) fn twin_out(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &std::sync::Arc<crate::resource::Twin>,
        _sub: [u32; 6],
    ) {
        let depth_raw = depth.texture.as_raw() as usize;
        let twin_raw = twin.colour.texture.as_raw() as usize;
        if twin_versioning_on()
            && self
                .synced_twins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_synced(depth_raw, twin_raw, false)
        {
            return;
        }
        self.flush_pending_barriers();
        self.twin_copy(depth, twin, false);
        if !self.is_compute {
            self.pass_plane(depth, twin);
        }
        self.synced_twins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mark_synced(depth_raw, twin_raw, false);
        self.has_twins.store(true, Ordering::Relaxed);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        u.behind[0] = Some(false);
        u.late = false;
        self.changed_something();
    }

    /// Whether any deferred steps or texture state transitions have been
    /// recorded into this list since creation or its last [`HostList::reset`].
    pub(crate) fn has_recorded_work(&self) -> bool {
        let def = self.deferred();
        !def.copies.is_empty()
            || def.coming_bundle.is_some()
            || self.has_enhanced.load(Ordering::Relaxed)
            || !self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Moves a title texture's host copy to `wanted` (a host state) in this
    /// list: the host texture and the state it leaves, if that is a change.
    /// The list's first use of a texture records nothing: its prelude brings
    /// the texture there at submission.
    pub(crate) fn transition(
        &self,
        resource: crate::object::This,
        wanted: u32,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let copy = crate::resource::host_copy(resource)?;
        if copy.is_enhanced() {
            self.keep_enhanced(&copy);
            return None;
        }
        // SAFETY: as in `crate::resource::host_resource`; the list's states
        // hold the copy from here on.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        let wanted = legal_for(copy.flags(), wanted);
        let wanted = if self.is_compute {
            compute_legal_state(wanted)
        } else {
            wanted
        };
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                // First touch of this texture in this list cannot invalidate
                // any previously cached `SAME_ENTRIES` / `listed.ready` entry
                // (every cached entry already inserted its texture here).
                v.insert((wanted, wanted, copy));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                if before != wanted {
                    self.changed_something();
                }
                (before != wanted).then_some((texture, before))
            }
        }
    }

    /// Like [`Self::transition`], except when `resource` is not yet tracked in
    /// `self.states` and `implicit_before` is legal for it (e.g.
    /// `UNORDERED_ACCESS` for an earlier bindless UAV write on this list):
    /// records `first = legal(implicit_before)` for the list's prelude and
    /// `last = legal(wanted)`, returning `Some((texture, first))` so the caller
    /// emits the explicit in-list `implicit_before -> wanted` transition (which
    /// invalidates NVIDIA TMU L1 texture caches for subsequent bindless SRV
    /// reads instead of hoisting `wanted` into the prelude before the UAV write).
    pub(crate) fn transition_from_implicit(
        &self,
        resource: crate::object::This,
        implicit_before: u32,
        wanted: u32,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let copy = crate::resource::host_copy(resource)?;
        if copy.is_enhanced() {
            self.keep_enhanced(&copy);
            return None;
        }
        // SAFETY: as in `crate::resource::host_resource`; the list's states
        // hold the copy from here on.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        let wanted = legal_for(copy.flags(), wanted);
        let wanted = if self.is_compute {
            compute_legal_state(wanted)
        } else {
            wanted
        };
        let implicit_before = legal_for(copy.flags(), implicit_before);
        let implicit_before = if self.is_compute {
            compute_legal_state(implicit_before)
        } else {
            implicit_before
        };
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((implicit_before, wanted, copy));
                if implicit_before != wanted {
                    self.changed_something();
                    Some((texture, implicit_before))
                } else {
                    None
                }
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                if before != wanted {
                    self.changed_something();
                }
                (before != wanted).then_some((texture, before))
            }
        }
    }

    /// Moves host texture `copy` to `wanted` (a host state) in this list,
    /// as [`HostList::transition`] does a title resource's host copy, and
    /// records the barrier: for textures that are not a title resource's
    /// host copy (colour twins) and for the copies between the two.
    fn settle(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) {
        self.flush_pending_barriers();
        crate::list::flush_state_barriers(self);
        if copy.is_enhanced() {
            self.keep_enhanced(copy);
            return;
        }
        let wanted = legal_for(copy.flags(), wanted);
        let wanted = if self.is_compute {
            compute_legal_state(wanted)
        } else {
            wanted
        };
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let before = match states.entry(std::sync::Arc::as_ptr(copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((wanted, wanted, copy.clone()));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                (before != wanted).then_some(before)
            }
        };
        drop(states);
        if let Some(before) = before {
            self.changed_something();
            let barrier = transition(
                &copy.texture,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATES(wanted as i32),
            );
            // SAFETY: an open list and a live texture.
            unsafe { crate::barstat::rb(&self.list, &[barrier]) };
        }
    }

    /// Batched version of [`HostList::settle`]: acquires `self.states` once
    /// and submits all needed texture transitions in a single `ResourceBarrier`
    /// call (flushing early if the same texture appears twice).
    fn settle_many(&self, items: &[(&std::sync::Arc<crate::resource::HostTexture>, u32)]) {
        self.flush_pending_barriers();
        crate::list::flush_state_barriers(self);
        if items.is_empty() {
            return;
        }
        let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(items.len());
        let mut seen: Vec<usize> = Vec::with_capacity(items.len());
        let mut any_changed = false;
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        for &(copy, raw_wanted) in items {
            if copy.is_enhanced() {
                self.keep_enhanced(copy);
                continue;
            }
            let wanted = legal_for(copy.flags(), raw_wanted);
            let wanted = if self.is_compute {
                compute_legal_state(wanted)
            } else {
                wanted
            };
            let key = std::sync::Arc::as_ptr(copy) as usize;
            let before = match states.entry(key) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((wanted, wanted, copy.clone()));
                    None
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    let before = std::mem::replace(&mut o.get_mut().1, wanted);
                    (before != wanted).then_some(before)
                }
            };
            if let Some(before) = before {
                any_changed = true;
                if seen.contains(&key) {
                    // SAFETY: an open list and live textures kept in `states`.
                    unsafe { crate::barstat::rb(&self.list, &barriers) };
                    barriers.clear();
                    seen.clear();
                }
                seen.push(key);
                barriers.push(transition(
                    &copy.texture,
                    D3D12_RESOURCE_STATES(before as i32),
                    D3D12_RESOURCE_STATES(wanted as i32),
                ));
            }
        }
        drop(states);
        if any_changed {
            self.changed_something();
        }
        if !barriers.is_empty() {
            // SAFETY: an open list and live textures.
            unsafe { crate::barstat::rb(&self.list, &barriers) };
        }
    }

    /// Whole-resource overwrite of depth texture `resource` (e.g. `CopyResource`
    /// or full-plane `ClearDepthStencilView`): skips copying stale colour-twin
    /// data into `depth` since every texel is about to be overwritten, and
    /// marks the colour twin behind `depth`.
    pub(crate) fn twin_overwrite(&self, resource: crate::object::This) -> bool {
        if !crate::resource::has_twin(resource) {
            return false;
        }
        let Some(twin) = crate::resource::twin(resource) else {
            return false;
        };
        let Some(depth) = crate::resource::host_copy(resource) else {
            return false;
        };
        self.has_twins.store(true, Ordering::Relaxed);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(&twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        u.behind[0] = Some(false);
        u.late = false;
        u.behind[1] = Some(true);
        drop(twins);
        self.invalidate_twin_for(depth.texture.as_raw() as usize);
        self.changed_something();
        true
    }

    /// A use of title texture `resource` about to be recorded, if it is a
    /// depth texture with a colour twin (false if it is not): of the twin
    /// (`colour`: unordered access) or of the depth texture (depth target,
    /// clear, shader read, copy, resolve), writing it or only reading. The
    /// side used is first brought up to date: by a copy recorded here if
    /// this list wrote the other side since, by the list's prelude if the
    /// list uses the side as it finds it. The twin is left in the
    /// unordered access state; the caller moves the depth texture to the
    /// state its use needs, as for any texture. A twin still ahead when the
    /// list closes is copied then (`twins_to_depth`).
    /// shortcut: every depth target bound for a draw counts as written
    /// (also when the draw only tests), and every unordered access view a
    /// shader names as written; views a shader picks from the heap by a
    /// computed index are not seen here at all.
    pub(crate) fn twin_use(
        &self,
        resource: crate::object::This,
        colour: bool,
        write: bool,
    ) -> bool {
        const UNORDERED_ACCESS: u32 = 0x8;
        // Asked for every texture a draw reads: most have no twin. For non-UAV
        // depth draws, skip lazy twin allocation if no UAV has ever needed one.
        if !colour && !crate::resource::has_twin(resource) {
            return false;
        }
        let Some(twin) = crate::resource::twin(resource) else {
            return false;
        };
        let Some(depth) = crate::resource::host_copy(resource) else {
            return false;
        };
        let side = usize::from(colour);
        // If a single-plane depth twin was just lazily allocated on its first
        // UAV use in a list that ALREADY touched `depth`, copy `depth -> twin`
        // in-list right here (instead of in `plan_prelude` before the depth write).
        let depth_touched_in_list = colour
            && (self
                .states
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&(std::sync::Arc::as_ptr(&depth) as usize))
                || (self.has_enhanced.load(Ordering::Relaxed)
                    && self
                        .enhanced_stated
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|(c, ..)| std::sync::Arc::ptr_eq(c, &depth))));
        self.has_twins.store(true, Ordering::Relaxed);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let u = twins
            .entry(std::sync::Arc::as_ptr(&twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        let was = (u.needs, u.behind, u.writing);
        let copy = match u.behind[side] {
            Some(behind) => behind,
            None if depth_touched_in_list => true,
            None => {
                u.needs[side] = true;
                false
            }
        };
        u.behind[side] = Some(false);
        match (write, colour) {
            // Shaders write the twin when the draw or dispatch runs: what
            // the same one reads of the depth texture is prepared before
            // (`twins_written`).
            (true, true) => u.writing = true,
            (true, false) => u.behind[1] = Some(true),
            (false, _) => {}
        }
        if was != (u.needs, u.behind, u.writing) || copy || colour {
            self.changed_something();
        }
        // shortcut: the depth plane's twin is not drawn into the plane
        // here: the pass sets a pipeline and a target of ours, which a list
        // still recording the title's commands cannot take. This use sees
        // the plane as it was; the pass runs when the list closes
        // (`twins_to_depth`). Counted.
        if copy && !colour && twin.plane.is_some() {
            u.late = true;
            crate::resource::PLANES[2].fetch_add(1, Ordering::Relaxed);
        }
        drop(twins);
        if write {
            self.invalidate_twin_for(depth.texture.as_raw() as usize);
        }
        if copy {
            self.twin_copy(&depth, &twin, colour);
            if colour && let Some(plane) = &twin.plane {
                self.settle(plane, UNORDERED_ACCESS);
            }
        } else if colour {
            if let Some(plane) = &twin.plane {
                self.settle_many(&[(&twin.colour, UNORDERED_ACCESS), (plane, UNORDERED_ACCESS)]);
            } else {
                self.settle(&twin.colour, UNORDERED_ACCESS);
            }
        }
        true
    }

    /// Updates the depth plane and returns its twin to unordered access.
    fn pass_plane(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const DEPTH_WRITE: u32 = 0x10;
        const PIXEL_SHADER_RESOURCE: u32 = 0x80;
        let Some(plane) = &twin.plane else { return };
        self.flush_pending_barriers();
        if depth.is_enhanced() {
            self.keep_enhanced(depth);
            self.settle(plane, PIXEL_SHADER_RESOURCE);
            crate::barriers::around_in_list(
                self,
                depth,
                crate::barriers::ACCESS_DEPTH_STENCIL_WRITE,
                crate::barriers::LAYOUT_DEPTH_STENCIL_WRITE,
                || record_plane_pass(&self.list, &depth.texture, &plane.texture, &twin.plane_views),
            );
            self.pass_state.store(true, Ordering::Relaxed);
            self.settle(plane, UNORDERED_ACCESS);
            return;
        }
        self.settle(depth, DEPTH_WRITE);
        self.settle(plane, PIXEL_SHADER_RESOURCE);
        record_plane_pass(&self.list, &depth.texture, &plane.texture, &twin.plane_views);
        self.pass_state.store(true, Ordering::Relaxed);
        self.settle(plane, UNORDERED_ACCESS);
    }

    /// Records the copy of a depth texture into its colour twin (`colour`)
    /// or of the twin into the depth texture, with the moves to the copy
    /// states. The twin is left in the unordered access state.
    fn twin_copy(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
        colour: bool,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        self.flush_pending_barriers();
        if depth.is_enhanced() {
            self.keep_enhanced(depth);
            let (twin_state, depth_access, depth_layout) = if colour {
                (
                    COPY_DEST,
                    crate::barriers::ACCESS_COPY_SOURCE,
                    crate::barriers::LAYOUT_COPY_SOURCE,
                )
            } else {
                (
                    COPY_SOURCE,
                    crate::barriers::ACCESS_COPY_DEST,
                    crate::barriers::LAYOUT_COPY_DEST,
                )
            };
            self.settle(&twin.colour, twin_state);
            crate::barriers::around_in_list(self, depth, depth_access, depth_layout, || {
                record_twin_copy(&self.list, &depth.texture, twin, colour);
            });
            self.settle(&twin.colour, UNORDERED_ACCESS);
            return;
        }
        let (from, to) = if colour {
            (depth, &twin.colour)
        } else {
            (&twin.colour, depth)
        };
        self.settle_many(&[(from, COPY_SOURCE), (to, COPY_DEST)]);
        record_twin_copy(&self.list, &depth.texture, twin, colour);
        self.settle(&twin.colour, UNORDERED_ACCESS);
    }

    /// Publishes dirty twins to their depth textures for same-list or later reads.
    /// Lightweight boundary reset between consecutive small Direct guest command
    /// lists coalesced into one host command list (`VICTORY_THIN_COALESCE_LISTS`).
    /// Leaves the underlying `ID3D12GraphicsCommandList` and allocator open,
    /// flushes any active mesh-rest / pending writes / dirty depth twins, and
    /// returns `true` if a depth-twin pass clobbered host pipeline/root/heap bindings.
    pub(crate) fn soft_reset_between_lists(&self) -> bool {
        self.leave_mesh();
        self.flush_pending_barriers();
        self.commit_in_list_writes();
        let clobbered = if self.has_twins.load(Ordering::Relaxed) {
            self.twins_to_depth(false)
        } else {
            false
        };
        // `#2095` (`P0-1`, `P0-2`): clear `SyncedTwins` across coalesced guest
        // list boundaries and reset `pass_state` (caller replays guest state).
        self.invalidate_all_twins();
        let had_pass = self.take_pass_state();
        clobbered || had_pass
    }

    /// Closing a list also covers readers that index descriptors dynamically.
    pub(super) fn twins_to_depth(&self, depth_planes_only: bool) -> bool {
        const SHADER_RESOURCE: u32 = 0x40 | 0x80;
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let written: Vec<_> = twins
            .values_mut()
            .filter(|u| (!depth_planes_only || u.twin.plane.is_some()) && (u.behind[0] == Some(true) || u.late))
            .map(|u| {
                // Not copied again if the list copied since the last write
                // and only the depth plane's pass is left.
                let copy = u.behind[0] == Some(true);
                // On a `COMPUTE` list (`self.is_compute`), `pass_plane` cannot run
                // (it records a graphics `OMSetRenderTargets`/`DrawInstanced` pass);
                // leave `u.behind[0] = Some(true)` when `plane.is_some()` so the
                // next `DIRECT` prelude runs `record_plane_pass` after `compute_fence`.
                if self.is_compute && u.twin.plane.is_some() {
                    u.behind[0] = Some(true);
                    u.late = false;
                } else {
                    u.behind[0] = Some(false);
                    u.late = false;
                }
                (u.depth.clone(), u.twin.clone(), copy)
            })
            .collect();
        drop(twins);
        for (depth, twin, copy) in &written {
            if *copy {
                self.twin_copy(depth, twin, false);
            }
            if !self.is_compute {
                self.pass_plane(depth, twin);
            }
            self.settle(depth, SHADER_RESOURCE);
        }
        if !written.is_empty() {
            self.invalidate_all_twins();
        }
        !written.is_empty()
    }

    /// A draw or dispatch being prepared writes title texture `resource`
    /// through unordered access: if it is of a kind copied back
    /// ([`crate::texback`]), the list copies it when it closes.
    pub(crate) fn texture_written(&self, resource: crate::object::This) {
        if !crate::texback::wanted(resource) {
            return;
        }
        self.register_texture_back(resource);
    }

    /// A render-target draw or clear writes title texture `resource`: if it is
    /// a linear 2D render target ([`crate::texback::wanted_linear`]), the list
    /// copies it back into title memory when it closes so CPU readbacks (such
    /// as in-game phone photo capture) see the GPU's pixels instead of
    /// uninitialised zeros.
    pub(crate) fn linear_texture_written(&self, resource: crate::object::This) {
        if !crate::texback::wanted_linear(resource) {
            return;
        }
        self.register_texture_back(resource);
    }

    fn register_texture_back(&self, resource: crate::object::This) {
        let mut deferred = self.deferred();
        // A target whose ticket went stale (the title reused or remapped the
        // memory it tiles into) must be re-registered, or the read-back
        // would be dropped as one of memory the texture no longer holds.
        let existing = deferred
            .back_wanted
            .iter_mut()
            .find(|target| target.owner() == resource as usize);
        match existing {
            Some(entry) if !entry.fresh() => {
                if let Some(target) = crate::texback::Target::new(resource) {
                    *entry = target;
                }
            }
            None => deferred.back_wanted.extend(crate::texback::Target::new(resource)),
            Some(_) => {}
        }
    }

    /// Before the list closes: the textures its shaders wrote that are copied
    /// back go into read-back buffers ([`crate::texback::record`]).
    pub(super) fn textures_back(&self) {
        const COPY_SOURCE: u32 = 0x800;
        let wanted = std::mem::take(&mut self.deferred().back_wanted);
        for target in wanted {
            if target.copy.is_enhanced() {
                let copy = target.copy.clone();
                let mut recorded = None;
                crate::barriers::around_in_list(
                    self,
                    &copy,
                    crate::barriers::ACCESS_COPY_SOURCE,
                    crate::barriers::LAYOUT_COPY_SOURCE,
                    || {
                        recorded = crate::texback::record(&self.list, target);
                    },
                );
                if let Some(back) = recorded {
                    self.deferred().texture_backs.push(back);
                }
                continue;
            }
            self.settle(&target.copy, COPY_SOURCE);
            if let Some(back) = crate::texback::record(&self.list, target) {
                self.deferred().texture_backs.push(back);
            }
        }
    }

    /// Publish depth-plane changes before a later command in this list reads them.
    /// Returns true when the depth pass changed the list's bindings.
    pub(crate) fn twins_written(&self) -> bool {
        if !self.has_twins.load(Ordering::Relaxed) {
            return false;
        }
        let mut depth_planes = false;
        let mut written_depths: Vec<usize> = Vec::new();
        {
            let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
            for u in twins.values_mut().filter(|u| u.writing) {
                u.writing = false;
                u.behind[0] = Some(true);
                depth_planes |= u.twin.plane.is_some();
                written_depths.push(u.depth.texture.as_raw() as usize);
                self.changed_something();
            }
        }
        for depth_raw in written_depths {
            self.invalidate_twin_for(depth_raw);
        }
        if depth_planes {
            let _ = self.twins_to_depth(true);
        }
        depth_planes
    }

    /// For tests: whether the list's read-back wants a *fresh* target for
    /// `resource` — one whose ticket has not gone stale. A stale target is
    /// one the title's memory reuse invalidated, which the list must
    /// re-register on the next write of `resource`.
    #[cfg(test)]
    pub(crate) fn back_wanted_fresh(&self, resource: crate::object::This) -> bool {
        self.deferred()
            .back_wanted
            .iter()
            .any(|t| t.owner() == resource as usize && t.fresh())
    }

    /// For tests: how many texture read-backs the list recorded at its close.
    #[cfg(test)]
    pub(crate) fn texture_back_count(&self) -> usize {
        self.deferred().texture_backs.len()
    }
}

/// Self-contained planned prelude work produced serially by
/// [`HostList::plan_prelude`] and recorded in parallel by
/// [`HostList::record_prelude`].
pub(super) struct PreludePlan {
    pub(super) syncs: Vec<(std::sync::Arc<crate::resource::HostTexture>, std::sync::Arc<crate::resource::Twin>, bool)>,
    pub(super) uploads: Vec<(crate::texture::PreludeUpload, bool)>,
    pub(super) aliasing: Vec<D3D12_RESOURCE_BARRIER>,
    pub(super) to_copy: Vec<D3D12_RESOURCE_BARRIER>,
    pub(super) barriers: Vec<D3D12_RESOURCE_BARRIER>,
    pub(super) enhanced_to_copy: Vec<crate::barriers::Texture>,
    pub(super) enhanced_barriers: Vec<crate::barriers::Texture>,
    pub(super) scatter: Vec<super::fedscatter::ScatterJob>,
    pub(super) _keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
}

// SAFETY: Every borrowed `ID3D12Resource` pointer inside `aliasing`, `to_copy`,
// and `barriers` is kept alive by `syncs`, `uploads`, and `_keep` for the full
// lifetime of `PreludePlan`, and D3D12 COM objects are free-threaded.
unsafe impl Send for PreludePlan {}
// SAFETY: `record_prelude` only reads `&PreludePlan` on one worker per distinct `HostList`.
unsafe impl Sync for PreludePlan {}

/// Lightweight release-mode breakdown of `victory-relay` `READ_BACKS` when `VICTORY_PROF_REFRESH=1`:
/// 0: texback, 1: buffer backs, 2: card_done, 3: own_landed, 4: release_tables+scratch.
pub(super) static RELAY_PROF: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Lightweight release-mode breakdown of `SPLIT[8]` (`finding what to ask`) and
/// `SPLIT[4]` (`card_copies_ms`) when `VICTORY_PROF_REFRESH=1`:
/// 0: copy_spans, 1: cross::plan, 2: card_take(all), 3: send::take,
/// 4: snapped(join), 5: placed_copy, 6: prelude_flight.finish, 7: cross_noncarded+prepare.
pub(super) static SUBMIT_PROF: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

impl HostList {
    /// Serial prelude planning phase: updates shared atomic texture/twin state
    /// in exact submission order and produces a self-contained [`PreludePlan`]
    /// whose D3D12 command list can be recorded in parallel via [`Self::record_prelude`].
    pub(super) fn plan_prelude(
        &self,
        uploads: Vec<(crate::texture::PreludeUpload, bool)>,
    ) -> Option<PreludePlan> {
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let host_state = |state: u32| D3D12_RESOURCE_STATES(state as i32);
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let scatter = if self.has_card_scatter.swap(false, Ordering::AcqRel) {
            std::mem::take(&mut *self.card_const_scatter.lock().unwrap_or_else(|e| e.into_inner()))
        } else {
            Vec::new()
        };
        if twins.is_empty() && uploads.is_empty() && states.is_empty() && scatter.is_empty() {
            return None;
        }
        let mut syncs = Vec::new();
        for u in twins.values() {
            let real = u.twin.behind.load(Ordering::Relaxed);
            let mut behind = [real & 1 != 0, real & 2 != 0];
            for side in [0, 1] {
                if u.needs[side] && behind[side] {
                    syncs.push((u.depth.clone(), u.twin.clone(), side == 1));
                    behind = [false; 2];
                }
            }
            let left = [0, 1].map(|side| u.behind[side].unwrap_or(behind[side]));
            let left = u32::from(left[0]) | (u32::from(left[1]) << 1);
            u.twin.behind.store(left, Ordering::Relaxed);
        }
        drop(twins);
        let mut to_copy = Vec::new();
        let mut barriers = Vec::new();
        let mut enhanced_to_copy = Vec::new();
        let mut enhanced_barriers = Vec::new();
        let mut copying = std::collections::HashMap::new();
        for (depth, twin, colour) in &syncs {
            crate::texture::ahead::listed(depth);
            crate::texture::ahead::listed(&twin.colour);
            let (from, to) = if *colour {
                (depth, &twin.colour)
            } else {
                (&twin.colour, depth)
            };
            for (texture, state) in [(from, COPY_SOURCE), (to, COPY_DEST)] {
                if texture.is_enhanced() {
                    let access = if state == COPY_SOURCE {
                        crate::barriers::ACCESS_COPY_SOURCE
                    } else {
                        crate::barriers::ACCESS_COPY_DEST
                    };
                    crate::barriers::append_bracket(
                        texture,
                        access,
                        &mut enhanced_to_copy,
                        &mut enhanced_barriers,
                    );
                    continue;
                }
                let key = std::sync::Arc::as_ptr(texture) as usize;
                let real = texture.state.load(Ordering::Relaxed);
                copying.insert(key, state);
                if real != state {
                    to_copy.push(transition(
                        &texture.texture,
                        host_state(real),
                        host_state(state),
                    ));
                    if !states.contains_key(&key) {
                        barriers.push(transition(
                            &texture.texture,
                            host_state(state),
                            host_state(real),
                        ));
                    }
                }
            }
        }
        let mut aliasing = Vec::new();
        for (upload, first_upload) in &uploads {
            let copy = &upload.copy;
            crate::texture::ahead::listed(copy);
            if copy.is_enhanced() {
                if *first_upload && crate::pool::is_pooled(&copy.texture) {
                    crate::barriers::append_first_upload_bracket(
                        copy,
                        &mut enhanced_to_copy,
                        &mut enhanced_barriers,
                    );
                } else {
                    crate::barriers::append_bracket(
                        copy,
                        crate::barriers::ACCESS_COPY_DEST,
                        &mut enhanced_to_copy,
                        &mut enhanced_barriers,
                    );
                }
                continue;
            }
            let key = std::sync::Arc::as_ptr(copy) as usize;
            if *first_upload && crate::pool::is_pooled(&copy.texture) {
                aliasing.push(D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                            pResourceBefore: std::mem::ManuallyDrop::new(None),
                            // SAFETY: a borrowed pointer kept live by `plan.uploads`.
                            pResourceAfter: unsafe { std::mem::transmute_copy(&copy.texture) },
                        }),
                    },
                });
            }
            let real = copying.get(&key).copied().unwrap_or_else(|| copy.state.load(Ordering::Relaxed));
            if real != COPY_DEST {
                to_copy.push(transition(&copy.texture, host_state(real), host_state(COPY_DEST)));
                if !states.contains_key(&key) {
                    barriers.push(transition(&copy.texture, host_state(COPY_DEST), host_state(real)));
                }
            }
            copying.insert(key, COPY_DEST);
        }
        let mut keep_textures = Vec::new();
        for (key, (first, last, copy)) in states.iter() {
            crate::texture::ahead::listed(copy);
            let real = copy.state.swap(*last, Ordering::Relaxed);
            let real = if copying.is_empty() { real } else { copying.get(key).copied().unwrap_or(real) };
            if real != *first {
                barriers.push(transition(&copy.texture, host_state(real), host_state(*first)));
                keep_textures.push(copy.clone());
            }
        }
        if barriers.is_empty()
            && syncs.is_empty()
            && uploads.is_empty()
            && aliasing.is_empty()
            && enhanced_to_copy.is_empty()
            && enhanced_barriers.is_empty()
            && scatter.is_empty()
        {
            return None;
        }
        Some(PreludePlan {
            syncs,
            uploads,
            aliasing,
            to_copy,
            barriers,
            enhanced_to_copy,
            enhanced_barriers,
            scatter,
            _keep: keep_textures,
        })
    }

    /// Parallelizable prelude command-list recording phase for a planned [`PreludePlan`].
    pub(super) fn record_prelude(&self, plan: &PreludePlan) -> Option<(ID3D12CommandList, u32)> {
        let mut held = self.prelude.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            let kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop();
            *held = kept.or_else(|| host().and_then(|h| h.make_prelude()).map(|p| (p, now_ms())));
        }
        if held.is_some() {
            self.has_prelude.store(true, Ordering::Release);
        }
        let Some(((allocator, list), made)) = held.as_mut() else {
            fail(format_args!("no host list for a state prelude"));
        };
        let old_alloc = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[1]);
        let (allocator, list) = (&*allocator, &*list);
        // SAFETY: the prelude is not executing; all textures referenced by `plan`
        // are kept alive by `plan._keep`, `plan.syncs`, `plan.uploads`.
        let recorded = unsafe {
            (if old_alloc.is_some() { Ok(()) } else { allocator.Reset() }).and_then(|()| {
                crate::cardmeter::cancel_list(list);
                list.Reset(allocator, None)?;
                drop(old_alloc);
                #[cfg(feature = "diagnostics")]
                let wbi_tok = wbi::begin_standalone(list, || {
                    format!(
                        "prelude(L{}) alias={} to_copy={} syncs={} up={} bar={}",
                        self.wbi_list.load(Ordering::Relaxed),
                        plan.aliasing.len(),
                        plan.to_copy.len(),
                        plan.syncs.len(),
                        plan.uploads.len(),
                        plan.barriers.len(),
                    )
                });
                if !plan.aliasing.is_empty() {
                    crate::barstat::rb(list, &plan.aliasing);
                }
                if !plan.to_copy.is_empty() {
                    crate::barstat::rb(list, &plan.to_copy);
                }
                if !plan.enhanced_to_copy.is_empty() {
                    crate::barriers::record_textures(list, &plan.enhanced_to_copy);
                }
                for (depth, twin, colour) in &plan.syncs {
                    record_twin_copy(list, &depth.texture, twin, *colour);
                }
                for (upload, _) in &plan.uploads {
                    upload.record(list);
                }
                if !plan.barriers.is_empty() {
                    crate::barstat::rb(list, &plan.barriers);
                }
                if !plan.enhanced_barriers.is_empty() {
                    crate::barriers::record_textures(list, &plan.enhanced_barriers);
                }
                if !plan.scatter.is_empty()
                    && let Some(h) = host()
                {
                    super::fedscatter::record(&h.device, list, &plan.scatter, self.is_compute);
                }
                #[cfg(feature = "diagnostics")]
                wbi::end_standalone(list, wbi_tok, "prelude");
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
        list.cast().ok().map(|l| (l, wbi_seq))
    }

    /// Notes what the command about to be recorded does, as a marker
    /// command whose text the list keeps (diagnostics, with device-removed
    /// data on): the report pairs the breadcrumbs' marker commands with the
    /// texts in order and names the commands a fault stopped among.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
        self.note(what, None);
    }

    /// As [`HostList::note_op`], for a copy that reads the host GPU range
    /// `(address, bytes)`: the report places the faulting address in it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
        self.note(what, Some(range));
    }

    /// Hardware RT's builds and dispatches (`hwrt.rs`). dakisback2 marked them
    /// with `WriteBufferImmediate` breadcrumbs of their own (b0cb6ef8, for
    /// vkd3d-proton without DRED); here they are the markers above, so a
    /// device removed under `VICTORY_D3D12_DRED` names them like every other
    /// command.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn gpu_breadcrumb(&self, kind: &'static str, what: &str, args: [u32; 3]) {
        self.note(|| format!("{kind} {what} ({}, {:#x}, {:#x})", args[0], args[1], args[2]), None);
    }

    #[cfg(feature = "diagnostics")]
    fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
        // A timing run stamps and keeps the texts without the markers, so
        // the sums by pipeline need no device-removed data.
        let dred = dred_on();
        if !dred && !timing() && !gpu_times() {
            crate::capture::op(std::ptr::from_ref(self) as usize, what);
            return;
        }
        {
            let started = std::time::Instant::now();
            let at = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
            if let Some((heap, _)) = self.stamps() && at < STAMPS - 1 {
                // SAFETY: an open list and our query heap.
                unsafe { self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
            }
            let what = what();
            crate::capture::op(std::ptr::from_ref(self) as usize, || what.clone());
            if dred {
                let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
                const UNICODE: u32 = 0;
                // SAFETY: an open list; the marker is copied when recorded.
                unsafe {
                    self.list.SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
                };
            }
            self.notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((what, range));
            crate::copystat::add(crate::copystat::C::NoteNs, started.elapsed().as_nanos() as u64);
        }
    }

    /// Whether nothing recorded since the list was opened does any work:
    /// no draw or dispatch (the first keeps its pipeline), no copy, clear,
    /// upload or resolve (they defer a step or move a texture's state), no
    /// bottom-of-pipe write. State set on the list does not count.
    pub(crate) fn untouched(&self) -> bool {
        {
            let deferred = self.deferred();
            if !(deferred.copies.is_empty()
                && deferred.coming_bundle.is_none()
                && deferred.uploads.is_empty()
                && deferred.kept.is_empty()
                && deferred.textures.is_empty()
                && deferred.writes.is_empty()
                && deferred.backs.is_empty()
                && deferred.texture_backs.is_empty())
            {
                return false;
            }
        }
        self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && !self.has_enhanced.load(Ordering::Relaxed)
            && self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Notes an indirect execution, while device-removed data is kept
    /// ([`indirects`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn ran_indirect(&self, pipeline: usize, name: &str, kind: u32, count: u32, user: &[u32]) {
        if dred_on() || dred_light() {
            self.indirects.lock().unwrap_or_else(|e| e.into_inner()).note(pipeline, name, kind, count, user);
        }
    }

    /// Notes a pipeline the list binds.
    pub(crate) fn used_pipeline(&self, name: &str) {
        let track_names = crate::cardmeter::names_on() || {
            #[cfg(feature = "diagnostics")]
            {
                wbi_trace_on()
            }
            #[cfg(not(feature = "diagnostics"))]
            {
                false
            }
        };
        if track_names {
            let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            if !pipelines.contains(name) {
                pipelines.insert(name.to_owned());
            }
        }
        if markers::enabled() {
            if self.marker_open.swap(false, Ordering::Relaxed) {
                markers::end_list(&self.list, true);
            }
            if markers::begin_list(&self.list, name) {
                self.marker_open.store(true, Ordering::Relaxed);
            }
        }
        if crate::cardmeter::pipelines() {
            // The pipeline before it ends here on the card's clock.
            let prev = std::mem::replace(
                &mut *self.pipeline_meter.lock().unwrap_or_else(|e| e.into_inner()),
                crate::cardmeter::Span::NONE,
            );
            crate::cardmeter::end(&self.list, prev);
            *self.pipeline_meter.lock().unwrap_or_else(|e| e.into_inner()) =
                crate::cardmeter::begin_named(&self.list, name);
        }
    }

    /// Binds `pso` on this command list, serializing the first
    /// `SetPipelineState` of each host PSO across concurrent worker threads
    /// (`VICTORY_PSO_FIRST_BIND_LOCK`).
    pub(crate) fn set_pipeline_state(
        &self,
        pipeline: &crate::pipeline::host::HostPipeline,
        pso: &ID3D12PipelineState,
    ) {
        pipeline.first_bind.run(pso.as_raw() as usize, || {
            // SAFETY: open command list and resident PSO kept alive by the caller.
            unsafe { self.list.SetPipelineState(pso) };
        });
    }

    /// The list binds a pipeline: it and its root signature are kept until
    /// the list is reset, and its name noted, the first time only (a kept
    /// object's address names no other).
    pub(crate) fn bind_pipeline(&self, name: &str, pso: &ID3D12PipelineState, root: &ID3D12RootSignature) {
        let first_bind = {
            let mut deferred = self.deferred();
            let first = deferred.bound.insert(pso.as_raw() as usize);
            if first {
                deferred.kept.push(pso.clone().into());
                if deferred.bound.insert(root.as_raw() as usize) {
                    deferred.kept.push(root.clone().into());
                }
            }
            first
        };
        if first_bind || crate::cardmeter::pipelines() || markers::enabled() {
            self.used_pipeline(name);
        }
        #[cfg(feature = "diagnostics")]
        self.wbi_point(|| format!("bind {name}"));
    }

    #[cfg(feature = "diagnostics")]
    fn wbi_ensure_list(&self) -> u32 {
        if !wbi_trace_on() {
            return 0;
        }
        let cur = self.wbi_list.load(Ordering::Acquire);
        if cur != 0 {
            return cur;
        }
        let seq = wbi::alloc_and_begin_list(&self.list);
        if seq == 0 {
            return 0;
        }
        match self.wbi_list.compare_exchange(0, seq, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => seq,
            Err(existing) => existing,
        }
    }

    /// Emits a `WriteBufferImmediate` `MARKER_IN` before a tracked GPU operation
    /// and returns its sequence token (`0` when `VICTORY_WBI_TRACE` is off).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn wbi_begin(&self, label: impl FnOnce() -> String) -> u32 {
        if !wbi_trace_on() {
            return 0;
        }
        let list_seq = self.wbi_ensure_list();
        let text = label();
        if wbi_sync_on() {
            const MAX_LIST_OPS: usize = 512;
            let mut ops = self.wbi_ops.lock().unwrap_or_else(|e| e.into_inner());
            if ops.len() < MAX_LIST_OPS {
                ops.push(text.clone());
            } else if ops.len() == MAX_LIST_OPS {
                ops.push("...(truncated)".to_owned());
            }
        }
        wbi::begin_op(&self.list, list_seq, || text)
    }

    /// Emits a `WriteBufferImmediate` `MARKER_OUT` after the matching [`HostList::wbi_begin`].
    #[cfg(feature = "diagnostics")]
    pub(crate) fn wbi_end(&self, op_seq: u32) {
        if op_seq != 0 {
            wbi::end_op(&self.list, op_seq);
        }
    }

    /// Marks an instantaneous breadcrumb event (such as pipeline bind) via
    /// paired `MARKER_IN`/`MARKER_OUT` around nothing.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn wbi_point(&self, label: impl FnOnce() -> String) {
        let op_seq = self.wbi_begin(label);
        self.wbi_end(op_seq);
    }

    #[cfg(feature = "diagnostics")]
    fn wbi_close(&self) {
        if !wbi_trace_on() {
            return;
        }
        let list_seq = self.wbi_list.load(Ordering::Acquire);
        if list_seq != 0 {
            let pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            wbi::record_list_end(&self.list, list_seq, &pipelines, || {
                let d = self.deferred();
                format!(
                    "non-draw(copies={},ups={},baks={},writes={})",
                    d.copies.len(),
                    d.uploads.len(),
                    d.backs.len() + d.texture_backs.len(),
                    d.writes.len(),
                )
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_len(&self) -> usize {
        self.deferred().kept.len()
    }

    pub(super) fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies `len` bytes from `src` to `dst` when the list is submitted.
    pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize) {
        let mut deferred = self.deferred();
        let copy_dst = dst as usize;
        deferred.placed_written.retain(|(a, b, _)| *b <= copy_dst || *a >= copy_dst.saturating_add(len));
        COPIES_JOINED[0].fetch_add(1, Ordering::Relaxed);
        // A copy that goes on where the one recorded just before it ended,
        // source and destination both: with `join_copies` the two are one
        // step.
        if let Some(Step::Copy(d, s, n)) = deferred.copies.last_mut()
            && continues((*d, *s, *n), (dst as usize, src as usize, len))
        {
            COPIES_JOINED[1].fetch_add(1, Ordering::Relaxed);
            if join_copies() {
                *n += len;
                return;
            }
        }
        deferred
            .copies
            .push(Step::Copy(dst as usize, src as usize, len));
        deferred.title_written();
        self.bump_refresh_gen();
        self.bump_write_epoch();
        self.changed_something();
    }

    /// Copies `len` bytes of title memory at `src` into the list's upload
    /// memory at `dst` when the list is submitted.
    pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize) {
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src as usize, len, None));
    }

    /// The host address of `len` bytes of scratch memory that hold the title
    /// memory at `src` as of the list's submission: one fill for every ask
    /// until the list next writes title memory.
    pub(crate) fn fill_scratch(&self, src: *const u8, len: u64) -> Option<u64> {
        let key = (src as usize, len as usize);
        let known = {
            let deferred = self.deferred();
            deferred
                .filled_held
                .get(&key)
                .map(|&(_, gpu)| gpu)
                .or_else(|| deferred.filled.get(&key).copied())
        };
        if known.is_some() {
            return known;
        }
        if card_steps::stage() > 0
            && scratch_shared()
            && let Some(gpu) = self.fill_scratch_shared(key, src, len)
        {
            return Some(gpu);
        }
        let (gpu, to) = self.scratch(len)?;
        self.defer_fill(to, src, len as usize);
        self.deferred().filled.insert(key, gpu);
        Some(gpu)
    }

    pub(super) fn fill_scratch_shared(&self, key: (usize, usize), src: *const u8, len: u64) -> Option<u64> {
        let aligned = len.max(1).next_multiple_of(256);
        if aligned <= SCRATCH_CHUNK {
            let mut deferred = self.deferred();
            let need_new = !deferred
                .active_shared
                .as_ref()
                .is_some_and(|(_, _, _, cap, used)| *used + aligned <= *cap);
            if need_new {
                let (buffer, base_gpu, base_ptr, cap) = self.scratch_take_shared_chunk(aligned)?;
                let chunk_idx = deferred.shared_chunks.len() as u32;
                deferred.shared_chunks.push(buffer);
                deferred.active_shared = Some((chunk_idx, base_gpu, base_ptr, cap, 0));
            }
            let (chunk_idx, base_gpu, base_ptr, _, used) = deferred.active_shared.as_mut().unwrap();
            let cidx = *chunk_idx;
            let at = *used;
            *used += aligned;
            let gpu = *base_gpu + at;
            let to = *base_ptr + at as usize;
            let fill = card_steps::FillTo::SharedChunk(cidx, at);
            deferred.copies.push(Step::Fill(to, src as usize, len as usize, Some(fill)));
            deferred.filled_held.insert(key, (cidx, gpu));
            return Some(gpu);
        }
        let (buffer, gpu, at, to) = self.scratch_alloc_from(&self.shared_scratch, len, true)?;
        let buffer = buffer.expect("need_buffer");
        let mut deferred = self.deferred();
        let cidx = deferred.shared_chunks.len() as u32;
        deferred.shared_chunks.push(buffer);
        let fill = card_steps::FillTo::SharedChunk(cidx, at);
        deferred.copies.push(Step::Fill(to as usize, src as usize, len as usize, Some(fill)));
        deferred.filled_held.insert(key, (cidx, gpu));
        Some(gpu)
    }

    /// Scratch memory that holds the `len` bytes of title memory at `src` as
    /// of the list's submission, for the constant view in `slot` (a title
    /// heap's address, and the slot): borrows the cached `ID3D12Resource`
    /// directly on `filled_held` hits and invokes `use_it` before caching on
    /// misses to eliminate redundant `deferred()` lock acquisitions and COM
    /// `AddRef`/`Release` pairs on repeated and cold table CBVs.
    /// Returns `None` on allocation failure, `Some(Some((gpu, res_raw)))` when
    /// the CBV is backed by `deferred.filled_held` (safe to cache for the
    /// lifetime of the current `refresh_gen`), or `Some(None)` on transient
    /// unshared scratch.
    pub(crate) fn with_constants_held(
        &self,
        src: *const u8,
        len: u64,
        slot: (usize, u32),
        use_it: impl FnOnce(&ID3D12Resource, u64),
    ) -> Option<Option<(u64, usize)>> {
        let key = (src as usize, len as usize);
        let shared = card_steps::stage() > 0 && scratch_shared();
        let aligned = len.max(1).next_multiple_of(256);
        if shared && aligned <= SCRATCH_CHUNK {
            let mut deferred = self.deferred();
            if let Some(&(cidx, g)) = deferred.filled_held.get(&key) {
                let buffer = &deferred.shared_chunks[cidx as usize];
                let res_raw = windows::core::Interface::as_raw(buffer) as usize;
                use_it(buffer, g);
                return Some(Some((g, res_raw)));
            }
            let need_new = !deferred
                .active_shared
                .as_ref()
                .is_some_and(|(_, _, _, cap, used)| *used + aligned <= *cap);
            if need_new {
                let (buffer, base_gpu, base_ptr, cap) = self.scratch_take_shared_chunk(aligned)?;
                let chunk_idx = deferred.shared_chunks.len() as u32;
                deferred.shared_chunks.push(buffer);
                deferred.active_shared = Some((chunk_idx, base_gpu, base_ptr, cap, 0));
            }
            let (chunk_idx, base_gpu, base_ptr, _, used) = deferred.active_shared.as_mut().unwrap();
            let cidx = *chunk_idx;
            let at = *used;
            *used += aligned;
            let gpu = *base_gpu + at;
            let to = *base_ptr + at as usize;
            let res_raw = {
                let buffer = &deferred.shared_chunks[cidx as usize];
                let res_raw = windows::core::Interface::as_raw(buffer) as usize;
                use_it(buffer, gpu);
                res_raw
            };
            deferred.copies.push(Step::Fill(
                to,
                src as usize,
                len as usize,
                Some(card_steps::FillTo::SharedChunk(cidx, at)),
            ));
            deferred.filled_held.insert(key, (cidx, gpu));
            return Some(Some((gpu, res_raw)));
        }
        {
            let deferred = self.deferred();
            if let Some(&(cidx, g)) = deferred.filled_held.get(&key) {
                let buffer = &deferred.shared_chunks[cidx as usize];
                let res_raw = windows::core::Interface::as_raw(buffer) as usize;
                use_it(buffer, g);
                return Some(Some((g, res_raw)));
            }
        }
        if shared {
            let (buffer, gpu, at, to) = self.scratch_alloc_from(&self.shared_scratch, len, true)?;
            let buffer = buffer.expect("need_buffer");
            let res_raw = windows::core::Interface::as_raw(&buffer) as usize;
            use_it(&buffer, gpu);
            let mut deferred = self.deferred();
            let cidx = deferred.shared_chunks.len() as u32;
            deferred.shared_chunks.push(buffer);
            let fill = card_steps::FillTo::SharedChunk(cidx, at);
            deferred
                .copies
                .push(Step::Fill(to as usize, src as usize, len as usize, Some(fill)));
            deferred.filled_held.insert(key, (cidx, gpu));
            return Some(Some((gpu, res_raw)));
        }
        let (buffer, gpu, to) = self.scratch_held(len)?;
        use_it(&buffer, gpu);
        self.defer_constants(to, src, len as usize, slot);
        Some(None)
    }

    /// As [`HostList::defer_fill`], for upload memory that only `slot` (a
    /// title heap's address, and the slot) shows.
    fn defer_constants(&self, dst: *mut u8, src: *const u8, len: usize, slot: (usize, u32)) {
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src as usize, len, Some(card_steps::FillTo::Slot(slot.0, slot.1))));
    }

    /// As [`HostList::defer_fill`], for the beginning of a buffer
    /// [`HostList::upload`] made.
    pub(crate) fn defer_fill_buffer(&self, buffer: &ID3D12Resource, dst: *mut u8, src: *const u8, len: usize) {
        let to = (card_steps::stage() > 1).then(|| card_steps::FillTo::Buffer(buffer.clone(), 0));
        self.deferred().copies.push(Step::Fill(dst as usize, src as usize, len, to));
    }

    /// Brings `[address, address + len)` of a buffer's host copy up to date
    /// when the list is submitted (once per range until a title copy
    /// intervenes), keeping the copy alive until the list is reset.
    /// When an earlier command in this same open list already wrote overlapping
    /// title memory through a *different* host copy (`in_list_writes`), records
    /// an inline GPU-to-GPU copy (`writer.buffer -> shadow.buffer`) right now
    /// so the upcoming consumer sees the latest GPU output.
    /// Stages `len` bytes from `shadow.buffer` at `offset` into a 256B-aligned
    /// slot in the list's device-local [`super::card_const::CardConstPool`] via
    /// an in-list `CopyBufferRegion` bracketed by scoped `D3D12_BUFFER_BARRIER`
    /// (`7e11294` / `17b0a51`). Cached by host D3D12 GPU VA (`shadow.gpu(...)`)
    /// and invalidated by [`Self::invalidate_card_const_range`] (`v0.7.3`).
    pub(crate) fn card_constants_at(
        &self,
        shadow: &std::sync::Arc<crate::host::Shadow>,
        offset: u64,
        len: u32,
    ) -> Option<u64> {
        self.stage_card_const(shadow, offset, len, false)
    }

    /// Stages `len` bytes from `shadow.buffer` at `offset` into a 256B-aligned,
    /// tail-zero-padded slot in [`super::card_const::CardConstPool`] for a
    /// promoted raw/structured SRV.
    pub(crate) fn card_srv_padded(
        &self,
        shadow: &std::sync::Arc<crate::host::Shadow>,
        offset: u64,
        len: u32,
    ) -> Option<u64> {
        self.stage_card_const(shadow, offset, len, true)
    }

    fn stage_card_const(
        &self,
        shadow: &std::sync::Arc<crate::host::Shadow>,
        offset: u64,
        len: u32,
        for_srv: bool,
    ) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let (start, shadow_size) = shadow.span();
        if offset >= shadow_size {
            return None;
        }
        let copy_len = u64::from(len).min(shadow_size - offset) as u32;
        if copy_len == 0 {
            return None;
        }
        let title_addr = start.checked_add(offset)?;
        let src_gpu = shadow.gpu(title_addr);
        {
            let pool = self.card_const.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = pool.lookup(src_gpu, len, for_srv) {
                return Some(cached);
            }
        }
        let h = host()?;
        let padded = len.max(256).next_multiple_of(256);
        let (dst_buf, dst_off, dst_gpu) = {
            let mut pool = self.card_const.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = pool.lookup(src_gpu, len, for_srv) {
                return Some(cached);
            }
            let (buf, off, va) = pool.alloc(&h.device, padded)?;
            pool.insert(src_gpu, len, padded, for_srv, va);
            (buf, off, va)
        };
        self.has_card_const.store(true, Ordering::Relaxed);
        shadow.refresh(self, title_addr, u64::from(copy_len));
        self.keep(&shadow.buffer);
        self.keep(&dst_buf);
        self.flush_pending_barriers();
        let list7 = self.enhanced_list7();
        crate::barriers::buffer_barrier(
            &self.list,
            list7,
            &shadow.buffer,
            crate::barriers::SYNC_ALL_SHADING | crate::barriers::SYNC_COPY,
            crate::barriers::SYNC_COPY,
            // D3D12 forbids combining two write access bits (`UAV | COPY_DEST`)
            // on a `D3D12_BUFFER_BARRIER`; `ACCESS_COMMON` covers both legally.
            crate::barriers::ACCESS_COMMON,
            crate::barriers::ACCESS_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COMMON,
            self.is_compute,
        );
        // SAFETY: `self.list` is open; `shadow.buffer` and `dst_buf` are kept live
        // on `self` and `[offset..offset+copy_len]` / `[dst_off..dst_off+padded]`
        // are bounds-checked above.
        unsafe {
            self.list.CopyBufferRegion(
                &dst_buf,
                dst_off,
                &shadow.buffer,
                offset,
                u64::from(copy_len),
            );
            if padded > copy_len {
                super::card_const::zero_tail(
                    &h.device,
                    &self.list,
                    &dst_buf,
                    dst_off + u64::from(copy_len),
                    u64::from(padded - copy_len),
                );
            }
        }
        let after_access = if for_srv {
            crate::barriers::ACCESS_SHADER_RESOURCE
        } else {
            crate::barriers::ACCESS_CONSTANT_BUFFER
        };
        crate::barriers::buffer_barrier(
            &self.list,
            list7,
            &dst_buf,
            crate::barriers::SYNC_COPY,
            crate::barriers::SYNC_ALL_SHADING,
            crate::barriers::ACCESS_COPY_DEST,
            after_access,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
            self.is_compute,
        );
        Some(dst_gpu)
    }

    /// Schedules a prelude `fedscatter` snapshot from `shadow.buffer` at
    /// `offset` (`len` bytes) into a 256B-aligned slot in
    /// [`super::card_const::CardConstPool`]. Calls `shadow.refresh(...)` at
    /// record time so `Shadow::buffer` is up-to-date in VRAM before the prelude
    /// runs (strictly `Shadow`-backed, zero `heapfeed`). Falls back to an
    /// in-list copy (`stage_card_const`) whenever an earlier write in the same
    /// list overlaps `[title_addr, title_addr + copy_len)` so the copy never
    /// runs before the same-list sync.
    pub(crate) fn prelude_card_snapshot(
        &self,
        shadow: &std::sync::Arc<crate::host::Shadow>,
        offset: u64,
        len: u32,
    ) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let (start, shadow_size) = shadow.span();
        if offset >= shadow_size {
            return None;
        }
        let copy_len = u64::from(len).min(shadow_size - offset) as u32;
        if copy_len == 0 {
            return None;
        }
        let title_addr = start.checked_add(offset)?;
        if cross::same_list_sync_on() {
            let r_lo = title_addr as usize;
            let r_hi = r_lo.saturating_add(copy_len as usize);
            let ptr = std::sync::Arc::as_ptr(shadow) as usize;
            let overlaps = {
                let deferred = self.deferred();
                !deferred.in_list_writes.is_empty()
                    && deferred
                        .in_list_writes_bounds
                        .is_some_and(|(w_lo, w_hi)| r_lo < w_hi && r_hi > w_lo)
                    && !cross::resolve_same_list_writes(ptr, r_lo, r_hi, &deferred.in_list_writes)
                        .is_empty()
            };
            if overlaps {
                return self.stage_card_const(shadow, offset, len, false);
            }
        }
        let src_gpu = shadow.gpu(title_addr);
        {
            let pool = self.card_const.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = pool.lookup(src_gpu, len, false) {
                return Some(cached);
            }
        }
        let h = host()?;
        let padded = len.max(256).next_multiple_of(256);
        let (dst_buf, dst_off, dst_gpu) = {
            let mut pool = self.card_const.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = pool.lookup(src_gpu, len, false) {
                return Some(cached);
            }
            let (buf, off, va) = pool.alloc(&h.device, padded)?;
            pool.insert(src_gpu, len, padded, false, va);
            (buf, off, va)
        };
        shadow.refresh(self, title_addr, u64::from(copy_len));
        self.keep(&shadow.buffer);
        self.keep(&dst_buf);
        self.card_const_scatter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(super::fedscatter::ScatterJob {
                src: shadow.buffer.clone(),
                src_offset: offset,
                dst: dst_buf,
                dst_offset: dst_off,
                len: copy_len,
                padded,
            });
        self.has_card_const.store(true, Ordering::Relaxed);
        self.has_card_scatter.store(true, Ordering::Release);
        Some(dst_gpu)
    }

    /// Invalidates all cached [`super::card_const::CardConstPool`] entries
    /// overlapping `[gpu, gpu + len)` (`v0.7.3`).
    pub(crate) fn invalidate_card_const_range(&self, gpu: u64, len: u64) {
        if len == 0 || !self.has_card_const.load(Ordering::Relaxed) {
            return;
        }
        self.card_const
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_range(gpu, len);
    }

    /// Returns `true` iff this open command list has already committed a GPU
    /// write overlapping `[address, address + len)` (`#2070` / `#2075`).
    /// Fast-exits with a single atomic load when no in-list writes exist and
    /// checks the bounding box `in_list_writes_bounds` before scanning spans.
    pub(crate) fn has_in_list_write_overlap(&self, address: usize, len: usize) -> bool {
        if len == 0 || !self.has_in_list_writes.load(Ordering::Acquire) {
            return false;
        }
        let r_lo = address;
        let r_hi = address.saturating_add(len);
        let deferred = self.deferred();
        if !deferred
            .in_list_writes_bounds
            .is_some_and(|(w_lo, w_hi)| r_lo < w_hi && r_hi > w_lo)
        {
            return false;
        }
        deferred
            .in_list_writes
            .iter()
            .any(|(_, w_lo, w_hi, _)| r_lo < *w_hi && *w_lo < r_hi)
    }

    pub(crate) fn defer_refresh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        #[derive(Clone, Copy, Default)]
        struct RefreshCacheEntry {
            list: usize,
            epoch: u64,
            shadow: usize,
            lo: usize,
            hi: usize,
        }
        thread_local! {
            static DEFER_REFRESH_SHADOW_TLS: [std::cell::Cell<RefreshCacheEntry>; 64] =
                const { [const { std::cell::Cell::new(RefreshCacheEntry { list: 0, epoch: 0, shadow: 0, lo: 0, hi: 0 }) }; 64] };
            static DEFER_REFRESH_TLS: [std::cell::Cell<RefreshCacheEntry>; 1024] =
                const { [const { std::cell::Cell::new(RefreshCacheEntry { list: 0, epoch: 0, shadow: 0, lo: 0, hi: 0 }) }; 1024] };
        }
        let ptr = std::sync::Arc::as_ptr(shadow) as usize;
        let end = address.saturating_add(len);
        let list_ptr = std::ptr::from_ref(self) as usize;
        let rgen = self.refresh_gen.load(Ordering::Acquire);
        // Fast per-shadow whole-span cache: catches repeated sub-reads across
        // different 64 KiB offsets of the same already-refreshed shadow buffer
        // without locking `self.deferred()` or probing `refreshed_last`.
        let shadow_slot = ((ptr >> 6) ^ (ptr >> 15)) & 63;
        let shadow_hit = DEFER_REFRESH_SHADOW_TLS.with(|arr| {
            let e = arr[shadow_slot].get();
            e.list == list_ptr && e.epoch == rgen && e.shadow == ptr && address >= e.lo && end <= e.hi
        });
        if shadow_hit {
            return;
        }
        // Hash both shadow pointer and 64 KiB block so distinct offsets inside a
        // giant ring buffer / 64 MiB loose window never thrash the same TLS slot.
        let block = address >> 16;
        let slot = ((ptr >> 6) ^ (ptr >> 16) ^ block ^ (block >> 10)) & 1023;
        let tls_hit = DEFER_REFRESH_TLS.with(|arr| {
            let e = arr[slot].get();
            e.list == list_ptr && e.epoch == rgen && e.shadow == ptr && address >= e.lo && end <= e.hi
        });
        if tls_hit {
            return;
        }
        let cache_store_at = |epoch: u64, lo: usize, hi: usize| {
            let entry = RefreshCacheEntry { list: list_ptr, epoch, shadow: ptr, lo, hi };
            DEFER_REFRESH_TLS.with(|arr| {
                arr[slot].set(entry);
            });
            DEFER_REFRESH_SHADOW_TLS.with(|arr| {
                let prev = arr[shadow_slot].get();
                if prev.list != list_ptr
                    || prev.epoch != epoch
                    || prev.shadow != ptr
                    || hi.saturating_sub(lo) >= prev.hi.saturating_sub(prev.lo)
                {
                    arr[shadow_slot].set(entry);
                }
            });
        };
        let cache_store = |lo: usize, hi: usize| cache_store_at(rgen, lo, hi);
        let track_sync = len > 0 && cross::same_list_sync_on() && !shadow.in_place() && shadow.is_backed();
        let to_sync = {
            let mut deferred = self.deferred();
            let no_in_list_writes = deferred.in_list_writes.is_empty();
            let has_in_list_writes = track_sync && !no_in_list_writes;
            // Fast path: when no same-list GPU writes exist yet and `refreshed_last`
            // already covers (or abuts/overlaps, or with `coalesce_shadow_refresh_on()`
            // is any offset of the same shadow with no intervening write/copy/run)
            // `[address, end)`, both `copies` and `refreshed_bounds` are updated under
            // a single lock acquisition without cloning `Arc<Shadow>`.
            if !has_in_list_writes
                && let Some(&idx) = deferred.refreshed_last.get(&ptr)
                && let Some(Step::Refresh(_, prev_addr, prev_len)) = deferred.copies.get_mut(idx)
            {
                let prev_end = prev_addr.saturating_add(*prev_len);
                if address >= *prev_addr && end <= prev_end {
                    cache_store(if no_in_list_writes { *prev_addr } else { address }, if no_in_list_writes { prev_end } else { end });
                    return;
                }
                if (address <= prev_end && end >= *prev_addr)
                    || (no_in_list_writes && coalesce_shadow_refresh_on())
                {
                    let new_addr = (*prev_addr).min(address);
                    let new_end = prev_end.max(end);
                    *prev_addr = new_addr;
                    *prev_len = new_end - new_addr;
                    if track_sync {
                        let (s_start, s_len) = shadow.span();
                        let r_lo = new_addr.max(s_start as usize);
                        let r_hi = new_end.min((s_start + s_len) as usize);
                        if r_lo < r_hi {
                            deferred
                                .refreshed_bounds
                                .entry(ptr)
                                .and_modify(|b| {
                                    b.0 = b.0.min(r_lo);
                                    b.1 = b.1.max(r_hi);
                                })
                                .or_insert((r_lo, r_hi));
                        }
                    }
                    cache_store(if no_in_list_writes { new_addr } else { address }, if no_in_list_writes { new_end } else { end });
                    return;
                }
            }
            if track_sync {
                let (s_start, s_len) = shadow.span();
                let r_lo = address.max(s_start as usize);
                let r_hi = end.min((s_start + s_len) as usize);
                if r_lo < r_hi {
                    deferred
                        .refreshed_bounds
                        .entry(ptr)
                        .and_modify(|b| {
                            b.0 = b.0.min(r_lo);
                            b.1 = b.1.max(r_hi);
                        })
                        .or_insert((r_lo, r_hi));
                }
                let overlaps_bbox = has_in_list_writes
                    && r_lo < r_hi
                    && deferred
                        .in_list_writes_bounds
                        .is_some_and(|(w_lo, w_hi)| r_lo < w_hi && r_hi > w_lo);
                if overlaps_bbox {
                    let resolved = cross::resolve_same_list_writes(ptr, r_lo, r_hi, &deferred.in_list_writes);
                    let mut needed = Vec::new();
                    for (writer, lo, hi, seq) in resolved {
                        let sync_key = (ptr, lo, hi);
                        let already = deferred.in_list_synced.get(&sync_key).copied().unwrap_or(0);
                        if seq > already {
                            deferred.in_list_synced.insert(sync_key, seq);
                            deferred.kept.push(windows::core::IUnknown::from(writer.buffer.clone()));
                            needed.push((writer, lo, hi, seq));
                        }
                    }
                    if !needed.is_empty() {
                        deferred.kept.push(windows::core::IUnknown::from(shadow.buffer.clone()));
                        needed
                    } else {
                        Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
                        // Safe under `rgen`: `commit_in_list_writes` bumps `refresh_gen` on
                        // every new write, and `[address, end)` is now verified & recorded
                        // in `refreshed_bounds` + `copies`.
                        cache_store(address, end);
                        return;
                    }
                } else {
                    let (c_lo, c_hi) = Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
                    cache_store(
                        if no_in_list_writes { c_lo } else { address },
                        if no_in_list_writes { c_hi } else { end },
                    );
                    return;
                }
            } else {
                let (c_lo, c_hi) = Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
                cache_store(
                    if no_in_list_writes { c_lo } else { address },
                    if no_in_list_writes { c_hi } else { end },
                );
                return;
            }
        };
        let (ops, _) = cross::record_same_list_sync(self, shadow, &to_sync);
        if ops > 0 {
            // Force subsequent re-binds of the same UAV table/descriptor to
            // re-declare writes so a later write to the same writer shadow
            // will re-sync on the next read.
            self.changed_something();
        }
        let mut deferred = self.deferred();
        Self::record_refresh_step(&mut deferred, shadow, ptr, address, len, end);
        let post_rgen = self.refresh_gen.load(Ordering::Acquire);
        cache_store_at(post_rgen, address, end);
    }

    #[inline]
    fn record_refresh_step(
        deferred: &mut Deferred,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        ptr: usize,
        address: usize,
        len: usize,
        end: usize,
    ) -> (usize, usize) {
        if let Some(&idx) = deferred.refreshed_last.get(&ptr)
            && let Some(Step::Refresh(_, prev_addr, prev_len)) = deferred.copies.get_mut(idx)
        {
            let prev_end = prev_addr.saturating_add(*prev_len);
            if address >= *prev_addr && end <= prev_end {
                return (*prev_addr, prev_end);
            }
            if address <= prev_end && end >= *prev_addr {
                let new_addr = (*prev_addr).min(address);
                let new_end = prev_end.max(end);
                *prev_addr = new_addr;
                *prev_len = new_end - new_addr;
                return (new_addr, new_end);
            }
        }
        let key = (ptr, address, len);
        if deferred.refreshed.insert(key) {
            let idx = deferred.copies.len();
            deferred
                .copies
                .push(Step::Refresh(shadow.clone(), address, len));
            deferred.refreshed_last.insert(ptr, idx);
        }
        (address, end)
    }

    /// Notes a shader UAV write declared while binding a Draw/Dispatch command
    /// that has not yet been recorded onto `self.list`. Call
    /// [`HostList::commit_in_list_writes`] right after the command is recorded,
    /// or [`HostList::discard_pending_writes`] if the command is dropped.
    pub(crate) fn note_pending_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        if len == 0 || !cross::same_list_sync_on() || shadow.in_place() || !shadow.is_backed() {
            return;
        }
        let (s_start, s_len) = shadow.span();
        let lo = address.max(s_start as usize);
        let hi = address.saturating_add(len).min((s_start + s_len) as usize);
        if lo >= hi {
            return;
        }
        let mut deferred = self.deferred();
        if let Some((prev, p_lo, p_hi)) = deferred.pending_list_writes.last_mut()
            && std::sync::Arc::ptr_eq(prev, shadow)
            && lo <= *p_hi
            && hi >= *p_lo
        {
            *p_lo = (*p_lo).min(lo);
            *p_hi = (*p_hi).max(hi);
            self.has_pending_writes.store(true, Ordering::Relaxed);
            return;
        }
        deferred.pending_list_writes.push((shadow.clone(), lo, hi));
        self.has_pending_writes.store(true, Ordering::Relaxed);
    }

    /// Drops shader writes collected for a command that was not recorded.
    pub(crate) fn discard_pending_writes(&self) {
        if !self.has_pending_writes.load(Ordering::Relaxed) {
            return;
        }
        self.has_pending_writes.store(false, Ordering::Relaxed);
        let mut deferred = self.deferred();
        if !deferred.pending_list_writes.is_empty() {
            deferred.pending_list_writes.clear();
        }
    }

    /// Commits a GPU write that has already been recorded onto `self.list`
    /// (such as `place_copy` or HWRT postbuild `CopyBufferRegion`).
    pub(crate) fn note_committed_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        self.note_pending_write(shadow, address, len);
        self.commit_in_list_writes();
    }

    /// Promotes `pending_list_writes` into `in_list_writes` after the GPU
    /// command that performs them has been recorded. If any *different* shadow
    /// previously refreshed in this list overlaps the newly written span, its
    /// refresh/descriptor read caches are invalidated so the next read triggers
    /// inline same-list GPU forwarding.
    pub(crate) fn commit_in_list_writes(&self) {
        if !cross::same_list_sync_on() || !self.has_pending_writes.load(Ordering::Relaxed) {
            return;
        }
        self.has_pending_writes.store(false, Ordering::Relaxed);
        let invalidated = {
            let mut deferred = self.deferred();
            if deferred.pending_list_writes.is_empty() {
                return;
            }
            let pending = std::mem::take(&mut deferred.pending_list_writes);
            deferred.in_list_write_seq = deferred.in_list_write_seq.saturating_add(1);
            let seq = deferred.in_list_write_seq;
            let mut hit_readers: Vec<usize> = Vec::new();
            for (writer, lo, hi) in pending {
                let w_ptr = std::sync::Arc::as_ptr(&writer) as usize;
                for (&r_ptr, &(r_lo, r_hi)) in &deferred.refreshed_bounds {
                    if r_ptr != w_ptr && r_lo < hi && r_hi > lo && !hit_readers.contains(&r_ptr) {
                        hit_readers.push(r_ptr);
                    }
                }
                deferred.in_list_writes_bounds = Some(match deferred.in_list_writes_bounds {
                    Some((b_lo, b_hi)) => (b_lo.min(lo), b_hi.max(hi)),
                    None => (lo, hi),
                });
                if let Some((prev, p_lo, p_hi, p_seq)) = deferred.in_list_writes.last_mut()
                    && std::sync::Arc::ptr_eq(prev, &writer)
                    && *p_seq == seq
                    && lo <= *p_hi
                    && hi >= *p_lo
                {
                    *p_lo = (*p_lo).min(lo);
                    *p_hi = (*p_hi).max(hi);
                } else {
                    deferred.in_list_writes.push((writer, lo, hi, seq));
                }
            }
            if !deferred.in_list_writes.is_empty() {
                self.has_in_list_writes.store(true, Ordering::Release);
            }
            if !hit_readers.is_empty() {
                // Only bump `refresh_gen` when a previously refreshed shadow
                // actually overlapped a newly committed GPU write: every
                // `track_sync` entry in `DEFER_REFRESH_TLS` is already recorded
                // in `deferred.refreshed_bounds`, so disjoint UAV dispatches
                // (~1,300/f) no longer wipe `DEFER_REFRESH_TLS` and `list_cbv_cache`.
                self.bump_refresh_gen();
                for &r_ptr in &hit_readers {
                    deferred.refreshed_last.remove(&r_ptr);
                }
                deferred.refreshed.retain(|&(p, ..)| !hit_readers.contains(&p));
                true
            } else {
                false
            }
        };
        if invalidated {
            self.bump_write_epoch();
            self.changed_something();
        }
    }

    /// Shaders of the list write `[address, address + len)` of a buffer's
    /// host copy: copied back into title memory once the list has run.
    /// Declared once until the list next writes title memory (but with
    /// `VICTORY_DECLARE_ONCE=0`): the dispatches of a frame declared the
    /// same ranges thousands of times, each a step of its own.
    pub(crate) fn defer_gpu_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let mut deferred = self.deferred();
        if let Some(log) = &mut deferred.batch_writes {
            log.note(address as u64, len as u64);
            if len > 0 {
                self.batch_write_state.store(2, Ordering::Relaxed);
            }
        }
        let ptr = std::sync::Arc::as_ptr(shadow) as usize;
        if deferred.refreshed_last.remove(&ptr).is_some() {
            self.bump_refresh_gen();
        }
        deferred.declare_write(shadow, address, len, false);
    }

    /// Shaders of the list write `[address, address + len)` into a write-combined
    /// buffer whose bytes stay GPU-resident (`VICTORY_WC_NO_BACK`): preserves
    /// `batch_writes`, `refreshed_last` invalidation, and `DeferredSummary::gpu_write_ranges`
    /// visibility for `joinable` / `cut_for_intra_raw`, while recording into
    /// `GPU_RESIDENT_MAP` strictly in `Host::submit` commit order (excluded from
    /// `CardPlan` / `card_check` / DMA readback).
    pub(crate) fn defer_gpu_write_resident(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let mut deferred = self.deferred();
        if let Some(log) = &mut deferred.batch_writes {
            log.note(address as u64, len as u64);
            if len > 0 {
                self.batch_write_state.store(2, Ordering::Relaxed);
            }
        }
        let ptr = std::sync::Arc::as_ptr(shadow) as usize;
        if deferred.refreshed_last.remove(&ptr).is_some() {
            self.bump_refresh_gen();
        }
        deferred.declare_write(shadow, address, len, true);
    }

    /// A batched clamp was recorded: what shaders are declared to write
    /// from here on is noted for [`HostList::batch_written`]
    /// (`VICTORY_INDIRECT_BATCH=3`).
    pub(crate) fn batch_opened(&self) {
        self.deferred().batch_writes = Some(crate::indirect::batch::WriteLog::default());
        self.batch_write_state.store(1, Ordering::Relaxed);
        self.changed_something();
    }

    /// Shaders of the list write `len` bytes from title `address` on, in
    /// memory no step is deferred for (title memory itself).
    pub(crate) fn note_batch_write(&self, address: u64, len: u64) {
        if len == 0 || self.batch_write_state.load(Ordering::Relaxed) == 0 {
            return;
        }
        if let Some(log) = &mut self.deferred().batch_writes {
            log.note(address, len);
            self.batch_write_state.store(2, Ordering::Relaxed);
        }
    }

    /// Whether shaders may have written any of `len` bytes from title
    /// `address` on since the last batched clamp (true if none was noted).
    pub(crate) fn batch_written(&self, address: u64, len: u64) -> bool {
        match self.batch_write_state.load(Ordering::Relaxed) {
            1 => false,
            0 => true,
            _ => self.deferred().batch_writes.as_ref().is_none_or(|log| log.touches(address, len)),
        }
    }

    /// A read back: once the list has run, `rows` rows of `row` bytes go
    /// from `buffer` (rows 256-byte pitched, see `PlacedFootprint::host_rows`)
    /// to title memory at `dst`, pitched `pitch`. The buffer lives until
    /// the list is reset.
    pub(crate) fn defer_read_back(&self, buffer: crate::texback::ReadBack, dst: *mut u8, [row, rows, pitch]: [usize; 3]) {
        self.deferred().backs.push((buffer, dst as usize, [row, rows, pitch]));
    }

    #[cfg(test)]
    pub(crate) fn defer_texture_back(&self, back: crate::texback::Back) {
        self.deferred().texture_backs.push(back);
    }

    /// Stores `what` (`bytes` of it) at `dst` once the list has run.
    pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
        self.deferred().writes.push((dst as usize, what, bytes));
    }

    /// A mapped upload buffer of at least `size` bytes, alive until the list
    /// is reset: from a pool by size class ([`UPLOAD_SPARE`]), so that it may
    /// hold what an earlier list wrote. Callers write or zero the bytes they
    /// use and copy by offset, never the whole buffer.
    pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // With [`card_steps`] the card may be the one that fills it.
        let shared = card_steps::stage() > 1;
        if upload_pool_most() > 0 {
            let class = size.max(64 << 10).next_power_of_two();
            let chunk = match take_upload(shared, class) {
                Some(chunk) => chunk,
                None => {
                    let (buffer, data) = if shared { host.shared_buffer(class)? } else { host.upload_buffer(class)? };
                    name(&buffer, || format!("list upload, pooled {class:#x}"));
                    {
                        // SAFETY: a live buffer.
                        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                        Chunk { buffer, data: data as usize, gpu, wb: false }
                    }
                }
            };
            let out = (chunk.buffer.clone(), chunk.data as *mut u8);
            self.deferred().pooled.push((chunk, class, shared));
            return Some(out);
        }
        // (Every caller writes all `size` bytes: one taken again may be.)
        let (buffer, data) = if shared {
            recycled(recycle::Kind::Shared, size, |size| host.shared_buffer(size))?
        } else {
            recycled(recycle::Kind::Upload, size, |size| host.upload_buffer(size))?
        };
        name(&buffer, || format!("list upload {size:#x}"));
        self.deferred().hold_upload(buffer.clone(), size);
        Some((buffer, data))
    }

    /// `len` bytes of scratch memory (256-byte aligned; CPU write-back `L0`
    /// when `VICTORY_SCRATCH_WB=1`, otherwise write-combined upload memory)
    /// alive until the list is reset: the host GPU address and the CPU pointer.
    pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
        let (_, gpu, _, data) = self.scratch_alloc(len, false)?;
        Some((gpu, data))
    }

    /// [`HostList::scratch`] and the buffer it lies in, for a descriptor
    /// slot to hold: the slot outlives the list's use of it.
    pub(crate) fn scratch_held(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let (buffer, gpu, _, data) = self.scratch_alloc(len, true)?;
        Some((buffer.expect("need_buffer"), gpu, data))
    }

    /// [`HostList::scratch`]: the buffer, the offset in it and the CPU
    /// pointer.
    pub(super) fn scratch_at(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let (buffer, _, at, data) = self.scratch_alloc(len, true)?;
        Some((buffer.expect("need_buffer"), at, data))
    }

    /// [`HostList::scratch`]: optional cloned buffer (only when `need_buffer`),
    /// GPU virtual address, byte offset in the buffer, and CPU pointer.
    fn scratch_alloc(&self, len: u64, need_buffer: bool) -> Option<(Option<ID3D12Resource>, u64, u64, *mut u8)> {
        self.scratch_alloc_from(&self.scratch, len, need_buffer)
    }

    /// Acquires a whole pooled shared scratch chunk from `self.shared_scratch`
    /// for lock-free inline bump allocation inside `Deferred::active_shared`
    /// (called once per 64 KiB / 4 MiB chunk instead of per CBV).
    fn scratch_take_shared_chunk(&self, aligned: u64) -> Option<(ID3D12Resource, u64, usize, u64)> {
        let host = host()?;
        let mut s = self.shared_scratch.lock().unwrap_or_else(|e| e.into_inner());
        let size = if s.chunks.is_empty() && aligned <= SCRATCH_FIRST {
            SCRATCH_FIRST
        } else {
            SCRATCH_CHUNK
        };
        let (chunk, size) = take_chunk_kind(host, size, false, true)?;
        let out = (chunk.buffer.clone(), chunk.gpu, chunk.data, size);
        s.chunks.push((chunk, size));
        s.current = s.chunks.len();
        s.used = 0;
        Some(out)
    }

    /// Fast-path pooled chunk allocator for `aligned <= SCRATCH_CHUNK` that
    /// never touches `self.deferred`, so callers holding `self.deferred` can
    /// allocate without dropping and re-acquiring the deferred lock.
    #[allow(dead_code)]
    fn scratch_alloc_chunk(
        &self,
        scratch: &Mutex<Scratch>,
        aligned: u64,
    ) -> Option<(ID3D12Resource, u64, u64, *mut u8)> {
        let host = host()?;
        let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
        let shared = s.shared;
        while s.current < s.chunks.len() && s.used + aligned > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = if s.chunks.is_empty() && aligned <= SCRATCH_FIRST {
                SCRATCH_FIRST
            } else {
                SCRATCH_CHUNK
            };
            let (chunk, size) = take_chunk_kind(host, size, !shared && scratch_wb(host), shared)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let chunk = &s.chunks[s.current].0;
        let at = s.used;
        let gpu = chunk.gpu + at;
        let ptr = (chunk.data + at as usize) as *mut u8;
        let out_buf = chunk.buffer.clone();
        s.used += aligned;
        Some((out_buf, gpu, at, ptr))
    }

    pub(super) fn scratch_alloc_from(
        &self,
        scratch: &Mutex<Scratch>,
        len: u64,
        need_buffer: bool,
    ) -> Option<(Option<ID3D12Resource>, u64, u64, *mut u8)> {
        let host = host()?;
        let mut s = scratch.lock().unwrap_or_else(|e| e.into_inner());
        let shared = s.shared;
        let len = len.max(1).next_multiple_of(256);
        if len > SCRATCH_CHUNK {
            drop(s);
            // One-shot streaming allocation (>4 MiB): stay write-combined for upload scratch to avoid L3 eviction.
            let (buffer, data) = if shared { host.shared_buffer(len)? } else { host.upload_buffer(len)? };
            name(&buffer, || format!("list {}scratch {len:#x}", if shared { "shared " } else { "" }));
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            let out_buf = need_buffer.then(|| buffer.clone());
            self.deferred().hold_upload(buffer, len);
            return Some((out_buf, gpu, 0, data));
        }
        // The chunk in use while `len` fits in what is left of it, else the
        // next one (a list's first chunk may be a small one).
        while s.current < s.chunks.len() && s.used + len > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = if s.chunks.is_empty() && len <= SCRATCH_FIRST {
                SCRATCH_FIRST
            } else {
                SCRATCH_CHUNK
            };
            let (chunk, size) = take_chunk_kind(host, size, !shared && scratch_wb(host), shared)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let chunk = &s.chunks[s.current].0;
        let at = s.used;
        let gpu = chunk.gpu + at;
        let ptr = (chunk.data + at as usize) as *mut u8;
        let out_buf = need_buffer.then(|| chunk.buffer.clone());
        s.used += len;
        Some((out_buf, gpu, at, ptr))
    }

    /// The bytes of scratch chunks the list holds now (after a reset:
    /// none while lists share their chunks).
    pub(crate) fn scratch_kept(&self) -> u64 {
        [&self.scratch, &self.shared_scratch]
            .into_iter()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).chunks.iter().map(|c| c.1).sum::<u64>())
            .sum()
    }

    /// Returns the cached [`ID3D12GraphicsCommandList6`] for zero-QI `DispatchMesh`.
    #[inline]
    pub(crate) fn list6(&self) -> Option<&ID3D12GraphicsCommandList6> {
        self.list6.as_ref()
    }

    /// Returns the cached [`ID3D12GraphicsCommandList7`] when D3D12 Enhanced
    /// Barriers are supported on this host.
    #[inline]
    pub(crate) fn enhanced_list7(&self) -> Option<&ID3D12GraphicsCommandList7> {
        self.list7.as_ref()
    }

    /// Whether per-list indirect budget telemetry (`MESH_GROUPS`, `BUDGET_NOTES`)
    /// is written by the clamp shaders and read back at list close. Enabled by
    /// default in `diagnostics` and test builds (or `VICTORY_INDIRECT_STATS=1`);
    /// off in release builds to skip per-list `UAV -> COPY_SOURCE` drains,
    /// `CopyBufferRegion`, `Step::Host` closures, and CPU `Budget` buffers.
    #[inline]
    pub(crate) fn indirect_stats() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            if let Some(v) = std::env::var_os("VICTORY_INDIRECT_STATS") {
                v != "0"
            } else {
                cfg!(feature = "diagnostics") || cfg!(test)
            }
        })
    }

    /// The host address of the list's indirect-work budget, zeroed at each
    /// submission of the list from the first use after a reset on.
    #[allow(dead_code)]
    pub(crate) fn budget(&self) -> Option<u64> {
        let (card, gpu, _, needs_copy_barrier) = self.budget_target()?;
        if needs_copy_barrier {
            self.finish_card_budget_barrier(&card);
        }
        Some(gpu)
    }

    /// The host resource and GPU address of the list's indirect-work budget,
    /// zeroed at each submission from the first use after a reset on, together
    /// with `(already_used, needs_copy_barrier)`:
    /// - `already_used`: whether an earlier clamp in this recording already initialized it.
    /// - `needs_copy_barrier`: whether `zero_card_budget` just emitted
    ///   `WriteBufferImmediate` under Enhanced Barriers and deferred the
    ///   `COPY/COPY_DEST -> COMPUTE_SHADING/UNORDERED_ACCESS` barrier so the
    ///   caller can fuse it into its first clamp's pre-barrier group.
    pub(crate) fn budget_target(&self) -> Option<(ID3D12Resource, u64, bool, bool)> {
        self.budget_target_with_stats(Self::indirect_stats())
    }

    pub(crate) fn budget_target_with_stats(
        &self,
        stats: bool,
    ) -> Option<(ID3D12Resource, u64, bool, bool)> {
        let card = self.card_budget.get_or_init(|| self.make_card_budget()).as_ref();
        if !stats
            && let Some(card) = card
        {
            let mut deferred = self.deferred();
            let already_used = deferred.budget_zeroed;
            let needs_copy_barrier = if !already_used {
                deferred.budget_zeroed = true;
                drop(deferred);
                self.zero_card_budget(card, false)
            } else {
                drop(deferred);
                false
            };
            // SAFETY: a live buffer owned by `self`.
            let gpu = unsafe { card.GetGPUVirtualAddress() };
            return Some((card.clone(), gpu, already_used, needs_copy_barrier));
        }
        // (`VICTORY_BUDGET_PACK=1`: a slot of a shared buffer; memory stack by skornuta,
        // skornuta/victory-memory-stack 57fb136, GPL-3.0.)
        let budget = self.budget.get_or_init(Budget::new).as_ref()?;
        let (buffer, offset) = budget.place();
        let data = budget.data();
        let mut deferred = self.deferred();
        let already_used = deferred.budget_zeroed;
        let mut needs_copy_barrier = false;
        if !already_used {
            deferred.budget_zeroed = true;
            let at = data;
            // SAFETY: the list's own mapped words, written before it runs.
            // The words after the budget hold what the clamp noted about the
            // list's last run (mesh dispatches: the largest group count
            // asked for, the groups asked in all; the records refused, the
            // largest cost; with the card's copy, as
            // the list's end copied them here): taken, then zeroed.
            let notes = Box::new(move || unsafe {
                let words = at as *mut u32;
                let (largest, all) = (words.add(1).read_volatile(), words.add(2).read_volatile());
                MESH_GROUPS[0].fetch_max(u64::from(largest), Ordering::Relaxed);
                MESH_GROUPS[1].fetch_add(u64::from(all), Ordering::Relaxed);
                let (refused, biggest) = (words.add(3).read_volatile(), words.add(4).read_volatile());
                BUDGET_NOTES[0].fetch_add(u64::from(refused), Ordering::Relaxed);
                BUDGET_NOTES[1].fetch_max(u64::from(biggest), Ordering::Relaxed);
                for k in 0..5 {
                    words.add(k).write_volatile(0);
                }
            });
            deferred.copies.push(Step::Host(notes, (0, 0)));
            drop(deferred);
            if let Some(card) = card {
                needs_copy_barrier = self.zero_card_budget(card, true);
            }
        } else {
            drop(deferred);
        }
        if let Some(card) = card {
            // SAFETY: a live buffer owned by `self`.
            let gpu = unsafe { card.GetGPUVirtualAddress() };
            Some((card.clone(), gpu, already_used, needs_copy_barrier))
        } else {
            // SAFETY: a live buffer; a packed budget lies `offset` into its own.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() + offset };
            Some((buffer.clone(), gpu, already_used, false))
        }
    }

    /// The budget's words in the card's own memory, if
    /// the list can zero them itself (`WriteBufferImmediate`).
    fn make_card_budget(&self) -> Option<ID3D12Resource> {
        self.list.cast::<ID3D12GraphicsCommandList2>().ok()?;
        let buffer = uav_pool::take_uav(host()?, uav_pool::CARD_BUDGET_BYTES)?;
        name(&buffer, || "indirect budget".to_owned());
        Some(buffer)
    }

    /// Records, before the list's first clamp, the zeroing of the card's
    /// copy of the budget. Under Enhanced Barriers `card` stays in `COMMON`
    /// and this returns `true` so the caller fuses `COPY -> COMPUTE_SHADING`
    /// into its pre-barrier group; under legacy barriers it transitions
    /// `COMMON -> COPY_DEST -> UNORDERED_ACCESS` and returns `false`.
    fn zero_card_budget(&self, card: &ID3D12Resource, zero_stats: bool) -> bool {
        let Ok(list2) = self.list.cast::<ID3D12GraphicsCommandList2>() else {
            return false;
        };
        // SAFETY: a live buffer.
        let at = unsafe { card.GetGPUVirtualAddress() };
        let zeros = [0u64, 4, 8, 12, 16].map(|offset| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
            Dest: at + offset,
            Value: 0,
        });
        let count = if zero_stats { zeros.len() as u32 } else { 1 };
        if self.enhanced_list7().is_some() {
            // SAFETY: an open list; `card` stays in `COMMON` under Enhanced
            // Barriers, written via `WriteBufferImmediate` (`COPY`/`COPY_DEST`).
            // The caller fuses `COPY -> COMPUTE_SHADING` into its pre-barrier.
            unsafe {
                list2.WriteBufferImmediate(count, zeros.as_ptr(), None);
            }
            return true;
        }
        // SAFETY: an open list; the buffer is the list's own and in the
        // common state at the start of every recording.
        unsafe {
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list2.WriteBufferImmediate(count, zeros.as_ptr(), None);
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
        false
    }

    /// Emits the standalone `COPY/COPY_DEST -> COMPUTE_SHADING/UNORDERED_ACCESS`
    /// Enhanced Barrier for a freshly zeroed `card` budget buffer if a clamp
    /// caller returned early before fusing it into its pre-barrier group.
    pub(crate) fn finish_card_budget_barrier(&self, card: &ID3D12Resource) {
        let Some(list7) = self.enhanced_list7() else {
            return;
        };
        // SAFETY: an open list; `card` stays in `COMMON` under Enhanced Barriers.
        unsafe {
            let barrier = D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COPY,
                SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                pResource: std::mem::transmute_copy(card),
                Offset: 0,
                Size: u64::MAX,
            };
            list7.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: &barrier,
                },
            }]);
        }
    }

    /// Before the list closes, if this recording charged the card's copy
    /// of the budget: its notes on mesh records go to the mapped words
    /// (read at the next submission), and it goes back to common.
    /// Under Enhanced Barriers without [`Self::indirect_stats`], `card` stays
    /// in `COMMON` and needs no trailing barrier or PCIe copy.
    pub(super) fn card_budget_out(&self) {
        let enhanced = self.enhanced_list7();
        if enhanced.is_some() && !Self::indirect_stats() {
            return;
        }
        if !self.deferred().budget_zeroed || close_lean() >= 1 {
            return;
        }
        let Some(Some(card)) = self.card_budget.get() else {
            return;
        };
        if !Self::indirect_stats() {
            // Return the card budget buffer cleanly to COMMON for the next recording.
            // SAFETY: an open list; `card` was left in `UNORDERED_ACCESS` by `zero_card_budget`.
            unsafe {
                crate::barstat::rb(&self.list, &[transition(
                    card,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            return;
        }
        let Some(Some(budget)) = self.budget.get() else {
            return;
        };
        let (mapped, offset) = budget.place();
        if let Some(list7) = enhanced {
            // SAFETY: an open list; both buffers are the list's own and stay in
            // `COMMON` under Enhanced Barriers.
            unsafe {
                let barrier = D3D12_BUFFER_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                    SyncAfter: D3D12_BARRIER_SYNC_COPY,
                    AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    pResource: std::mem::transmute_copy(card),
                    Offset: 0,
                    Size: u64::MAX,
                };
                list7.Barrier(&[D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_BUFFER,
                    NumBarriers: 1,
                    Anonymous: D3D12_BARRIER_GROUP_0 {
                        pBufferBarriers: &barrier,
                    },
                }]);
                self.list.CopyBufferRegion(mapped, offset + 4, card, 4, 16);
            }
            return;
        }
        // SAFETY: an open list; both buffers are the list's own. The
        // mapped one is promoted from common to the copy destination.
        unsafe {
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            self.list.CopyBufferRegion(mapped, offset + 4, card, 4, 16);
            crate::barstat::rb(&self.list, &[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
    }

    /// A device-local unordered-access buffer of at least `size` bytes for
    /// clamped indirect arguments, reused across executions and resets of the
    /// list. Smaller buffers replaced mid-list stay alive until
    /// [`HostList::reset`].
    pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
        let needed = size.max(crate::ahead::SIZE);
        let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((buffer, cap)) = &*slot
            && *cap >= needed
        {
            return Some(buffer.clone());
        }
        let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
        let alloc = uav_pool::uav_bucket_size(prev.saturating_mul(2).max(needed));
        let buffer = uav_pool::take_uav(host()?, alloc)?;
        name(&buffer, || format!("indirect arguments {alloc:#x}"));
        let old = slot.replace((buffer.clone(), alloc));
        drop(slot);
        if let Some((old_buf, old_cap)) = old {
            // It ends the list common, as every scratch buffer does.
            self.indirect_common(&old_buf);
            self.deferred().retired_uavs.push((old_buf, old_cap));
        }
        Some(buffer)
    }

    /// Where the next batch of clamped records goes: a device-local buffer
    /// the list keeps from recording to recording, the batch's place in it
    /// and the state the buffer is in. Round-robins across 4 scratch buffers
    /// so consecutive batches avoid `INDIRECT_ARGUMENT -> UAV` drain stalls
    /// waiting on earlier indirect executions.
    pub(crate) fn batch_place(&self) -> Option<(ID3D12Resource, u32, D3D12_RESOURCE_STATES)> {
        use crate::indirect::batch::{JOBS, SLOT};
        const RING: usize = 4;
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let n = args.1 as usize;
        let bank = n / (RING * BATCHES as usize);
        let in_bank = n % (RING * BATCHES as usize);
        let buf_idx = bank * RING + (in_bank % RING);
        let slot = (in_bank / RING) as u32;
        while args.0.len() <= buf_idx {
            // One a list that has run gave back ([`HostList::reset`]), else a
            // new one.
            let spare = BATCH_SPARES.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let made = match spare {
                Some(spare) => spare,
                None => {
                    let size = uav_pool::BATCH_ARGS_BYTES;
                    let made = uav_pool::take_uav(host()?, size)?;
                    name(&made, || format!("indirect batches {size:#x}"));
                    made
                }
            };
            args.0.push(made);
        }
        args.1 += 1;
        // (Its first batch finds it as the recording before left it:
        // `batches_common`.)
        let state = if slot == 0 { D3D12_RESOURCE_STATE_COMMON } else { D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT };
        Some((args.0[buf_idx].clone(), slot * JOBS * SLOT, state))
    }

    /// Before the list closes: the buffers of `HostList::between` go back to
    /// the common state, so repeated submissions and pool reuse find them so.
    pub(super) fn between_common(&self) {
        let between = std::mem::take(&mut self.deferred().between_uavs);
        if between.is_empty() {
            return;
        }
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = between
            .iter()
            .map(|(b, _)| transition(b, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON))
            .collect();
        // SAFETY: an open list and live buffers this recording left in
        // `COPY_SOURCE`.
        unsafe { self.list.ResourceBarrier(&barriers) };
        self.deferred().retired_uavs.extend(between);
    }

    /// Before the list closes: moves the per-list `placed_cbv` scratch buffer
    /// back to `COMMON` (if legacy barriers left it in `GENERIC_READ`) and
    /// queues it for [`uav_pool::retire_uavs`] so subsequent recordings reuse
    /// it without hitting `CreateCommittedResource`.
    pub(super) fn placed_cbv_common(&self) {
        let Some((buf, cap, _, legacy_read)) = self.deferred().placed_cbv.take() else {
            return;
        };
        if legacy_read {
            let read_state = if self.is_compute {
                D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER
                    | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                    | D3D12_RESOURCE_STATE_COPY_SOURCE
            } else {
                D3D12_RESOURCE_STATE_GENERIC_READ
            };
            // SAFETY: an open list and a live buffer left in `read_state`
            // by legacy `place_constant` transitions in this recording.
            unsafe {
                crate::barstat::rb(
                    &self.list,
                    &[transition(&buf, read_state, D3D12_RESOURCE_STATE_COMMON)],
                );
            }
        }
        self.deferred().retired_uavs.push((buf, cap));
    }

    /// Before the list closes: the scratch buffers of the batched clamps go
    /// back to the common state, where the next recording expects them.
    /// Under Enhanced Barriers they stay in `COMMON` throughout the recording.
    pub(super) fn batches_common(&self) {
        const RING: usize = 4;
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let n = std::mem::take(&mut args.1) as usize;
        if n == 0 || close_lean() >= 2 || self.enhanced_list7().is_some() {
            return;
        }
        let bank = (n - 1) / (RING * BATCHES as usize);
        let in_bank = (n - 1) % (RING * BATCHES as usize);
        let used = (bank * RING + (in_bank + 1).min(RING)).min(args.0.len());
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = args.0[..used]
            .iter()
            .map(|b| transition(b, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON))
            .collect();
        if !barriers.is_empty() {
            // SAFETY: an open list and live buffers this recording left in
            // `INDIRECT_ARGUMENT`.
            unsafe { crate::barstat::rb(&self.list, &barriers) };
        }
    }

    /// Moves `scratch` back to the common state if a clamp left it readable
    /// as indirect arguments ([`HostList::indirect_readable`]): where the
    /// list's first clamp expects it. Done before the list closes and before
    /// a bigger scratch buffer replaces it: one barrier per list (where
    /// there was one per indirect execution), and the list ends as it
    /// begins however it is submitted. Under Enhanced Barriers `scratch`
    /// stays in `COMMON` and needs no trailing transition.
    pub(super) fn indirect_common(&self, scratch: &ID3D12Resource) {
        {
            let mut deferred = self.deferred();
            if deferred.indirect_readable != scratch.as_raw() as usize {
                return;
            }
            deferred.indirect_readable = 0;
        }
        if self.enhanced_list7().is_some() {
            return;
        }
        let barrier = transition(
            scratch,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COMMON,
        );
        // SAFETY: an open list and a live buffer this recording left in
        // `INDIRECT_ARGUMENT`.
        unsafe { crate::barstat::rb(&self.list, &[barrier]) };
    }

    /// The state the list's indirect scratch buffer `scratch` is in at this
    /// point of the recording: indirect arguments if a clamp in this
    /// recording left it so ([`HostList::indirect_readable`]), otherwise
    /// common: the state a buffer is made in, and the one a recording
    /// leaves it in when it closes or replaces it ([`HostList::indirect_common`]).
    pub(crate) fn indirect_state(&self, scratch: &ID3D12Resource) -> D3D12_RESOURCE_STATES {
        if self.deferred().indirect_readable == scratch.as_raw() as usize {
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        } else {
            D3D12_RESOURCE_STATE_COMMON
        }
    }

    /// A clamp recorded in this list left `scratch` readable as indirect
    /// arguments. It stays so for every execution that reads it, until the
    /// next clamp moves it back to unordered access.
    pub(crate) fn indirect_readable(&self, scratch: &ID3D12Resource) {
        self.deferred().indirect_readable = scratch.as_raw() as usize;
    }

    /// Keeps `object` alive until the list is reset.
    pub(crate) fn keep(&self, object: &impl Interface) {
        if let Ok(object) = object.cast::<windows::core::IUnknown>() {
            self.deferred().kept.push(object);
        }
    }

    /// Keeps `resource` alive until the list is reset, deduplicating per-list
    /// via a thread-local fast filter + `deferred.bound` so repeated barriers
    /// referencing the same shadow buffers do zero mutex locks, zero
    /// `QueryInterface` calls, and zero COM `AddRef`/`Release` churn.
    pub(crate) fn keep_resource(&self, resource: &ID3D12Resource) {
        struct KeptFilter {
            list_ptr: usize,
            reset_gen: u64,
            seen: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
        }
        thread_local! {
            static KEPT_FILTER: std::cell::RefCell<KeptFilter> = std::cell::RefCell::new(KeptFilter {
                list_ptr: 0,
                reset_gen: 0,
                seen: Default::default(),
            });
        }
        let list_ptr = std::ptr::from_ref(self) as usize;
        let reset_gen = self.reset_gen.load(Ordering::Relaxed);
        let raw = resource.as_raw() as usize;
        let fresh_here = KEPT_FILTER.with_borrow_mut(|f| {
            if f.list_ptr != list_ptr || f.reset_gen != reset_gen {
                f.list_ptr = list_ptr;
                f.reset_gen = reset_gen;
                f.seen.clear();
            }
            f.seen.insert(raw)
        });
        if !fresh_here {
            return;
        }
        let mut deferred = self.deferred();
        if deferred.bound.insert(raw) {
            deferred.kept.push(resource.clone().into());
        }
    }

    /// Whether this is the first time since the reset that the list asks
    /// about `key` (a texture to bring up to date).
    pub(crate) fn first_use(&self, key: usize) -> bool {
        self.deferred().textures.insert(key)
    }

    /// Whether `key` was asked about ([`HostList::first_use`]) since the
    /// reset.
    pub(crate) fn used(&self, key: usize) -> bool {
        self.deferred().textures.contains(&key)
    }

    /// Runs `f` against this list's `used` set under one uncontended per-list lock.
    #[cfg(not(feature = "diagnostics"))]
    pub(crate) fn all_used(
        &self,
        f: impl FnOnce(&std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>) -> bool,
    ) -> bool {
        f(&self.deferred().textures)
    }

    /// Record the velocity-pass camera in this list's command order.
    pub(crate) fn record_framegen_camera(
        &self,
        record: impl FnOnce(&mut crate::streamline::fsr::camera::Recording),
    ) {
        record(&mut self.deferred().framegen_camera);
    }

    /// The list recorded upscaling `id` (`crate::streamline`).
    pub(crate) fn mark_upscale(&self, id: u64) {
        if crate::streamline::fsr::ml_active() {
            self.record_framegen_camera(|camera| camera.mark_upscale());
        }
        self.upscale.store(id, Ordering::Relaxed);
    }

    /// The upscaling the list recorded, taken (0 for none).
    pub(crate) fn take_upscale(&self) -> u64 {
        self.upscale.swap(0, Ordering::Relaxed)
    }

    /// The list recorded copy `id` of the colour without the interface
    /// (`crate::streamline`, frame generation).
    pub(crate) fn mark_hudless(&self, id: u64) {
        self.hudless.store(id, Ordering::Relaxed);
    }

    /// The copy the list recorded (0 for none).
    pub(crate) fn hudless(&self) -> u64 {
        self.hudless.load(Ordering::Relaxed)
    }

    /// As [`HostList::hudless`], taken.
    pub(crate) fn take_hudless(&self) -> u64 {
        self.hudless.swap(0, Ordering::Relaxed)
    }

    /// Runs `work` when the list is submitted, in order with its copies.
    /// `work` may write title memory (refreshes after it copy again).
    pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Run(Box::new(work)));
        deferred.title_written();
        self.bump_refresh_gen();
        drop(deferred);
        self.bump_write_epoch();
        self.changed_something();
    }

    /// As [`HostList::defer`], for work that writes only host memory.
    pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work), (0, 0)));
    }

    /// As [`HostList::defer_host`], for work that reads `len` bytes of title
    /// memory at `from`.
    pub(crate) fn defer_host_read(&self, from: usize, len: usize, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work), (from, from + len)));
    }

    /// Brings a texture's staging buffer up to date when the list is
    /// submitted, keeping it alive until the list is reset.
    pub(crate) fn defer_texture(&self, staging: std::sync::Arc<crate::texture::Staging>) {
        self.deferred().copies.push(Step::Texture(staging));
    }

    /// [`HostList::defer_texture`] of a texture whose upload the list's
    /// prelude records if the check finds it due
    /// (`crate::texture::prelude_uploads`; [`HostList::prelude_uploads`]).
    pub(crate) fn defer_prelude_upload(&self, upload: crate::texture::PreludeUpload) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Texture(upload.staging()));
        deferred.prelude_uploads.push(upload);
        self.has_prelude_uploads.store(true, Ordering::Relaxed);
    }

    /// At submission, after the list's steps: the textures whose upload its
    /// prelude records, each with whether it is the first upload into its
    /// host copy. Their staging buffers are refreshed first (those the
    /// submission's steps left pending). Ported from
    /// Belobug/VIctory-Belobug-AMD 5d6bd84.
    pub(super) fn prelude_uploads(&self, batch: &mut Batch) -> Vec<(crate::texture::PreludeUpload, bool)> {
        if !self.has_prelude_uploads.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let waiting = self.deferred().prelude_uploads.clone();
        if waiting.is_empty() {
            return Vec::new();
        }
        batch.refresh_textures();
        waiting
            .into_iter()
            .filter_map(|upload| upload.finish_refresh().map(|first| (upload, first)))
            .collect()
    }

    /// A copy source owned exclusively by this list until reset after its
    /// last execution. A different list can prepare its movie plane concurrently.
    pub(crate) fn plane_upload(
        &self,
        size: u64,
        read: (usize, usize),
        fill: impl Fn(usize) + Send + 'static,
    ) -> Option<ID3D12Resource> {
        let (chunk, size) = take_chunk(host()?, size, false)?;
        // Hold frame generation off for the presents that show this movie
        // plane; generated frames interpolate the still letterbox edges.
        // Ordinary one-byte UI textures can match Bink's exact `R8_UNORM`
        // luma shape too, so only an open Bink movie may turn this upload into
        // a movie sign; the dedicated upload buffer stays as it was.
        crate::streamline::note_plane_upload();
        let source = chunk.buffer.clone();
        let destination = chunk.data;
        let mut deferred = self.deferred();
        deferred.plane_uploads.push((chunk, size));
        deferred.copies.push(Step::Plane(read, Box::new(move || fill(destination))));
        Some(source)
    }

    /// Runs the list's submission-time steps; refreshes go into `batch`
    /// (the title's big buffers, a 174 MB one among them, are read by most
    /// lists of a submission, through many ranges). Copies and fills that
    /// `taken` names (by their place) are left out: they are done on the
    /// card ([`card_steps`]).
    pub(super) fn run_deferred(&self, batch: &mut Batch, air: &[(usize, usize)], taken: impl Fn(usize) -> bool) {
        #[cfg(feature = "diagnostics")]
        use crate::copystat::{C, add};
        let def = self.deferred();
        if def.copies.is_empty() && def.coming_bundle.is_none() {
            return;
        }
        // When `refresh_front` already brought all pre-write refreshes up to date
        // and no write has occurred yet in this submission, a list containing
        // solely `Step::Refresh` steps has zero remaining CPU work.
        #[cfg(not(feature = "diagnostics"))]
        if batch.front && !batch.post_write && def.is_pure_refresh() {
            return;
        }
        // The time and the bytes of the copies and fills, some 13,000 a
        // frame between 20,000 refreshes: summed here and added once.
        let (mut us, mut bytes) = (std::time::Duration::ZERO, 0u64);
        #[cfg(feature = "diagnostics")]
        let (mut copies, mut refreshes, mut refreshed) = (0u64, 0u64, 0u64);
        let mut run_one = |i: usize, step: &Step, batch: &mut Batch| {
            if matches!(step, Step::Copy(..) | Step::Fill(..)) && taken(i) {
                if matches!(step, Step::Copy(..)) {
                    batch.post_write = true;
                }
                return;
            }
            let (started, copied) = match step {
                &Step::Copy(dst, src, len) => {
                    let started = std::time::Instant::now();
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    batch.post_write = true;
                    batch.fill();
                    batch.title_written_range(dst, len);
                    let copy_only = std::time::Instant::now();
                    // Into a heap's records: the rounds asked for earlier
                    // did not see it (`crate::heap_marks`).
                    if crate::heap_marks::on() && crate::descriptor::in_shader_heap(dst, len) {
                        crate::heap_marks::prep_wrote();
                    }
                    crate::port::copied(dst, src, len);
                    copy_mapped(dst as *mut u8, src as *const u8, len, true);
                    // With the submission's one asking: the journal learns it.
                    crate::watch::wrote(dst, len);
                    // What the card holds there may be another value although
                    // ours did not change.
                    crate::shadow::send_copied(dst, len);
                    if crate::shadow::has_gpu_resident() {
                        crate::shadow::gpu_resident_invalidate_range(dst, dst.saturating_add(len));
                    }
                    HUD_XFER_UP_NS.fetch_add(copy_only.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    (started, len)
                }
                &Step::Fill(dst, src, len, _) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    crate::port::filled(src, len);
                    if wide_refresh() {
                        batch.fills.push((dst, src, len));
                        bytes += len as u64;
                        return;
                    } else {
                        let started = std::time::Instant::now();
                        copy_mapped(dst as *mut u8, src as *const u8, len, false);
                        HUD_XFER_UP_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        (started, len)
                    }
                }
                Step::Placed(p) => {
                    let started = std::time::Instant::now();
                    batch.post_write = true;
                    if crate::heap_marks::on() && crate::descriptor::in_shader_heap(p.dst, p.len) {
                        crate::heap_marks::prep_wrote();
                    }
                    let free = !touches(air, p.src, p.src + p.len) && !touches(air, p.dst, p.dst + p.len);
                    if free {
                        batch.fill();
                        batch.title_written_range(p.dst, p.len);
                    }
                    let copy_only = std::time::Instant::now();
                    if let Some(bytes) = p.prepare(free) {
                        batch.placed.push((p.shadow.clone(), p.dst, bytes));
                    }
                    HUD_XFER_UP_NS.fetch_add(copy_only.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    (started, p.len)
                }
                Step::Refresh(shadow, address, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        refreshes += 1;
                        refreshed += *len as u64;
                    }
                    batch.add(shadow, *address, *len);
                    return;
                }
                Step::Run(work) | Step::Host(work, _) => {
                    #[cfg(feature = "diagnostics")]
                    let started = std::time::Instant::now();
                    if matches!(step, Step::Run(_)) {
                        batch.post_write = true;
                        batch.fill();
                        batch.title_written();
                        // (It may write anywhere, a heap's records too.)
                        if crate::heap_marks::on() {
                            crate::heap_marks::prep_wrote();
                        }
                    }
                    let _step = crate::timeline::span("a step of ours");
                    work();
                    // It wrote title memory, where is not known here: the
                    // submission's one asking ends, later refreshes ask anew.
                    if matches!(step, Step::Run(_)) {
                        crate::watch::ask_once_end();
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, started.elapsed().as_micros() as u64);
                    }
                    return;
                }
                Step::GpuWrite(shadow, address, len) => {
                    batch.post_write = true;
                    // The shaders start from the title's data: this copy's
                    // pending refresh first. The other copies' wait for
                    // the next flush of all (flushing all of them at every
                    // range a dispatch writes made thousands of write-watch
                    // askings a frame).
                    batch.flush_one(shadow);
                    #[cfg(feature = "diagnostics")]
                    add(C::GpuWrites, 1);
                    if batch.note_gpu_write(shadow, *address, *len) {
                        #[cfg(feature = "diagnostics")]
                        let snapshot = std::time::Instant::now();
                        shadow.writing(*address, *len);
                        #[cfg(feature = "diagnostics")]
                        add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
                    }
                    return;
                }
                Step::GpuWriteResident(shadow, address, len) => {
                    batch.note_gpu_write_resident(shadow, *address, *len);
                    return;
                }
                Step::Texture(staging) => {
                    if batch.staging_due(staging) {
                        batch.due.push(staging.clone());
                        if !wide_refresh() {
                            batch.refresh_textures();
                        }
                    }
                    return;
                }
                Step::Plane((_, len), fill) => {
                    let started = std::time::Instant::now();
                    fill();
                    let elapsed = started.elapsed();
                    PREPARING[2].fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
                    PREPARING[3].fetch_add(*len as u64, Ordering::Relaxed);
                    HUD_XFER_UP_NS.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
                    return;
                }
            };
            us += started.elapsed();
            bytes += copied as u64;
        };
        // Use the precomputed summary built during `HostList::close`:
        // - Before any write in the submission (`batch.front && !batch.post_write`),
        //   every `hoist_spans` refresh is already covered by `batch.ahead`.
        // - Once `batch.post_write` is true (or without `refresh_front`), emit
        //   one coalesced `batch.add` per unique `hoist_spans` shadow instead of
        //   scanning thousands of individual `Step::Refresh` entries, then run
        //   only `non_refresh` (or `post_steps` when this list has refreshes
        //   blocked by a local `Copy`/`Placed`/`Run` or same-shadow `GpuWrite`).
        #[cfg(not(feature = "diagnostics"))]
        let summary = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len());
        #[cfg(feature = "diagnostics")]
        let summary: Option<&DeferredSummary> = None;
        let coming_split = def.coming_bundle.as_ref().and_then(|(at, cb)| {
            let split = (*at).min(def.copies.len());
            let has_pre_write = def.copies[..split]
                .iter()
                .any(|s| {
                    matches!(
                        s,
                        Step::Copy(..) | Step::Placed(_) | Step::Run(_) | Step::GpuWrite(..) | Step::GpuWriteResident(..)
                    )
                });
            has_pre_write.then_some((split, cb))
        });
        if let Some((split, cb)) = coming_split {
            for (i, step) in def.copies[..split].iter().enumerate() {
                run_one(i, step, batch);
            }
            if !batch.front || batch.post_write {
                for &(ref shadow, from, to, _) in &cb.spans {
                    batch.add(shadow, from, to - from);
                }
            }
            for (i, step) in def.copies[split..].iter().enumerate() {
                run_one(split + i, step, batch);
            }
        } else {
            if (!batch.front || batch.post_write)
                && let Some((_, cb)) = &def.coming_bundle
            {
                for &(ref shadow, from, to, _) in &cb.spans {
                    batch.add(shadow, from, to - from);
                }
            }
            if let Some(s) = summary {
                if !batch.front || batch.post_write {
                    for &(span_idx, from, to) in &s.hoist_spans {
                        batch.add(&s.spans[span_idx].0, from, to - from);
                    }
                }
                let steps = if s.has_local_post_refresh {
                    s.post_steps.as_slice()
                } else {
                    s.non_refresh.as_slice()
                };
                for &idx_u32 in steps {
                    let i = idx_u32 as usize;
                    run_one(i, &def.copies[i], batch);
                }
            } else {
                for (i, step) in def.copies.iter().enumerate() {
                    run_one(i, step, batch);
                }
            }
        }
        PREPARING[0].fetch_add(us.as_micros() as u64, Ordering::Relaxed);
        PREPARING[1].fetch_add(bytes, Ordering::Relaxed);
        crate::cores::log::note(crate::cores::log::COPIES, us.as_micros() as u64);
        SPLIT[7].fetch_add(us.as_nanos() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            add(C::Copies, copies);
            add(C::CopyBytes, bytes);
            add(C::Refreshes, refreshes);
            add(C::RefreshBytes, refreshed);
        }
    }
}
