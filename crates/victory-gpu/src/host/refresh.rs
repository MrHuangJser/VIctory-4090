//! Submission-time CPU->GPU title-memory refresh engine (`Batch`, `refresh_front`,
//! `flush_all`, `refresh_ahead`, `title_written*`) extracted from `host.rs`.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use super::*;

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
/// 4096-bit (512 B, L1-resident) Bloom filter over non-carded `Batch::spans`
/// shadow pointer keys, populated once inside [`Batch::copy_spans`] while each
/// `Arc<Shadow>` is already hot in L1.
pub(super) struct NoncardedBloom([u64; 64]);

impl Default for NoncardedBloom {
    fn default() -> Self {
        Self([0u64; 64])
    }
}

#[inline(always)]
pub(super) fn noncarded_bloom_word_bit(key: usize) -> (usize, u64) {
    let h = ((key >> 5) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52;
    ((h >> 6) as usize, 1u64 << (h & 63))
}

impl NoncardedBloom {
    #[inline]
    pub(super) fn clear(&mut self) {
        self.0 = [0u64; 64];
    }

    #[inline]
    pub(super) fn insert(&mut self, key: usize) {
        let (w, bit) = noncarded_bloom_word_bit(key);
        self.0[w] |= bit;
    }

    #[inline]
    pub(super) fn merge_from(&mut self, other: &[u64; 64]) {
        for (dst, &src) in self.0.iter_mut().zip(other) {
            *dst |= src;
        }
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn might_contain(&self, key: usize) -> bool {
        let (w, bit) = noncarded_bloom_word_bit(key);
        self.0[w] & bit != 0
    }
}

/// Generation-stamped 2048-entry L1 direct-mapped cache `(key, span_idx, epoch)`
/// ahead of `Batch::spans_at` (32 KiB, L1d-resident) with O(1) per-submission
/// reset, eliminating HashMap probing on repeated shadow keys in `copy_spans`
/// (submissions average ~615 unique shadows; 256 slots suffered >60% conflict
/// misses whereas 2048 slots with Fibonacci mixing hits >92%).
pub(super) struct SpansL1 {
    slots: Box<[(usize, u32, u32); 2048]>,
    pub(super) epoch: u32,
}

impl Default for SpansL1 {
    fn default() -> Self {
        Self { slots: Box::new([(0, 0, 0); 2048]), epoch: 1 }
    }
}

impl SpansL1 {
    #[inline(always)]
    pub(super) fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.slots.fill((0, 0, 0));
            self.epoch = 1;
        }
    }

    #[inline(always)]
    fn slot_idx(key: usize) -> usize {
        (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 53) & 2047
    }

    #[inline(always)]
    pub(super) fn get(&self, key: usize) -> Option<usize> {
        let s = self.slots[Self::slot_idx(key)];
        (s.2 == self.epoch && s.0 == key).then_some(s.1 as usize)
    }

    #[inline(always)]
    pub(super) fn put(&mut self, key: usize, idx: usize) {
        self.slots[Self::slot_idx(key)] = (key, idx as u32, self.epoch);
    }
}

/// `SpanSlot::flags`: shadow was written by a GPU op or overlapping title
/// copy/placed write before later refreshes (blocks hoisting later refreshes
/// into `refresh_front`).
pub(super) const SPAN_GIVEN: u8 = 1 << 0;
/// `SpanSlot::flags`: shadow has a `Step::Refresh` after a write/run that
/// blocked hoisting to `refresh_front` (so `run_deferred` may refresh it).
pub(super) const SPAN_POST_REFRESH: u8 = 1 << 1;

/// Cache-line-packed (48 B) per-shadow span entry in [`Batch::spans`], fusing
/// the former 5 parallel `Vec`s (`spans`, `pre_front_spans`, `ahead_spans`,
/// `front_given`, `front_post_refresh`) and borrowing `*const Shadow` without
/// atomic `Arc` clone/drop RMWs (~40K/frame eliminated).
#[derive(Clone, Copy)]
pub(super) struct SpanSlot {
    shadow: std::ptr::NonNull<crate::shadow::Shadow>,
    pub(super) from: usize,
    pub(super) to: usize,
    /// Pre-scanned `refresh_front` `(from, to)` span (`(usize::MAX, 0)` when
    /// unused or invalidated); doubles as `ahead_spans` once `ahead_active` is set.
    pub(super) pre_from: usize,
    pub(super) pre_to: usize,
    pub(super) flags: u8,
}

// SAFETY: `SpanSlot` borrows an `Arc<Shadow>` owned by `runs: &[&HostList]`
// (including `own`) for the duration of `Host::submit`; `Batch::give_back` and
// `Batch::copy_spans` clear `Batch::spans` before `runs` is dropped. `Shadow`
// itself is `Send + Sync`.
unsafe impl Send for SpanSlot {}
unsafe impl Sync for SpanSlot {}

impl SpanSlot {
    #[inline(always)]
    pub(super) fn new(
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        from: usize,
        to: usize,
        flags: u8,
    ) -> Self {
        let ptr = std::sync::Arc::as_ptr(shadow).cast_mut();
        // SAFETY: `Arc::as_ptr` is always non-null.
        let shadow = unsafe { std::ptr::NonNull::new_unchecked(ptr) };
        Self {
            shadow,
            from,
            to,
            pre_from: usize::MAX,
            pre_to: 0,
            flags,
        }
    }

    #[inline(always)]
    pub(super) fn with_pre(
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        from: usize,
        to: usize,
        pre_from: usize,
        pre_to: usize,
        flags: u8,
    ) -> Self {
        let mut s = Self::new(shadow, from, to, flags);
        s.pre_from = pre_from;
        s.pre_to = pre_to;
        s
    }

    #[inline(always)]
    pub(super) fn shadow(&self) -> &crate::shadow::Shadow {
        // SAFETY: borrowed `Arc<Shadow>` remains live in `runs` across `Host::submit`.
        unsafe { self.shadow.as_ref() }
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub(super) fn key(&self) -> usize {
        self.shadow.as_ptr() as usize
    }

    #[inline]
    pub(super) fn clone_arc(&self) -> std::sync::Arc<crate::shadow::Shadow> {
        let ptr = self.shadow.as_ptr();
        // SAFETY: `ptr` came from `Arc::as_ptr` on a live `Arc<Shadow>` owned
        // by `runs`; incrementing the strong count first produces an independent
        // owned `Arc<Shadow>` without invalidating the borrowed pointer.
        unsafe {
            std::sync::Arc::increment_strong_count(ptr);
            std::sync::Arc::from_raw(ptr)
        }
    }
}

#[derive(Default)]
pub(super) struct Batch {
    pub(super) refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    pub(super) index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// or due to be, mapped to their title-memory `[from, to)` span.
    pub(super) textures: ByCopy<(usize, usize)>,
    /// Those due ([`Batch::refresh_textures`]).
    pub(super) due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    pub(super) placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes).
    pub(super) fills: Vec<(usize, usize, usize)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_ahead`]).
    pub(super) ahead: ByCopy<(usize, usize)>,
    /// True once `refresh_front` has published `spans[i].pre_from..pre_to` as
    /// the active `ahead` lookup table (zero swap/clear).
    pub(super) ahead_active: bool,
    /// 1-entry cache of the last `(shadow_key, from, to)` hit in `ahead`.
    pub(super) last_ahead: (usize, usize, usize),
    /// Reusable snapshot of `watch`'s `ahead` ranges across flushes (zero alloc),
    /// bound to `ahead_snap_epoch == watch::ahead_asked_epoch()` so stale
    /// snapshots can never authorize a false clean skip.
    pub(super) ahead_snap: Vec<(usize, usize)>,
    pub(super) ahead_snap_epoch: u64,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    pub(super) front: bool,
    /// True once `run_deferred` has executed any `GpuWrite`, `Copy`, `Placed`,
    /// or `Run` step that can invalidate `ahead`.
    pub(super) post_write: bool,
    /// Per copy the submission refreshes, fused span + `refresh_front` state
    /// in the order copies first come ([`Batch::copy_spans`]); where each copy
    /// (by address) is in it.
    pub(super) spans: Vec<SpanSlot>,
    pub(super) spans_at: ByCopy<usize>,
    spans_l1: SpansL1,
    seen_coming_bundles: Vec<usize>,
    /// Pre-filtered `(shadow_ptr_key, span_idx)` of non-carded, non-in-place
    /// shadows in `spans`, plus a 4096-bit Bloom filter over their keys so
    /// `cross::stage_noncarded_conflicts` and `cross::collect_noncarded_reads`
    /// never rescan carded shadows.
    pub(super) noncarded_spans: Vec<(usize, u32)>,
    pub(super) noncarded_bloom: NoncardedBloom,
    /// Indices into `spans` whose `Shadow::writes_pending()` was true during
    /// `copy_spans` (~15–25 entries vs ~4,500 total spans), replacing two
    /// full-`spans` L3/DRAM pointer chases with one O(pending) scan.
    pub(super) pending_spans: Vec<u32>,
    /// Conservative `[min, max)` title-address bounds of `spans` collected
    /// inline during `copy_spans` so `cross::plan` avoids a 25,000-element
    /// `reader.span()` pre-scan.
    pub(super) spans_min: usize,
    pub(super) spans_max: usize,
    /// Room for the submission's one asking's ranges, and for
    /// [`Batch::refresh_front`]'s walk over the steps.
    pub(super) ranges: Vec<(usize, usize)>,
    pub(super) touches: Vec<Touch>,
    pub(super) front_at: ByCopy<usize>,
    pub(super) fallback_front_spans: Vec<(usize, usize, usize)>,
    /// Fallback per-entry `given` flags used ONLY when `!pre_front_ready`.
    pub(super) fallback_front_given: Vec<u8>,
    pub(super) front_work: Vec<(usize, usize, usize)>,
    /// Reusable 3-tier large-span (`>= 128 KiB`) bucketing scratch for `refresh_front`
    /// (`t0: ww=0 card=0`, `t1: ww=0 card=1`, `t2: ww=1 / unwatched`).
    front_large_t0: Vec<(usize, usize, usize)>,
    front_large_t1: Vec<(usize, usize, usize)>,
    front_large_t2: Vec<(usize, usize, usize)>,
    /// Title-memory write ranges `(dst, end)` from `Step::Copy`/`Step::Placed`
    /// collected during `copy_spans` before any `Step::Run`.
    pub(super) front_title_writes: Vec<(usize, usize)>,
    /// Conflicting non-carded shadows whose post-`Step::Copy` refreshes are
    /// deferred out of `run_deferred`/`batch.flush()` into a GPU-ordered
    /// `PreUpload` right after `batch.fill()`: `(shadow, from, to, fence)`.
    pub(super) deferred_preupload: ByCopy<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)>,
    /// Pre-scanned single-part `refresh_front` metadata collected during
    /// [`Batch::copy_spans`], avoiding a second 220-list scan when `parts` is
    /// empty and no `GpuWrite` was prepended by `card_steps`.
    pub(super) has_placed: bool,
    pub(super) scanned_placed: bool,
    pub(super) pre_front_ready: bool,
    pub(super) front_has_run: bool,
    pub(super) pre_front_written: ByCopy<u32>,
    pub(super) pre_front_due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// Ranges whose `shadow.asked_ahead()` became true after `build_summary()`.
    pub(super) extra_ask_ranges: Vec<(usize, usize)>,
    /// All `(shadow_ptr, lo, hi)` `Step::GpuWrite` ranges across `runs`,
    /// collected during `copy_spans` so `cross::plan` avoids re-locking lists.
    pub(super) gpu_write_ranges: Vec<(usize, usize, usize)>,
    pub(super) gpu_writes_seen: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    pub(super) declared: Vec<Declared>,
    pub(super) declared_at: ByCopy<usize>,
    /// Scratch for last-write deduplication, independent of readback ranges.
    resident_seen: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Write-combined GPU-resident writes (`Step::GpuWriteResident`) collected
    /// during `run_deferred` and committed into `GPU_RESIDENT_MAP` strictly in
    /// `Host::submit` order (after `cross::plan` resolves prior writers).
    pub(super) resident_writes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Reusable write-set scratch `W` (`[(dst, end), ...64 KiB physical aliases]`)
    /// for [`Batch::title_written_range`] (`C1` Phase 1, zero per-write alloc).
    alias_scratch: Vec<(usize, usize)>,
    /// Unresolved local write ranges applied since the last full [`Batch::flush`],
    /// used by [`Batch::add`] to prevent coalescing a pending refresh across a
    /// local write boundary (Codex §C3).
    local_write_ranges: Vec<(usize, usize)>,
    /// Reusable scratch for overlapping `due` textures during local flush.
    local_flush_due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// Reusable scratch for overlapping `refreshes` extracted via `swap_remove`.
    local_flush_refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
}

thread_local! {
    /// The last submission's [`Batch`] on this thread, emptied, with the
    /// room its tables and lists grew to: some 28 submissions a frame
    /// each made them anew, grown from nothing (hash tables rehashed as
    /// they grew, about 2% of the submitting thread in profile-y-prof60).
    static SPARE_BATCH: std::cell::Cell<Option<Batch>> = const { std::cell::Cell::new(None) };
}

/// Whether the copies that a submission's shaders write are brought up to
/// date together, on several threads, ahead of its steps.
///
/// 580 copies a frame, one after the other on the submitting thread, 3.4 to
/// 6.5 ms (session play-1125-0203).
pub(super) fn ahead_of_writes() -> bool {
    wide_refresh()
}

/// Whether everything a submission refreshes is brought up to date in one go,
/// on several threads, ahead of its steps (`VICTORY_REFRESH_FRONT=1`, and with
/// `VICTORY_JOIN_PARTS`, which needs it; else in groups where the steps ask
/// for it). Measured on its own at nothing (run submit-1: refreshes 17.1 ms a
/// frame without, 18.3 with).
///
/// A submission's refreshes were done in up to five groups one after the other
/// (the copies its shaders write, those between its steps, what is left),
/// each ending with the threads waiting for the last copy; and the submitting
/// thread went over all the steps once for each question it has (what to ask
/// about, what flights may write too, what shaders write). A refresh may come
/// earlier than its step: the title's bytes are the same until a step writes
/// title memory, and behind such a step everything is asked for again, as it
/// was.
pub(super) fn refresh_front() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    ahead_of_writes() && (joins_asked().0 > 1 || *ON.get_or_init(|| crate::switch::on("VICTORY_REFRESH_FRONT")))
}

/// Whether giant buffer refresh spans (`> 4 MiB`) in [`Batch::refresh_front`]
/// are split along 4 MiB `GUARDS[shard]` / `file_cpu::CHUNK_BYTES` boundaries
/// across `victory-wide` workers (`VICTORY_SPLIT_GIANT_SPANS=0` disables).
pub(super) fn split_giant_spans_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::toggled!("VICTORY_SPLIT_GIANT_SPANS"))
}

/// Chunk size (`128 KiB` = `2 * 64 KiB` pages) for Phase B work-stealing of
/// confirmed-dirty large spans in [`Batch::refresh_front`]. Power-of-two page
/// alignment ensures every interior chunk satisfies `all_whole_pages` in
/// `Shadow::copy_stale_lockfree` without touching `Shadow::copy_lock`.
pub(super) const STEAL_CHUNK: usize = 128 << 10;

/// Minimum span size (`> 256 KiB`, yielding `>= 3` chunks) to defer a
/// confirmed-dirty large span to Phase B work-stealing so smaller `128..=256 KiB`
/// spans execute inline without paying a second `wide_each_scoped` barrier.
pub(super) const STEAL_MIN_SPAN: usize = 256 << 10;

/// Opt-in (`VICTORY_LOCAL_REFRESH=1`, default off): Codex Order 7 `C1` Phase 1
/// address-local refresh in [`Batch::title_written_range`], flushing only
/// pending refreshes and texture stagings whose spans intersect the written
/// range `W` (including 64 KiB physical aliases) instead of flushing all
/// unrelated shadows in the submission.
pub(super) fn local_refresh_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::asked_for!("VICTORY_LOCAL_REFRESH"))
}

#[inline]
fn ranges_intersect(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    ranges.iter().any(|&(a, b)| from < b && to > a)
}

/// Opt-in (`VICTORY_REFRESH_STEAL=1`, default off): whether confirmed-dirty
/// large spans (`> 256 KiB`) in [`Batch::refresh_front`] are split into
/// `128 KiB` chunks after Phase A metadata sift and drained in Phase B across
/// all `victory-wide` workers. Kept opt-in after Wave 11 pre-screen (`#370`)
/// measured `0.65–0.68x` (`80.1 -> 118.5 us`) due to the second
/// `wide_each_scoped` barrier (`~38–47 us`).
pub(super) fn refresh_steal_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::asked_for!("VICTORY_REFRESH_STEAL"))
}

/// Splits `[from, to)` along `chunk`-aligned (power-of-two) boundaries and
/// appends `(span_idx, c_from, c_to)` entries to `out` with zero gaps or
/// overlap.
pub(super) fn push_steal_chunks(
    out: &mut Vec<(usize, usize, usize)>,
    span_idx: usize,
    from: usize,
    to: usize,
    chunk: usize,
) {
    debug_assert!(chunk.is_power_of_two());
    if from >= to {
        return;
    }
    let first_end = ((from / chunk) + 1).saturating_mul(chunk).min(to);
    out.push((span_idx, from, first_end));
    let mut at = first_end;
    while at < to {
        let next = at.saturating_add(chunk).min(to);
        out.push((span_idx, at, next));
        at = next;
    }
}

/// Power-of-two byte stripe for [`split_giant_spans`] (`VICTORY_GIANT_STRIPE_KB`,
/// default `1024` = 1 MiB, clamped to `256 KiB ..= 16 MiB`).
pub(super) fn giant_stripe() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let kb = std::env::var("VICTORY_GIANT_STRIPE_KB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1024)
            .clamp(256, 16 * 1024)
            .next_power_of_two();
        kb << 10
    })
}

/// Power-of-two byte stripe for **confirmed-dirty** non-write-watched (`ww=0`)
/// carded buffer spans in [`Batch::refresh_front`]
/// (`VICTORY_GUARDED_DIRTY_STRIPE_KB`, default `0` = disabled).
/// Live measurement (`12668` vs `23036`) showed 256 KiB splitting added
/// `+1,867..+3,405` sub-spans/f and `+0.90..+1.60 ms/f` because serial
/// `nothing_new_raw` + 4x `ensure_asked` calls outweighed parallel fanout;
/// kept as an opt-in knob.
pub(super) fn guarded_dirty_stripe() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let kb = std::env::var("VICTORY_GUARDED_DIRTY_STRIPE_KB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if kb == 0 {
            return 0;
        }
        kb.clamp(64, 4 * 1024).next_power_of_two() << 10
    })
}

/// Cost-aware LPT priority tier for large spans in [`Batch::refresh_front`]:
/// - `0`: `!asked_ahead && !unwatched && !carded` (`ww=0, card=0` — heaviest alias-VP stragglers)
/// - `1`: `!asked_ahead && !unwatched && carded` (`ww=0, card=1` — guarded-view carded spans)
/// - `2`: `asked_ahead || unwatched` (`ww=1` / unwatched — fast no-ops or pure memcpy)
#[inline]
pub(super) fn front_large_tier(asked_ahead: bool, unwatched: bool, carded: bool) -> u8 {
    if !asked_ahead && !unwatched && !carded {
        0
    } else if !asked_ahead && !unwatched {
        1
    } else {
        2
    }
}

/// Splits any `(span_idx, from, to)` entry wider than `stripe` (power of two,
/// 1 MiB in production) at `stripe`-aligned boundaries so giant buffer refreshes
/// fan out evenly across `victory-wide` without single-thread straggler tails.
/// Returns the number of extra sub-spans appended.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn split_giant_spans(spans: &mut Vec<(usize, usize, usize)>, stripe: usize) -> usize {
    split_giant_spans_from(spans, 0, stripe)
}

/// Filters clean `ww=0, card=1` large spans (when `check_clean` is true) and
/// splits only **confirmed-dirty** `ww=0, card=1` spans wider than `dirty_stripe`
/// at `dirty_stripe`-aligned boundaries. Returns `(extra_spans, clean_dropped)`.
pub(super) fn split_dirty_guarded_card_spans(
    spans: &mut Vec<(usize, usize, usize)>,
    start: usize,
    dirty_stripe: usize,
    check_clean: bool,
    is_guarded_card: impl Fn(usize) -> bool,
    is_clean: impl Fn(usize, usize, usize) -> bool,
) -> (usize, u64) {
    debug_assert!(dirty_stripe.is_power_of_two());
    let orig_len = spans.len();
    let mut write = start;
    let mut extra_buf: Vec<(usize, usize, usize)> = Vec::new();
    let mut clean_dropped = 0u64;
    for read in start..orig_len {
        let (idx, from, to) = spans[read];
        if is_guarded_card(idx) && to.saturating_sub(from) > dirty_stripe {
            if check_clean && is_clean(idx, from, to) {
                clean_dropped += 1;
                continue;
            }
            let first_end = ((from / dirty_stripe) + 1).saturating_mul(dirty_stripe).min(to);
            spans[write] = (idx, from, first_end);
            write += 1;
            let mut at = first_end;
            while at < to {
                let next = at.saturating_add(dirty_stripe).min(to);
                extra_buf.push((idx, at, next));
                at = next;
            }
        } else {
            spans[write] = (idx, from, to);
            write += 1;
        }
    }
    spans.truncate(write);
    let extra = extra_buf.len();
    spans.extend(extra_buf);
    (extra, clean_dropped)
}

fn split_giant_spans_from(spans: &mut Vec<(usize, usize, usize)>, start: usize, stripe: usize) -> usize {
    debug_assert!(stripe.is_power_of_two());
    let orig_len = spans.len();
    let mut extra = 0usize;
    for i in start..orig_len {
        let (idx, from, to) = spans[i];
        if to.saturating_sub(from) <= stripe {
            continue;
        }
        let first_end = ((from / stripe) + 1).saturating_mul(stripe).min(to);
        spans[i] = (idx, from, first_end);
        let mut at = first_end;
        while at < to {
            let next = at.saturating_add(stripe).min(to);
            spans.push((idx, at, next));
            extra += 1;
            at = next;
        }
    }
    extra
}

/// Start the largest texture first in this CPU worker batch, leaving every
/// other job in its original order. The byte count is an estimate: even a
/// large texture may already be current. No GPU command list is reordered.
pub(super) fn largest_first<T>(jobs: &mut [T], bytes: impl Fn(&T) -> usize) {
    let Some((first, rest)) = jobs.split_first() else { return };
    let (mut best, mut size) = (0, bytes(first));
    for (i, job) in rest.iter().enumerate() {
        let n = bytes(job);
        if n > size {
            best = i + 1;
            size = n;
        }
    }
    jobs[..=best].rotate_right(1);
}

/// Per copy what is refreshed in front of a submission's steps, as
/// [`written_spans`]'s but of all copies, up to the copy's first write by
/// shaders in each part of the submission (`Touch::Part`: another begins).
/// What a part refreshes of a copy it has given to its shaders stays where it
/// stands: around what they write. What a later part refreshes is the
/// title's bytes of before either.
#[cfg(test)]
pub(super) fn front_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    front_spans_into(steps, &mut at, &mut spans, &mut given);
    spans
}

#[allow(dead_code)]
pub(super) fn front_spans_into(
    steps: impl Iterator<Item = Touch>,
    at: &mut ByCopy<usize>,
    spans: &mut Vec<(usize, usize, usize)>,
    given: &mut Vec<u32>,
) {
    at.clear();
    spans.clear();
    given.clear();
    let mut last = usize::MAX;
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                // (Most come several times on end.)
                let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
                    last
                } else {
                    *at.entry(copy).or_insert_with(|| {
                        spans.push((copy, usize::MAX, 0));
                        given.push(0);
                        spans.len() - 1
                    })
                };
                last = i;
                // Never hoist a refresh ahead of an earlier GPU write to the
                // same copy in ANY part of a joined submission (`VICTORY_JOIN_PARTS`):
                // hoisting across a prior part's `GpuWrite` puts stale pre-write
                // bytes into `self.ahead` and can drop or clobber post-write data.
                if given[i] == 0 {
                    let span = &mut spans[i];
                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                }
            }
            Touch::Write(copy) => {
                let i = *at.entry(copy).or_insert_with(|| {
                    spans.push((copy, usize::MAX, 0));
                    given.push(0);
                    spans.len() - 1
                });
                given[i] = 1;
            }
            Touch::Title => break,
            Touch::Part | Touch::Nothing => {}
        }
    }
    spans.retain(|s| s.1 < s.2);
}

/// What a step is to the copies' refreshes, for [`written_spans`].
pub(super) enum Touch {
    /// A refresh of a copy (by address), from, to.
    Refresh(usize, usize, usize),
    /// The copy is given to shaders.
    Write(usize),
    /// Title memory is written. The callers stop their walk there instead
    /// (`refresh_ahead`); the tests of [`written_spans`] use it.
    #[cfg_attr(not(test), allow(dead_code))]
    Title,
    Nothing,
    /// Another part of the submission begins.
    #[cfg_attr(not(test), allow(dead_code))]
    Part,
}

/// Of `steps`, up to the first that writes title memory: the copies given to
/// shaders, each with the range its refreshes before that cover.
pub(super) fn written_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    // (From, to, given to shaders.)
    let mut spans: ByCopy<(usize, usize, bool)> = ByCopy::default();
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                let span = spans.entry(copy).or_insert((from, to, false));
                if !span.2 {
                    (span.0, span.1) = (span.0.min(from), span.1.max(to));
                }
            }
            // (Not refreshed before: nothing of it is due.)
            Touch::Write(copy) => {
                if let Some(span) = spans.get_mut(&copy) {
                    span.2 = true;
                }
            }
            Touch::Title => break,
            Touch::Nothing | Touch::Part => {}
        }
    }
    spans.into_iter().filter(|(_, s)| s.2).map(|(copy, (from, to, _))| (copy, from, to)).collect()
}

#[cfg(test)]
#[path = "../../tests/unit/host/written_spans_tests.rs"]
mod written_spans_tests;

/// Whether the fills of a submission's upload memory are done together on
/// several threads (`VICTORY_WIDE_FILLS=0`: one after the other, where the
/// lists name them).
impl Batch {
    /// This thread's last one, emptied ([`SPARE_BATCH`]), or a new one.
    pub(super) fn reused() -> Batch {
        SPARE_BATCH.take().unwrap_or_default()
    }

    /// Emptied (the room kept) for the thread's next submission.
    pub(super) fn give_back(mut self) {
        self.refreshes.clear();
        self.index.clear();
        self.textures.clear();
        self.due.clear();
        self.placed.clear();
        self.fills.clear();
        self.ahead.clear();
        self.ahead_active = false;
        self.ahead_snap.clear();
        self.ahead_snap_epoch = 0;
        self.last_ahead = (0, 0, 0);
        self.front = false;
        self.post_write = false;
        // SAFETY: `self.spans` holds borrowed `NonNull<Shadow>` entries valid
        // only while `runs` is alive; clearing before returning to `SPARE_BATCH`
        // guarantees no dangling pointer ever survives `Host::submit`.
        self.spans.clear();
        self.spans_at.clear();
        self.spans_l1.clear();
        self.seen_coming_bundles.clear();
        self.noncarded_spans.clear();
        self.noncarded_bloom.clear();
        self.pending_spans.clear();
        self.spans_min = usize::MAX;
        self.spans_max = 0;
        self.ranges.clear();
        self.touches.clear();
        self.front_at.clear();
        self.fallback_front_spans.clear();
        self.fallback_front_given.clear();
        self.front_work.clear();
        self.front_large_t0.clear();
        self.front_large_t1.clear();
        self.front_large_t2.clear();
        self.front_title_writes.clear();
        self.deferred_preupload.clear();
        self.has_placed = false;
        self.scanned_placed = false;
        self.pre_front_ready = false;
        self.front_has_run = false;
        self.pre_front_written.clear();
        self.pre_front_due.clear();
        self.extra_ask_ranges.clear();
        self.gpu_write_ranges.clear();
        self.gpu_writes_seen.clear();
        self.declared.clear();
        self.declared_at.clear();
        self.resident_writes.clear();
        self.alias_scratch.clear();
        self.local_write_ranges.clear();
        self.local_flush_due.clear();
        self.local_flush_refreshes.clear();
        SPARE_BATCH.set(Some(self));
    }

    pub(super) fn note_gpu_write(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) -> bool {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if !self.gpu_writes_seen.insert((key, address, len)) {
            return false;
        }
        let i = *self.declared_at.entry(key).or_insert_with(|| {
            self.declared.push((shadow.clone(), Vec::new()));
            self.declared.len() - 1
        });
        self.declared[i].1.push((address, address + len));
        true
    }

    pub(super) fn take_declared(&mut self) -> Vec<Declared> {
        self.declared_at.clear();
        self.gpu_writes_seen.clear();
        std::mem::take(&mut self.declared)
    }

    pub(super) fn note_gpu_write_resident(
        &mut self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let end = address.saturating_add(len);
        if address >= end {
            return;
        }
        // There is no consumer of this list before publication. A complete
        // overwrite replaces the previous owner; never bridge a gap.
        if let Some((prev, lo, hi)) = self.resident_writes.last_mut() {
            if address == *lo && end == *hi {
                if !std::sync::Arc::ptr_eq(prev, shadow) {
                    *prev = shadow.clone();
                }
                return;
            }
            if std::sync::Arc::ptr_eq(prev, shadow) && address <= *hi && *lo <= end {
                *lo = (*lo).min(address);
                *hi = (*hi).max(end);
                return;
            }
        }
        self.resident_writes.push((shadow.clone(), address, end));
    }

    pub(super) fn take_resident_writes(&mut self) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
        let mut writes = std::mem::take(&mut self.resident_writes);
        if writes.len() > 1 {
            // Keep the LAST occurrence of each exact range, irrespective of
            // shadow. Partly overlapping ranges must replay in original order.
            writes.reverse();
            writes.retain(|&(_, lo, hi)| self.resident_seen.insert((lo, hi)));
            self.resident_seen.clear();
            writes.reverse();
        }
        writes
    }

    #[inline(always)]
    fn ensure_span(
        &mut self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        key: usize,
        from: usize,
        to: usize,
        noncarded_hint: Option<bool>,
    ) -> usize {
        if let Some(at) = self.spans_l1.get(key) {
            return at;
        }
        let at = match self.spans_at.entry(key) {
            std::collections::hash_map::Entry::Occupied(at) => *at.get(),
            std::collections::hash_map::Entry::Vacant(place) => {
                let idx = self.spans.len();
                place.insert(idx);
                let is_noncarded = noncarded_hint.unwrap_or_else(|| !shadow.carded() && !shadow.in_place());
                if is_noncarded {
                    self.noncarded_spans.push((key, idx as u32));
                    self.noncarded_bloom.insert(key);
                }
                if crate::shadow::maybe_writes_pending(key) && shadow.writes_pending() {
                    self.pending_spans.push(idx as u32);
                }
                let given_flag = if !self.pre_front_written.is_empty()
                    && self.pre_front_written.contains_key(&key)
                {
                    SPAN_GIVEN
                } else {
                    0
                };
                self.spans.push(SpanSlot::new(shadow, from, to, given_flag));
                idx
            }
        };
        self.spans_l1.put(key, at);
        at
    }

    /// Per copy that `runs` refresh, the span of all its refreshes, into
    /// [`Batch::spans`]: the submission's one asking asks about those
    /// ([`crate::watch::ask_once`]), and behind flights those of copies
    /// shaders may be writing are looked at ([`Batch::stale_under_flights`]).
    /// Also pre-populates [`Batch::refresh_front`] spans (honouring `parts`
    /// boundaries for joined submissions), due textures, and `has_placed` in
    /// the same pass so `refresh_front` skips a redundant 220-list walk.
    pub(super) fn copy_spans(&mut self, runs: &[&HostList], _parts: &[usize]) {
        self.spans.clear();
        self.spans_at.clear();
        self.spans_l1.clear();
        self.seen_coming_bundles.clear();
        self.ahead_active = false;
        self.noncarded_spans.clear();
        self.noncarded_bloom.clear();
        self.pending_spans.clear();
        self.spans_min = usize::MAX;
        self.spans_max = 0;
        self.fallback_front_spans.clear();
        self.fallback_front_given.clear();
        self.front_title_writes.clear();
        self.pre_front_written.clear();
        self.pre_front_due.clear();
        self.extra_ask_ranges.clear();
        self.gpu_write_ranges.clear();
        self.textures.clear();
        self.has_placed = false;
        self.scanned_placed = true;
        self.pre_front_ready = refresh_front();
        self.front_has_run = false;
        let collect_textures = self.pre_front_ready && wide_refresh();
        // (Most come several times on end.)
        let mut last = (0, 0);
        // Track title-memory writes (`Step::Copy`, `Step::Placed`, `Step::Run`)
        // so `refresh_front` never hoists a post-write refresh ahead of the
        // copy/run that populates those title bytes.
        let mut front_stop_all = false;
        let mut front_tw_min = usize::MAX;
        let mut front_tw_max = 0usize;
        let mut cb_state = (false, 0usize, 0usize);
        for list in runs {
            let mut def = list.deferred();
            let coming_split = def.coming_bundle.as_ref().and_then(|(at, cb)| {
                let split = (*at).min(def.copies.len());
                if split == 0 {
                    return None;
                }
                let copies_len = def.copies.len();
                // O(1) fast-skip: when the list's summary covers all copies and
                // records zero writes/placed/runs, `copies[..split]` cannot
                // contain a pre-write barrier.
                if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == copies_len)
                    && summary.gpu_writes.is_empty()
                    && summary.gpu_write_ranges.is_empty()
                    && summary.title_writes.is_empty()
                    && !summary.has_placed
                    && !summary.has_run
                {
                    return None;
                }
                let has_pre_write = def.copies[..split]
                    .iter()
                    .any(|s| {
                        matches!(
                            s,
                            Step::Copy(..)
                                | Step::Placed(_)
                                | Step::Run(_)
                                | Step::GpuWrite(..)
                                | Step::GpuWriteResident(..)
                        )
                    });
                has_pre_write.then_some((split, cb.clone()))
            });
            if let Some((split, cb)) = coming_split {
                let copies_len = def.copies.len();
                if let Some(summary) = def.summary.as_mut().filter(|s| s.copies_len == copies_len) {
                    for (shadow, all_from, all_to, _, _, flags) in &mut summary.spans {
                        if (*flags & 24) == 0 && shadow.asked_ahead() && *all_from < *all_to {
                            *flags |= 8;
                            summary.ask_ranges.push((*all_from, *all_to));
                            self.extra_ask_ranges.push((*all_from, *all_to));
                        }
                    }
                }
                let visit_step = |this: &mut Self,
                                  st: &mut ((usize, usize), bool, usize, usize),
                                  step: &Step| match step {
                    Step::Refresh(shadow, address, len) => {
                        let (from, to) = (*address, *address + *len);
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let at = if st.0.0 == key && key != 0 {
                            st.0.1
                        } else {
                            this.ensure_span(shadow, key, from, to, None)
                        };
                        st.0 = (key, at);
                        let span = &mut this.spans[at];
                        (span.from, span.to) = (span.from.min(from), span.to.max(to));
                        if from < to {
                            this.spans_min = this.spans_min.min(from);
                            this.spans_max = this.spans_max.max(to);
                        }
                        if !st.1 && (span.flags & SPAN_GIVEN) == 0 {
                            if to > st.2
                                && from < st.3
                                && this.front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                            {
                                span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                            } else {
                                (span.pre_from, span.pre_to) = (span.pre_from.min(from), span.pre_to.max(to));
                            }
                        } else {
                            span.flags |= SPAN_POST_REFRESH;
                        }
                    }
                    Step::GpuWrite(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        this.pre_front_written.insert(key, 1);
                        if let Some(span_idx) = this.spans_l1.get(key).or_else(|| this.spans_at.get(&key).copied()) {
                            this.spans[span_idx].flags |= SPAN_GIVEN;
                        }
                        if *len > 0 {
                            this.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                        }
                    }
                    Step::GpuWriteResident(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        this.pre_front_written.insert(key, 1);
                        if let Some(span_idx) = this.spans_l1.get(key).or_else(|| this.spans_at.get(&key).copied()) {
                            this.spans[span_idx].flags |= SPAN_GIVEN;
                        }
                        if *len > 0 {
                            this.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                        }
                    }
                    &Step::Copy(dst, _, len) if len > 0 => {
                        if !st.1 {
                            let end = dst.saturating_add(len);
                            st.2 = st.2.min(dst);
                            st.3 = st.3.max(end);
                            this.front_title_writes.push((dst, end));
                        }
                    }
                    Step::Placed(p) => {
                        this.has_placed = true;
                        if !st.1 && p.len > 0 {
                            let end = p.dst.saturating_add(p.len);
                            st.2 = st.2.min(p.dst);
                            st.3 = st.3.max(end);
                            this.front_title_writes.push((p.dst, end));
                        }
                    }
                    Step::Run(_) => {
                        st.1 = true;
                        this.front_has_run = true;
                    }
                    Step::Texture(staging) if collect_textures && !st.1 => {
                        let (t_from, t_len) = staging.memory();
                        let t_to = t_from.saturating_add(t_len);
                        if !this.front_title_writes.iter().any(|&(a, b)| a < t_to && b > t_from)
                            && this.staging_due(staging)
                        {
                            this.pre_front_due.push(staging.clone());
                        }
                    }
                    _ => {}
                };
                let mut st = (last, front_stop_all, front_tw_min, front_tw_max);
                for step in &def.copies[..split] {
                    visit_step(self, &mut st, step);
                }
                let stop_now = st.1;
                let tw_min = st.2;
                let tw_max = st.3;
                let mut b_last = st.0;
                for (shadow, from, to, flags) in &cb.spans {
                    if (*flags & 24) == 0 && shadow.asked_ahead() && *from < *to {
                        self.extra_ask_ranges.push((*from, *to));
                    }
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    let at = if b_last.0 == key && key != 0 {
                        b_last.1
                    } else {
                        self.ensure_span(shadow, key, *from, *to, Some((*flags & 4) != 0))
                    };
                    b_last = (key, at);
                    let span = &mut self.spans[at];
                    (span.from, span.to) = (span.from.min(*from), span.to.max(*to));
                    if *from < *to {
                        self.spans_min = self.spans_min.min(*from);
                        self.spans_max = self.spans_max.max(*to);
                    }
                    if !stop_now && (span.flags & SPAN_GIVEN) == 0 {
                        if *to > tw_min
                            && *from < tw_max
                            && self.front_title_writes.iter().any(|&(a, b)| a < *to && b > *from)
                        {
                            span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                        } else {
                            (span.pre_from, span.pre_to) = (span.pre_from.min(*from), span.pre_to.max(*to));
                        }
                    } else {
                        span.flags |= SPAN_POST_REFRESH;
                    }
                }
                st.0 = b_last;
                for step in &def.copies[split..] {
                    visit_step(self, &mut st, step);
                }
                (last, front_stop_all, front_tw_min, front_tw_max) = st;
                continue;
            }
            if let Some((_, cb)) = &def.coming_bundle {
                // Under an unchanged front-barrier state `(front_stop_all,
                // front_title_writes.len(), pre_front_written.len())`, folding
                // the exact same `Arc<ComingBundle>` pointer a second time in
                // one submission is 100% idempotent — even after `GpuWrite`s.
                let cur_state = (front_stop_all, self.front_title_writes.len(), self.pre_front_written.len());
                if cur_state != cb_state {
                    self.seen_coming_bundles.clear();
                    cb_state = cur_state;
                }
                let cb_ptr = std::sync::Arc::as_ptr(cb) as usize;
                if !self.seen_coming_bundles.contains(&cb_ptr) {
                    self.seen_coming_bundles.push(cb_ptr);
                    if !front_stop_all && self.front_title_writes.is_empty() && self.pre_front_written.is_empty() {
                        if self.spans.is_empty() && cb.unique_keys {
                            // W5-A2: Zero-thrash bulk-load of a unique `ComingBundle`
                            // into an empty `Batch`: bypasses `SpansL1::get`/`put` so
                            // L1d stays hot for `summary.spans`, merges precomputed
                            // `noncarded_bloom`/`noncarded_indices`/`spans_bounds` in
                            // O(1), and filters `writes_pending` via L1d Bloom.
                            self.spans.reserve(cb.spans.len());
                            self.spans_at.reserve(cb.spans.len());
                            for (idx, (shadow, from, to, flags)) in cb.spans.iter().enumerate() {
                                if (*flags & 24) == 0 && shadow.asked_ahead() && *from < *to {
                                    self.extra_ask_ranges.push((*from, *to));
                                }
                                let key = std::sync::Arc::as_ptr(shadow) as usize;
                                self.spans_at.insert(key, idx);
                                if crate::shadow::maybe_writes_pending(key) && shadow.writes_pending() {
                                    self.pending_spans.push(idx as u32);
                                }
                                self.spans.push(SpanSlot::with_pre(shadow, *from, *to, *from, *to, 0));
                            }
                            self.noncarded_bloom.merge_from(&cb.noncarded_bloom);
                            self.noncarded_spans.extend_from_slice(&cb.noncarded_indices);
                            self.spans_min = self.spans_min.min(cb.spans_bounds.0);
                            self.spans_max = self.spans_max.max(cb.spans_bounds.1);
                            last = (0, 0);
                        } else {
                            for (shadow, from, to, flags) in &cb.spans {
                                if (*flags & 24) == 0 && shadow.asked_ahead() && *from < *to {
                                    self.extra_ask_ranges.push((*from, *to));
                                }
                                let key = std::sync::Arc::as_ptr(shadow) as usize;
                                let at = if last.0 == key && key != 0 {
                                    last.1
                                } else {
                                    self.ensure_span(shadow, key, *from, *to, Some((*flags & 4) != 0))
                                };
                                last = (key, at);
                                let span = &mut self.spans[at];
                                (span.from, span.to) = (span.from.min(*from), span.to.max(*to));
                                (span.pre_from, span.pre_to) = (span.pre_from.min(*from), span.pre_to.max(*to));
                                if *from < *to {
                                    self.spans_min = self.spans_min.min(*from);
                                    self.spans_max = self.spans_max.max(*to);
                                }
                            }
                        }
                    } else {
                        for (shadow, from, to, flags) in &cb.spans {
                            if (*flags & 24) == 0 && shadow.asked_ahead() && *from < *to {
                                self.extra_ask_ranges.push((*from, *to));
                            }
                            let key = std::sync::Arc::as_ptr(shadow) as usize;
                            let at = if last.0 == key && key != 0 {
                                last.1
                            } else {
                                self.ensure_span(shadow, key, *from, *to, Some((*flags & 4) != 0))
                            };
                            last = (key, at);
                            let span = &mut self.spans[at];
                            (span.from, span.to) = (span.from.min(*from), span.to.max(*to));
                            if *from < *to {
                                self.spans_min = self.spans_min.min(*from);
                                self.spans_max = self.spans_max.max(*to);
                            }
                            if !front_stop_all && (span.flags & SPAN_GIVEN) == 0 {
                                if *to > front_tw_min
                                    && *from < front_tw_max
                                    && self.front_title_writes.iter().any(|&(a, b)| a < *to && b > *from)
                                {
                                    span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                                } else {
                                    (span.pre_from, span.pre_to) = (span.pre_from.min(*from), span.pre_to.max(*to));
                                }
                            } else {
                                span.flags |= SPAN_POST_REFRESH;
                            }
                        }
                    }
                }
            }
            let copies_len = def.copies.len();
            if let Some(summary) = def.summary.as_mut().filter(|s| s.copies_len == copies_len) {
                if !front_stop_all && self.front_title_writes.is_empty() && self.pre_front_written.is_empty() {
                    for (shadow, all_from, all_to, pre_from, pre_to, flags) in &mut summary.spans {
                        if (*flags & 24) == 0 && shadow.asked_ahead() && *all_from < *all_to {
                            *flags |= 8;
                            summary.ask_ranges.push((*all_from, *all_to));
                            self.extra_ask_ranges.push((*all_from, *all_to));
                        }
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let at = if last.0 == key && key != 0 {
                            last.1
                        } else {
                            self.ensure_span(shadow, key, *all_from, *all_to, Some((*flags & 4) != 0))
                        };
                        last = (key, at);
                        let span = &mut self.spans[at];
                        (span.from, span.to) = (span.from.min(*all_from), span.to.max(*all_to));
                        if *all_from < *all_to {
                            self.spans_min = self.spans_min.min(*all_from);
                            self.spans_max = self.spans_max.max(*all_to);
                        }
                        if (*flags & 2) != 0 {
                            span.flags |= SPAN_POST_REFRESH;
                        }
                        if (span.flags & SPAN_GIVEN) == 0 {
                            if *pre_from < *pre_to {
                                (span.pre_from, span.pre_to) = (span.pre_from.min(*pre_from), span.pre_to.max(*pre_to));
                            }
                            if (*flags & 1) != 0 {
                                span.flags |= SPAN_GIVEN;
                            }
                        } else {
                            span.flags |= SPAN_POST_REFRESH;
                        }
                    }
                } else {
                    for (shadow, all_from, all_to, pre_from, pre_to, flags) in &mut summary.spans {
                        if (*flags & 24) == 0 && shadow.asked_ahead() && *all_from < *all_to {
                            *flags |= 8;
                            summary.ask_ranges.push((*all_from, *all_to));
                            self.extra_ask_ranges.push((*all_from, *all_to));
                        }
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let at = if last.0 == key && key != 0 {
                            last.1
                        } else {
                            self.ensure_span(shadow, key, *all_from, *all_to, Some((*flags & 4) != 0))
                        };
                        last = (key, at);
                        let span = &mut self.spans[at];
                        (span.from, span.to) = (span.from.min(*all_from), span.to.max(*all_to));
                        if *all_from < *all_to {
                            self.spans_min = self.spans_min.min(*all_from);
                            self.spans_max = self.spans_max.max(*all_to);
                        }
                        if (*flags & 2) != 0 {
                            span.flags |= SPAN_POST_REFRESH;
                        }
                        if !front_stop_all && (span.flags & SPAN_GIVEN) == 0 {
                            if *pre_from < *pre_to {
                                if *pre_to > front_tw_min
                                    && *pre_from < front_tw_max
                                    && self.front_title_writes.iter().any(|&(a, b)| a < *pre_to && b > *pre_from)
                                {
                                    span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                                } else {
                                    (span.pre_from, span.pre_to) =
                                        (span.pre_from.min(*pre_from), span.pre_to.max(*pre_to));
                                }
                            }
                            if (*flags & 1) != 0 {
                                span.flags |= SPAN_GIVEN;
                            }
                        } else {
                            span.flags |= SPAN_POST_REFRESH;
                        }
                    }
                }
                if collect_textures && !front_stop_all {
                    for (staging, t_from, t_to) in &summary.textures {
                        let tw_hit = *t_to > front_tw_min
                            && *t_from < front_tw_max
                            && self.front_title_writes.iter().any(|&(a, b)| a < *t_to && b > *t_from);
                        if !tw_hit && self.staging_due(staging) {
                            self.pre_front_due.push(staging.clone());
                        }
                    }
                }
                for &key in &summary.gpu_writes {
                    self.pre_front_written.insert(key, 1);
                    if let Some(at) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied()) {
                        self.spans[at].flags |= SPAN_GIVEN;
                    }
                }
                if !summary.gpu_write_ranges.is_empty() {
                    self.gpu_write_ranges.extend_from_slice(&summary.gpu_write_ranges);
                }
                if summary.has_placed {
                    self.has_placed = true;
                }
                if !front_stop_all && !summary.title_writes.is_empty() {
                    for &(a, b) in &summary.title_writes {
                        front_tw_min = front_tw_min.min(a);
                        front_tw_max = front_tw_max.max(b);
                    }
                    self.front_title_writes.extend_from_slice(&summary.title_writes);
                }
                if summary.has_run {
                    front_stop_all = true;
                    self.front_has_run = true;
                }
                continue;
            }
            for step in &def.copies {
                match step {
                    Step::Refresh(shadow, address, len) => {
                        let (from, to) = (*address, *address + *len);
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        let at = if last.0 == key && key != 0 {
                            last.1
                        } else {
                            self.ensure_span(shadow, key, from, to, None)
                        };
                        last = (key, at);
                        let span = &mut self.spans[at];
                        (span.from, span.to) = (span.from.min(from), span.to.max(to));
                        if from < to {
                            self.spans_min = self.spans_min.min(from);
                            self.spans_max = self.spans_max.max(to);
                        }
                        if !front_stop_all && (span.flags & SPAN_GIVEN) == 0 {
                            if !self.front_title_writes.is_empty()
                                && self.front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                            {
                                span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                            } else {
                                (span.pre_from, span.pre_to) = (span.pre_from.min(from), span.pre_to.max(to));
                            }
                        } else {
                            span.flags |= SPAN_POST_REFRESH;
                        }
                    }
                    Step::GpuWrite(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        self.pre_front_written.insert(key, 1);
                        if let Some(span_idx) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied()) {
                            self.spans[span_idx].flags |= SPAN_GIVEN;
                        }
                        if *len > 0 {
                            self.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                        }
                    }
                    Step::GpuWriteResident(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        self.pre_front_written.insert(key, 1);
                        if let Some(span_idx) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied()) {
                            self.spans[span_idx].flags |= SPAN_GIVEN;
                        }
                        if *len > 0 {
                            self.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                        }
                    }
                    &Step::Copy(dst, _, len) if len > 0 => {
                        if !front_stop_all {
                            let end = dst.saturating_add(len);
                            front_tw_min = front_tw_min.min(dst);
                            front_tw_max = front_tw_max.max(end);
                            self.front_title_writes.push((dst, end));
                        }
                    }
                    Step::Placed(p) => {
                        self.has_placed = true;
                        if !front_stop_all && p.len > 0 {
                            let end = p.dst.saturating_add(p.len);
                            front_tw_min = front_tw_min.min(p.dst);
                            front_tw_max = front_tw_max.max(end);
                            self.front_title_writes.push((p.dst, end));
                        }
                    }
                    Step::Run(_) => {
                        front_stop_all = true;
                        self.front_has_run = true;
                    }
                    Step::Texture(staging) if collect_textures && !front_stop_all => {
                        let (t_from, t_len) = staging.memory();
                        let t_to = t_from.saturating_add(t_len);
                        if !self.front_title_writes.iter().any(|&(a, b)| a < t_to && b > t_from)
                            && self.staging_due(staging)
                        {
                            self.pre_front_due.push(staging.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Merges one additional list (typically `card_steps`'s prepended `own`
    /// list) into `self.spans` / `self.spans_at`, collecting any newly added
    /// or widened `asked_ahead()` ranges into `extra_ranges`. Because `own`
    /// runs at index 0 ahead of all title lists, its `Step::Refresh` steps
    /// also widen `self.front_spans` directly while keeping `pre_front_ready`
    /// valid unless `own` itself writes or uploads textures.
    #[allow(dead_code)]
    pub(super) fn add_copy_spans_of(&mut self, list: &HostList, extra_ranges: &mut Vec<(usize, usize)>) {
        let mut last = (0, 0);
        for step in &list.deferred().copies {
            match step {
                Step::Refresh(shadow, address, len) => {
                    let (from, to) = (*address, *address + *len);
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    let (at, added_or_widened) = if last.0 == key && key != 0 {
                        let span = &mut self.spans[last.1];
                        let old = (span.from, span.to);
                        (span.from, span.to) = (span.from.min(from), span.to.max(to));
                        (last.1, (span.from, span.to) != old)
                    } else {
                        match self.spans_at.entry(key) {
                            std::collections::hash_map::Entry::Occupied(at) => {
                                let idx = *at.get();
                                let span = &mut self.spans[idx];
                                let old = (span.from, span.to);
                                (span.from, span.to) = (span.from.min(from), span.to.max(to));
                                (idx, (span.from, span.to) != old)
                            }
                            std::collections::hash_map::Entry::Vacant(place) => {
                                let idx = self.spans.len();
                                place.insert(idx);
                                if !shadow.carded() && !shadow.in_place() {
                                    self.noncarded_spans.push((key, idx as u32));
                                    self.noncarded_bloom.insert(key);
                                }
                                self.spans.push(SpanSlot::new(shadow, from, to, 0));
                                self.spans_l1.put(key, idx);
                                (idx, true)
                            }
                        }
                    };
                    last = (key, at);
                    if from < to {
                        self.spans_min = self.spans_min.min(from);
                        self.spans_max = self.spans_max.max(to);
                    }
                    if self.pre_front_ready && let Some(span) = self.spans.get_mut(at) {
                        // `own` runs at index 0 ahead of every title `GpuWrite`.
                        (span.pre_from, span.pre_to) = (span.pre_from.min(from), span.pre_to.max(to));
                    }
                    if added_or_widened && shadow.asked_ahead() {
                        extra_ranges.push((from, to));
                    }
                }
                Step::GpuWrite(shadow, at, len) => {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    if *len > 0 {
                        self.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                    }
                    if self.pre_front_ready {
                        self.pre_front_written.insert(key, 1);
                        if let Some(span_idx) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied()) {
                            let span = &mut self.spans[span_idx];
                            span.pre_from = usize::MAX;
                            span.pre_to = 0;
                            span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                        }
                    }
                }
                Step::GpuWriteResident(shadow, at, len) => {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    if *len > 0 {
                        self.gpu_write_ranges.push((key, *at, at.saturating_add(*len)));
                    }
                    if self.pre_front_ready {
                        self.pre_front_written.insert(key, 1);
                        if let Some(span_idx) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied()) {
                            let span = &mut self.spans[span_idx];
                            span.pre_from = usize::MAX;
                            span.pre_to = 0;
                            span.flags |= SPAN_GIVEN | SPAN_POST_REFRESH;
                        }
                    }
                }
                Step::Texture(..) | Step::Placed(..) | Step::Copy(..) | Step::Run(..) => {
                    self.pre_front_ready = false;
                    if matches!(step, Step::Placed(_)) {
                        self.has_placed = true;
                    }
                }
                _ => {}
            }
        }
    }

    /// Collects stale-under-flight candidate spans from `self.pending_spans`
    /// (O(pending) ~15–25 entries instead of scanning all ~4,500 `self.spans`)
    /// plus `cross_writers` in a single pass before `wait_send_taken()`.
    pub(super) fn stale_candidates_with(
        &self,
        cross_writers: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
    ) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
        static FAST: OnceLock<bool> = OnceLock::new();
        let use_pending = *FAST.get_or_init(|| crate::toggled!("VICTORY_PENDING_SPANS_FAST"));
        let mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = if use_pending {
            self.pending_spans
                .iter()
                .filter_map(|&idx| {
                    let s = &self.spans[idx as usize];
                    let sh = s.shadow();
                    (sh.writes_pending_in(s.from, s.to) && !sh.nothing_new_raw(&self.ahead_snap, s.from, s.to - s.from))
                        .then(|| (s.clone_arc(), s.from, s.to))
                })
                .collect()
        } else {
            self.spans
                .iter()
                .filter_map(|s| {
                    let sh = s.shadow();
                    (sh.writes_pending_in(s.from, s.to) && !sh.nothing_new_raw(&self.ahead_snap, s.from, s.to - s.from))
                        .then(|| (s.clone_arc(), s.from, s.to))
                })
                .collect()
        };
        for &(ref writer, lo, hi) in cross_writers {
            if !writer.writes_pending_in(lo, hi) || writer.nothing_new_raw(&self.ahead_snap, lo, hi - lo) {
                continue;
            }
            if spans.iter().any(|(s, a, b)| std::sync::Arc::ptr_eq(s, writer) && *a <= lo && hi <= *b) {
                continue;
            }
            if let Some((_, a, b)) = spans
                .iter_mut()
                .find(|(s, a, b)| std::sync::Arc::ptr_eq(s, writer) && *a <= hi && lo <= *b)
            {
                *a = (*a).min(lo);
                *b = (*b).max(hi);
            } else {
                spans.push((writer.clone(), lo, hi));
            }
        }
        spans
    }

    /// Merges candidate spans collected by [`Batch::stale_candidates_with`]
    /// after `wait_send_taken()`.
    pub(super) fn finish_stale_under_flights(
        &self,
        candidates: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    ) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
        stale_of_with(&self.ahead_snap, candidates)
    }

    /// [`stale_under_flights`] of the submission's refreshes, from
    /// [`Batch::copy_spans`]: the copies shaders may be writing now, in the
    /// order they first come, with the span of all their refreshes, plus any
    /// concurrent title CPU writes inside pre-coalesced cross-shadow sync
    /// source ranges (`cross_writers`) before `cross_copy` reads them on the GPU.
    #[allow(dead_code)]
    pub(super) fn stale_under_flights_with(
        &self,
        cross_writers: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
    ) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
        let candidates = self.stale_candidates_with(cross_writers);
        self.finish_stale_under_flights(candidates)
    }

    pub(super) fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address + len;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if !self.deferred_preupload.is_empty()
            && let Some(entry) = self.deferred_preupload.get_mut(&key)
        {
            entry.1 = entry.1.min(address);
            entry.2 = entry.2.max(end);
            return;
        }
        if self.last_ahead.0 == key && self.last_ahead.1 <= address && end <= self.last_ahead.2 {
            return;
        }
        if self.ahead_active
            && let Some(idx) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied())
            && let Some(slot) = self.spans.get(idx)
            && slot.pre_from <= address
            && end <= slot.pre_to
        {
            self.last_ahead = (key, slot.pre_from, slot.pre_to);
            return;
        }
        if !self.ahead.is_empty()
            && let Some(&(from, to)) = self.ahead.get(&key)
            && from <= address
            && end <= to
        {
            self.last_ahead = (key, from, to);
            return;
        }
        match self.index.get(&key).copied() {
            Some(at) => {
                let (cur_from, cur_to) = (self.refreshes[at].1, self.refreshes[at].2);
                let (merged_from, merged_to) = (cur_from.min(address), cur_to.max(end));
                // Codex §C3: never widen a pending pre-write refresh across an
                // unresolved local write boundary; flush the old span first,
                // then queue the new span cleanly.
                if !self.local_write_ranges.is_empty()
                    && ranges_intersect(&self.local_write_ranges, merged_from, merged_to)
                {
                    self.flush_one(shadow);
                    self.index.insert(key, self.refreshes.len());
                    self.refreshes.push((shadow.clone(), address, end));
                } else {
                    let r = &mut self.refreshes[at];
                    (r.1, r.2) = (merged_from, merged_to);
                }
            }
            None => {
                self.index.insert(key, self.refreshes.len());
                self.refreshes.push((shadow.clone(), address, end));
            }
        }
    }

    /// Before shaders are given a range of `shadow`'s copy: its pending
    /// refresh is done, the others stay pending.
    pub(super) fn flush_one(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        // From here on it is refreshed around what the shaders write. Always
        // invalidate `ahead` (even under `refresh_front`) so a subsequent
        // `Step::Refresh` after `Step::GpuWrite` is never dropped by a stale
        // pre-write `ahead` span.
        if self.last_ahead.0 == key {
            self.last_ahead = (0, 0, 0);
        }
        if self.ahead_active
            && let Some(idx) = self.spans_l1.get(key).or_else(|| self.spans_at.get(&key).copied())
            && let Some(slot) = self.spans.get_mut(idx)
        {
            slot.pre_from = usize::MAX;
            slot.pre_to = 0;
        }
        if !self.ahead.is_empty() {
            self.ahead.remove(&key);
        }
        if self.refreshes.is_empty() {
            return;
        }
        let Some(at) = self.index.remove(&key) else {
            return;
        };
        let (shadow, from, to) = self.refreshes.swap_remove(at);
        // The last entry took its place.
        if let Some(moved) = self.refreshes.get(at) {
            self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, at);
        }
        let started = std::time::Instant::now();
        if crate::watch::is_kept() {
            self.refresh_ahead_snap_if_stale();
            if !shadow.nothing_new_with(&self.ahead_snap, from, to - from) {
                Self::update_with(&self.ahead_snap, &shadow, from, to);
            }
        } else if !shadow.nothing_new(from, to - from) {
            Self::update(&shadow, from, to);
        }
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
        SPLIT[10].fetch_add(1, Ordering::Relaxed);
        HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn refresh_ahead_snap_if_stale(&mut self) {
        // Read `ahead_asked_epoch()` BEFORE taking the snapshot so older
        // coverage can never be tagged with a newer epoch.
        let ep = crate::watch::ahead_asked_epoch();
        if self.ahead_snap_epoch != ep || self.ahead_snap.is_empty() {
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            self.ahead_snap_epoch = ep;
        }
    }

    /// Brings `[from, to)` of a copy up to date, timed.
    pub(super) fn update(shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        Self::update_with(&[], shadow, from, to);
    }

    /// Like [`Batch::update`], forwarding a pre-snapshotted `ahead` slice so
    /// [`Shadow::update_with_ahead`] reads `WRITTEN_EPOCHS` lock-free.
    pub(super) fn update_with(ahead: &[(usize, usize)], shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        let started = std::time::Instant::now();
        let _one = crate::timeline::span("a copy's refresh");
        let copied = shadow.update_with_ahead(ahead, from, to - from);
        let us = started.elapsed().as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::range(from, to - from, us, 0);
        PREPARING[0].fetch_add(us, Ordering::Relaxed);
        PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
        crate::cores::log::note(crate::cores::log::COPIES, us);
    }

    /// Whether `staging` is still to be refreshed in this submission (and
    /// notes it refreshed).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
        self.textures.insert(std::sync::Arc::as_ptr(staging) as *const () as usize, (0, usize::MAX)).is_none()
    }

    /// Like [`Self::texture_due`], recording the staging buffer's title-memory
    /// span so [`Self::title_written_range`] only invalidates overlapping textures.
    pub(super) fn staging_due(&mut self, staging: &std::sync::Arc<crate::texture::Staging>) -> bool {
        let key = std::sync::Arc::as_ptr(staging) as usize;
        if self.textures.contains_key(&key) {
            return false;
        }
        let (from, len) = staging.memory();
        self.textures.insert(key, (from, from.saturating_add(len)));
        true
    }

    /// Before a step that writes unknown title memory: pending refreshes are
    /// done first, and all ahead copies and textures are checked again after it.
    pub(super) fn title_written(&mut self) {
        self.flush();
        self.ahead.clear();
        self.ahead_active = false;
        self.ahead_snap.clear();
        self.ahead_snap_epoch = 0;
        self.last_ahead = (0, 0, 0);
        self.textures.clear();
    }

    /// Before a step that writes title memory `[dst, dst + len)`:
    /// - Default (`VICTORY_LOCAL_REFRESH=0`): flushes all pending refreshes,
    ///   then invalidates only overlapping `ahead`/`textures` entries.
    /// - Opt-in (`VICTORY_LOCAL_REFRESH=1`, Codex Order 7 `C1` Phase 1):
    ///   executes the 9-step address-local refresh protocol, flushing only
    ///   pending `due` textures and `refreshes` intersecting `W` (target range
    ///   plus live 64 KiB physical aliases) while preventing cross-write-boundary
    ///   widening in [`Batch::add`].
    pub(super) fn title_written_range(&mut self, dst: usize, len: usize) {
        self.title_written_range_with_mode(dst, len, local_refresh_enabled(), &[]);
    }

    pub(super) fn title_written_range_with_mode(
        &mut self,
        dst: usize,
        len: usize,
        local: bool,
        extra_aliases: &[(usize, usize)],
    ) {
        if !local {
            if !self.fills.is_empty() {
                self.fill();
            }
            self.flush();
            if len == 0 {
                return;
            }
            self.last_ahead = (0, 0, 0);
            self.fill_write_set(dst, len, extra_aliases);
            if self.ahead_active {
                for slot in &mut self.spans {
                    if slot.pre_from < slot.pre_to && ranges_intersect(&self.alias_scratch, slot.pre_from, slot.pre_to) {
                        slot.pre_from = usize::MAX;
                        slot.pre_to = 0;
                    }
                }
            }
            if !self.ahead.is_empty() {
                let write_set = &self.alias_scratch;
                self.ahead.retain(|_, &mut (from, to)| !ranges_intersect(write_set, from, to));
            }
            if !self.textures.is_empty() {
                let write_set = &self.alias_scratch;
                self.textures.retain(|_, &mut (from, to)| !ranges_intersect(write_set, from, to));
            }
            return;
        }

        // Step 1: empty write is a no-op.
        if len == 0 {
            return;
        }
        // Step 2: build write set `W` = `[dst, dst + len)` + live 64 KiB physical aliases.
        self.fill_write_set(dst, len, extra_aliases);
        // Step 3: flush pending `fills` before title memory is overwritten.
        if !self.fills.is_empty() {
            self.fill();
        }
        // Step 4: refresh ONLY `self.due` textures intersecting `W`, and
        // invalidate ONLY `self.textures` deduplication entries hitting `W`.
        if !self.due.is_empty() {
            self.local_flush_due.clear();
            let mut i = 0;
            while i < self.due.len() {
                let (from, tlen) = self.due[i].memory();
                if ranges_intersect(&self.alias_scratch, from, from.saturating_add(tlen)) {
                    let staging = self.due.swap_remove(i);
                    self.local_flush_due.push(staging);
                } else {
                    i += 1;
                }
            }
            if !self.local_flush_due.is_empty() {
                Self::refresh_staging_list(&mut self.local_flush_due);
            }
        }
        if !self.textures.is_empty() {
            let write_set = &self.alias_scratch;
            self.textures.retain(|_, &mut (from, to)| !ranges_intersect(write_set, from, to));
        }
        // Steps 5-7: extract ONLY `self.refreshes` intersecting `W` via
        // `swap_remove` (fixing `self.index` for the moved tail entry immediately),
        // call `tell_watch()`, obtain valid `ahead_snap` (kept / non-kept), and
        // run dirty check + update on the extracted slice.
        if !self.refreshes.is_empty() {
            self.local_flush_refreshes.clear();
            let mut i = 0;
            while i < self.refreshes.len() {
                let (_, from, to) = self.refreshes[i];
                if ranges_intersect(&self.alias_scratch, from, to) {
                    let item = self.refreshes.swap_remove(i);
                    let removed_key = std::sync::Arc::as_ptr(&item.0) as usize;
                    self.index.remove(&removed_key);
                    if let Some(moved) = self.refreshes.get(i) {
                        self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, i);
                    }
                    self.local_flush_refreshes.push(item);
                } else {
                    i += 1;
                }
            }
            if !self.local_flush_refreshes.is_empty() {
                self.flush_extracted_local_refreshes();
            }
        }
        // Record `W` in `local_write_ranges` so subsequent `Batch::add` cannot
        // widen an unflushed pre-write shadow across this write boundary (§C3).
        if !self.refreshes.is_empty() {
            if self.local_write_ranges.len() + self.alias_scratch.len() > 256 {
                self.flush();
            } else {
                self.local_write_ranges.extend_from_slice(&self.alias_scratch);
            }
        }
        // Step 8: invalidate ONLY `W`-hitting entries in `last_ahead`, `spans.pre`, `ahead`.
        if self.last_ahead.0 != 0
            && ranges_intersect(&self.alias_scratch, self.last_ahead.1, self.last_ahead.2)
        {
            self.last_ahead = (0, 0, 0);
        }
        if self.ahead_active {
            for slot in &mut self.spans {
                if slot.pre_from < slot.pre_to && ranges_intersect(&self.alias_scratch, slot.pre_from, slot.pre_to) {
                    slot.pre_from = usize::MAX;
                    slot.pre_to = 0;
                }
            }
        }
        if !self.ahead.is_empty() {
            let write_set = &self.alias_scratch;
            self.ahead.retain(|_, &mut (from, to)| !ranges_intersect(write_set, from, to));
        }
    }

    fn fill_write_set(&mut self, dst: usize, len: usize, extra_aliases: &[(usize, usize)]) {
        self.alias_scratch.clear();
        let end = dst.saturating_add(len);
        self.alias_scratch.push((dst, end));
        const BLOCK: usize = 64 << 10;
        for (_, others) in crate::inplace::shown_elsewhere_in(std::iter::once((dst / BLOCK * BLOCK, end))) {
            for other in others {
                self.alias_scratch.push((other, other.saturating_add(BLOCK)));
            }
        }
        self.alias_scratch.extend_from_slice(extra_aliases);
    }

    fn flush_extracted_local_refreshes(&mut self) {
        let (began, all) = (std::time::Instant::now(), self.local_flush_refreshes.len());
        let _flush = crate::timeline::span("local refreshes of copies");
        let kept = crate::watch::is_kept();
        crate::heap_hooks::tell_watch();
        if kept {
            self.refresh_ahead_snap_if_stale();
        } else {
            let ep = crate::watch::ahead_asked_epoch();
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            self.ahead_snap_epoch = ep;
        }
        let started = std::time::Instant::now();
        let ahead_snap = &self.ahead_snap;
        self.local_flush_refreshes
            .retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
        let sift_us = started.elapsed().as_micros() as u64;
        crate::cores::log::note(crate::cores::log::COPIES, sift_us);
        PREPARING[0].fetch_add(sift_us, Ordering::Relaxed);
        FLUSHES[2].fetch_add((all - self.local_flush_refreshes.len()) as u64, Ordering::Relaxed);
        if !self.local_flush_refreshes.is_empty() {
            let ahead = !kept && self.local_flush_refreshes.len() > 1;
            if ahead {
                let ask_started = std::time::Instant::now();
                let ranges: Vec<(usize, usize)> = self
                    .local_flush_refreshes
                    .iter()
                    .filter(|r| r.0.asked_ahead())
                    .map(|r| (r.1, r.2))
                    .collect();
                crate::watch::ask_ahead(&ranges);
                PREPARING[0].fetch_add(ask_started.elapsed().as_micros() as u64, Ordering::Relaxed);
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
            let ahead_snap = &self.ahead_snap;
            if wide_refresh() && self.local_flush_refreshes.len() >= 2 {
                let w_started = std::time::Instant::now();
                let before = PREPARING[0].load(Ordering::Relaxed);
                FLUSHES[3].fetch_add(self.local_flush_refreshes.len() as u64, Ordering::Relaxed);
                crate::shadow::wide_each_scoped(self.local_flush_refreshes.len(), 1, &|lo, hi| {
                    let _in_wide = crate::shadow::enter_refresh_wide();
                    for (shadow, from, to) in &self.local_flush_refreshes[lo..hi] {
                        Self::update_with(ahead_snap, shadow, *from, *to);
                    }
                });
                self.local_flush_refreshes.clear();
                let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
                PREPARING[0].fetch_sub(summed.saturating_sub(w_started.elapsed().as_micros() as u64), Ordering::Relaxed);
            } else {
                for (shadow, from, to) in self.local_flush_refreshes.drain(..) {
                    Self::update_with(ahead_snap, &shadow, from, to);
                }
            }
            if ahead {
                crate::watch::ask_ahead_done();
            }
        }
        let ns = began.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
    }

    /// Before the steps of `runs` ([`refresh_front`]), a new part of the
    /// submission beginning at each of `parts`.
    pub(super) fn refresh_front(&mut self, runs: &[&HostList], parts: &[usize]) {
        // The copies refreshed, by address: as the submission's one asking
        // found them, or found here.
        if self.spans.is_empty() {
            self.copy_spans(runs, parts);
        }
        const LARGE: usize = 128 << 10;
        let mut due: Vec<std::sync::Arc<crate::texture::Staging>>;
        let mut spans = std::mem::take(&mut self.front_work);
        spans.clear();
        let mut t0 = std::mem::take(&mut self.front_large_t0);
        let mut t1 = std::mem::take(&mut self.front_large_t1);
        let mut t2 = std::mem::take(&mut self.front_large_t2);
        t0.clear();
        t1.clear();
        t2.clear();
        let mut pre_partitioned = true;
        if self.pre_front_ready {
            self.pre_front_ready = false;
            due = std::mem::take(&mut self.pre_front_due);
            for (idx, slot) in self.spans.iter().enumerate() {
                if slot.pre_from < slot.pre_to {
                    if slot.pre_to - slot.pre_from >= LARGE {
                        let sh = slot.shadow();
                        match front_large_tier(sh.asked_ahead(), sh.unwatched(), sh.carded()) {
                            0 => t0.push((idx, slot.pre_from, slot.pre_to)),
                            1 => t1.push((idx, slot.pre_from, slot.pre_to)),
                            _ => t2.push((idx, slot.pre_from, slot.pre_to)),
                        }
                    } else {
                        spans.push((idx, slot.pre_from, slot.pre_to));
                    }
                }
            }
            self.ahead_active = true;
            self.front = true;
            self.post_write = false;
            self.last_ahead = (0, 0, 0);
        } else {
            spans.clear();
            self.pre_front_ready = false;
            self.pre_front_due.clear();
            self.textures.clear();
            due = Vec::new();
            self.front_at.clear();
            self.fallback_front_spans.clear();
            self.fallback_front_given.clear();
            let mut last = usize::MAX;
            let mut front_stop_all = false;
            let mut front_title_writes: Vec<(usize, usize)> = Vec::new();
            for list in runs {
                let def = list.deferred();
                enum FrontItem<'a> {
                    Step(&'a Step),
                    Refresh(&'a std::sync::Arc<crate::shadow::Shadow>, usize, usize),
                }
                let mut visit_front_item = |item: FrontItem<'_>| match item {
                    FrontItem::Refresh(shadow, from, to) => {
                        let copy = std::sync::Arc::as_ptr(shadow) as usize;
                        let i = if self.fallback_front_spans.get(last).is_some_and(|s| s.0 == copy) {
                            last
                        } else {
                            *self.front_at.entry(copy).or_insert_with(|| {
                                self.fallback_front_spans.push((copy, usize::MAX, 0));
                                self.fallback_front_given.push(0);
                                self.fallback_front_spans.len() - 1
                            })
                        };
                        last = i;
                        if !front_stop_all && self.fallback_front_given[i] == 0 {
                            if !front_title_writes.is_empty()
                                && front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                            {
                                self.fallback_front_given[i] = 1;
                            } else {
                                let span = &mut self.fallback_front_spans[i];
                                (span.1, span.2) = (span.1.min(from), span.2.max(to));
                            }
                        }
                    }
                    FrontItem::Step(step) => match step {
                        Step::Refresh(shadow, at, len) => {
                            let copy = std::sync::Arc::as_ptr(shadow) as usize;
                            let from = *at;
                            let to = from + *len;
                            let i = if self.fallback_front_spans.get(last).is_some_and(|s| s.0 == copy) {
                                last
                            } else {
                                *self.front_at.entry(copy).or_insert_with(|| {
                                    self.fallback_front_spans.push((copy, usize::MAX, 0));
                                    self.fallback_front_given.push(0);
                                    self.fallback_front_spans.len() - 1
                                })
                            };
                            last = i;
                            if !front_stop_all && self.fallback_front_given[i] == 0 {
                                if !front_title_writes.is_empty()
                                    && front_title_writes.iter().any(|&(a, b)| a < to && b > from)
                                {
                                    self.fallback_front_given[i] = 1;
                                } else {
                                    let span = &mut self.fallback_front_spans[i];
                                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                                }
                            }
                        }
                        Step::GpuWrite(shadow, ..) | Step::GpuWriteResident(shadow, ..) => {
                            let copy = std::sync::Arc::as_ptr(shadow) as usize;
                            let i = *self.front_at.entry(copy).or_insert_with(|| {
                                self.fallback_front_spans.push((copy, usize::MAX, 0));
                                self.fallback_front_given.push(0);
                                self.fallback_front_spans.len() - 1
                            });
                            self.fallback_front_given[i] = 1;
                        }
                        &Step::Copy(dst, _, len) if len > 0 => {
                            if !front_stop_all {
                                front_title_writes.push((dst, dst.saturating_add(len)));
                            }
                        }
                        Step::Placed(p) => {
                            self.has_placed = true;
                            if !front_stop_all && p.len > 0 {
                                front_title_writes.push((p.dst, p.dst.saturating_add(p.len)));
                            }
                        }
                        Step::Run(_) => {
                            front_stop_all = true;
                        }
                        Step::Texture(staging) if wide_refresh() && !front_stop_all => {
                            let (t_from, t_len) = staging.memory();
                            let t_to = t_from.saturating_add(t_len);
                            if !front_title_writes.iter().any(|&(a, b)| a < t_to && b > t_from)
                                && self.staging_due(staging)
                            {
                                due.push(staging.clone());
                            }
                        }
                        _ => {}
                    },
                };
                if let Some((at, cb)) = &def.coming_bundle {
                    let split = (*at).min(def.copies.len());
                    for step in &def.copies[..split] {
                        visit_front_item(FrontItem::Step(step));
                    }
                    for &(ref shadow, from, to, _) in &cb.spans {
                        visit_front_item(FrontItem::Refresh(shadow, from, to));
                    }
                    for step in &def.copies[split..] {
                        visit_front_item(FrontItem::Step(step));
                    }
                } else {
                    for step in &def.copies {
                        visit_front_item(FrontItem::Step(step));
                    }
                }
            }
            for slot in &mut self.spans {
                slot.pre_from = usize::MAX;
                slot.pre_to = 0;
            }
            for (key, from, to) in self.fallback_front_spans.drain(..) {
                if from < to
                    && let Some(&span_idx) = self.spans_at.get(&key)
                {
                    let slot = &mut self.spans[span_idx];
                    slot.pre_from = from;
                    slot.pre_to = to;
                    if to - from >= LARGE {
                        let sh = slot.shadow();
                        match front_large_tier(sh.asked_ahead(), sh.unwatched(), sh.carded()) {
                            0 => t0.push((span_idx, from, to)),
                            1 => t1.push((span_idx, from, to)),
                            _ => t2.push((span_idx, from, to)),
                        }
                    } else {
                        spans.push((span_idx, from, to));
                    }
                }
            }
            self.ahead_active = true;
            self.front = true;
            self.post_write = false;
            self.last_ahead = (0, 0, 0);
        }
        let total_front = spans.len() + t0.len() + t1.len() + t2.len();
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(total_front as u64, Ordering::Relaxed);
        let _flush = crate::timeline::span("refreshes of copies");
        let started = std::time::Instant::now();
        let before = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed));
        let kept = crate::watch::is_kept();
        // Flush pending heap-hook remap/unmap notifications once before any
        // worker checks `Shadow::clean_shard_epoch` or `guard_ahead_ranges`.
        crate::heap_hooks::tell_watch();
        let mut lap = std::time::Instant::now();
        const FEW: usize = 32;
        if kept {
            self.refresh_ahead_snap_if_stale();
        } else {
            self.ahead_snap.clear();
            self.ahead_snap_epoch = 0;
        }
        let fused_sift = kept && total_front > FEW;
        if !fused_sift {
            spans.extend_from_slice(&t0);
            spans.extend_from_slice(&t1);
            spans.extend_from_slice(&t2);
            t0.clear();
            t1.clear();
            t2.clear();
            let all = spans.len();
            let ahead_snap = &self.ahead_snap;
            let all_spans = &self.spans;
            spans.retain(|&(idx, from, to)| !all_spans[idx].shadow().nothing_new_raw(ahead_snap, from, to - from));
            let skipped = (all - spans.len()) as u64;
            if skipped != 0 {
                FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
            }
            pre_partitioned = false;
        }
        let any_spans = if pre_partitioned {
            total_front > 0
        } else {
            !spans.is_empty()
        };
        if !any_spans && due.is_empty() {
            spans.clear();
            t0.clear();
            t1.clear();
            t2.clear();
            self.front_work = spans;
            self.front_large_t0 = t0;
            self.front_large_t1 = t1;
            self.front_large_t2 = t2;
            let ns = started.elapsed().as_nanos() as u64;
            SPLIT[6].fetch_add(ns, Ordering::Relaxed);
            HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
            return;
        }
        FRONT[0].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lap = std::time::Instant::now();
        let ahead = !kept && spans.len() > 1;
        if ahead {
            let ranges: Vec<(usize, usize)> =
                spans.iter().filter(|r| self.spans[r.0].shadow().asked_ahead()).map(|r| (r.1, r.2)).collect();
            FRONT[3].fetch_add(ranges.len() as u64, Ordering::Relaxed);
            if !ranges.is_empty() {
                crate::watch::ask_ahead(&ranges);
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
        }
        FRONT[1].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        lap = std::time::Instant::now();
        let prof = crate::watch::prof_refresh();
        let t_sort = prof.then(std::time::Instant::now);
        if due.len() > 1 {
            largest_first(&mut due, |staging| staging.memory().1);
        }
        if !pre_partitioned {
            let mut write = 0usize;
            for read in 0..spans.len() {
                let s = spans[read];
                if s.2 - s.1 >= LARGE {
                    let sh = self.spans[s.0].shadow();
                    match front_large_tier(sh.asked_ahead(), sh.unwatched(), sh.carded()) {
                        0 => t0.push(s),
                        1 => t1.push(s),
                        _ => t2.push(s),
                    }
                } else {
                    spans[write] = s;
                    write += 1;
                }
            }
            spans.truncate(write);
        }
        let n_small = spans.len();
        if t0.len() > 1 {
            t0.sort_unstable_by_key(|s| std::cmp::Reverse(s.2 - s.1));
        }
        if t1.len() > 1 {
            t1.sort_unstable_by_key(|s| std::cmp::Reverse(s.2 - s.1));
        }
        if split_giant_spans_enabled() && (!t0.is_empty() || !t1.is_empty() || !t2.is_empty()) {
            let stripe = giant_stripe();
            let mut extra = split_giant_spans_from(&mut t0, 0, stripe)
                + split_giant_spans_from(&mut t1, 0, stripe)
                + split_giant_spans_from(&mut t2, 0, stripe);
            let dirty_stripe = guarded_dirty_stripe();
            if dirty_stripe > 0 && dirty_stripe < stripe && !t1.is_empty() {
                let ahead_snap = &self.ahead_snap;
                let all_spans = &self.spans;
                let (d_extra, d_clean) = split_dirty_guarded_card_spans(
                    &mut t1,
                    0,
                    dirty_stripe,
                    fused_sift,
                    |_| true,
                    |idx, from, to| all_spans[idx].shadow().nothing_new_raw(ahead_snap, from, to - from),
                );
                extra += d_extra;
                if d_clean != 0 {
                    FLUSHES[2].fetch_add(d_clean, Ordering::Relaxed);
                }
            }
            if extra != 0 {
                FLUSHES[1].fetch_add(extra as u64, Ordering::Relaxed);
            }
        }
        let n_guarded_large = t0.len() + t1.len();
        let n_large = n_guarded_large + t2.len();
        if n_large > 0 {
            spans.reserve(n_large);
            spans.extend_from_slice(&t0);
            spans.extend_from_slice(&t1);
            spans.extend_from_slice(&t2);
        }
        t0.clear();
        t1.clear();
        t2.clear();
        self.front_large_t0 = t0;
        self.front_large_t1 = t1;
        self.front_large_t2 = t2;
        // Under `fused_sift`, ~88% of small spans are no-ops; skipping the
        // serial address sort on `victory-submit` avoids ~20K-item sorting
        // overhead while preserving bundle/submission spatial locality.
        if !fused_sift && n_small > 1 {
            spans[..n_small].sort_unstable_by_key(|s| s.1);
        }
        if let Some(t) = t_sort {
            FRONT_DETAIL[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if spans.is_empty() && due.is_empty() {
            spans.clear();
            self.front_work = spans;
            self.fallback_front_spans.clear();
            FRONT[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if ahead {
                crate::watch::ask_ahead_done();
            }
            let ns = started.elapsed().as_nanos() as u64;
            SPLIT[6].fetch_add(ns, Ordering::Relaxed);
            HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
            return;
        }
        FLUSHES[3].fetch_add(spans.len() as u64, Ordering::Relaxed);
        let ahead_snap = &self.ahead_snap;
        let all_spans = &self.spans;
        // Legacy opt-in `VICTORY_GUARD_AHEAD=1`: parallel `wide_each_scoped` guard.
        if spans.len() >= 2 && crate::asked_for!("VICTORY_GUARD_AHEAD") {
            thread_local! {
                static GUARD_RANGES: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
            }
            GUARD_RANGES.with_borrow_mut(|gr| {
                gr.clear();
                for &(span_idx, from, to) in &spans {
                    if !all_spans[span_idx].shadow().asked_ahead() {
                        gr.push((from, to));
                    }
                }
                if gr.len() >= 2 {
                    crate::watch::guard_ahead_ranges(gr);
                }
            });
        }
        let max_item = std::sync::atomic::AtomicU64::new(0);
        let max_tex = std::sync::atomic::AtomicU64::new(0);
        let max_large = std::sync::atomic::AtomicU64::new(0);
        let steal = refresh_steal_enabled();
        let dirty_chunks = std::sync::Mutex::new(Vec::<(usize, usize, usize)>::new());
        if fused_sift {
            const CHUNK: usize = 32;
            let n_due = due.len();
            let small_chunks = n_small.div_ceil(CHUNK);
            // Cost-aware LPT dispatch order (`W8-2a`):
            // `[0..n_guarded_large]` (`ww=0` large spans at `t = 0`)
            // -> `[due textures]`
            // -> `[n_guarded_large..n_large]` (`ww=1` large spans)
            // -> `[small_chunks]`
            crate::shadow::wide_each_scoped(n_large + n_due + small_chunks, 1, &|lo, hi| {
                let _in_wide = crate::shadow::enter_refresh_wide();
                let mut noops = 0u64;
                let mut local_chunks: Vec<(usize, usize, usize)> = Vec::new();
                for idx in lo..hi {
                    let large_i = if idx < n_guarded_large {
                        Some(idx)
                    } else if idx >= n_guarded_large + n_due && idx < n_large + n_due {
                        Some(idx - n_due)
                    } else {
                        None
                    };
                    if let Some(li) = large_i {
                        let (span_idx, from, to) = spans[n_small + li];
                        let shadow = all_spans[span_idx].shadow();
                        if shadow.nothing_new_raw(ahead_snap, from, to - from) {
                            noops += 1;
                            continue;
                        }
                        if steal && to - from > STEAL_MIN_SPAN {
                            // For non-write-watched (`!asked_ahead`) spans, run
                            // `ensure_asked` once on the whole span so `PUBLISHED`
                            // is committed before Phase B (0 `ensure_asked` /
                            // `GUARDS` locks per 128 KiB chunk) and clean guarded
                            // views drop immediately without entering Phase B.
                            if !shadow.asked_ahead() && !shadow.unwatched() {
                                let _ = crate::watch::ensure_asked(from, to, true);
                                if shadow.nothing_new_raw(ahead_snap, from, to - from) {
                                    noops += 1;
                                    continue;
                                }
                            }
                            push_steal_chunks(&mut local_chunks, span_idx, from, to, STEAL_CHUNK);
                            continue;
                        }
                        let ti = prof.then(std::time::Instant::now);
                        Self::update_with(ahead_snap, shadow, from, to);
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[2].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_large.fetch_max(ns, Ordering::Relaxed);
                            if ns > FRONT_LARGE_MAX[0].load(Ordering::Relaxed)
                                && FRONT_LARGE_MAX[0].fetch_max(ns, Ordering::Relaxed) < ns
                            {
                                FRONT_LARGE_MAX[1].store((to - from) as u64, Ordering::Relaxed);
                                let fl = u64::from(shadow.asked_ahead())
                                    | (u64::from(shadow.carded()) << 1);
                                FRONT_LARGE_MAX[2].store(fl, Ordering::Relaxed);
                            }
                        }
                    } else if idx < n_guarded_large + n_due {
                        let ti = prof.then(std::time::Instant::now);
                        due[idx - n_guarded_large].refresh();
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[1].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_tex.fetch_max(ns, Ordering::Relaxed);
                        }
                    } else {
                        let chunk_idx = idx - n_large - n_due;
                        let s_lo = chunk_idx * CHUNK;
                        let s_hi = (s_lo + CHUNK).min(n_small);
                        let ti = prof.then(std::time::Instant::now);
                        for &(span_idx, from, to) in &spans[s_lo..s_hi] {
                            let shadow = all_spans[span_idx].shadow();
                            if shadow.nothing_new_raw(ahead_snap, from, to - from) {
                                noops += 1;
                                continue;
                            }
                            Self::update_with(ahead_snap, shadow, from, to);
                        }
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[3].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                        }
                    }
                }
                if !local_chunks.is_empty() {
                    dirty_chunks.lock().unwrap_or_else(|e| e.into_inner()).extend(local_chunks);
                }
                if noops > 0 {
                    FLUSHES[2].fetch_add(noops, Ordering::Relaxed);
                }
            });
        } else {
            // Textures and large spans first (grain 1), small spans after.
            let n_due = due.len();
            crate::shadow::wide_each_scoped(spans.len() + n_due, 1, &|lo, hi| {
                let _in_wide = crate::shadow::enter_refresh_wide();
                let mut local_chunks: Vec<(usize, usize, usize)> = Vec::new();
                for i in lo..hi {
                    let Some(s) = i.checked_sub(n_due) else {
                        let ti = prof.then(std::time::Instant::now);
                        due[i].refresh();
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[1].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_tex.fetch_max(ns, Ordering::Relaxed);
                        }
                        continue;
                    };
                    let (span_idx, from, to) = if s < n_large { spans[n_small + s] } else { spans[s - n_large] };
                    let shadow = all_spans[span_idx].shadow();
                    if steal && s < n_large && to - from > STEAL_MIN_SPAN {
                        if !shadow.asked_ahead() && !shadow.unwatched() {
                            let _ = crate::watch::ensure_asked(from, to, true);
                            if shadow.nothing_new_raw(ahead_snap, from, to - from) {
                                continue;
                            }
                        }
                        push_steal_chunks(&mut local_chunks, span_idx, from, to, STEAL_CHUNK);
                        continue;
                    }
                    let ti = prof.then(std::time::Instant::now);
                    Self::update_with(ahead_snap, shadow, from, to);
                    if let Some(t) = ti {
                        let ns = t.elapsed().as_nanos() as u64;
                        if s < n_large {
                            FRONT_DETAIL[2].fetch_add(ns, Ordering::Relaxed);
                            max_large.fetch_max(ns, Ordering::Relaxed);
                        } else {
                            FRONT_DETAIL[3].fetch_add(ns, Ordering::Relaxed);
                        }
                        max_item.fetch_max(ns, Ordering::Relaxed);
                    }
                }
                if !local_chunks.is_empty() {
                    dirty_chunks.lock().unwrap_or_else(|e| e.into_inner()).extend(local_chunks);
                }
            });
        }
        if steal {
            let chunks = dirty_chunks.into_inner().unwrap_or_else(|e| e.into_inner());
            if !chunks.is_empty() {
                crate::shadow::wide_each_scoped(chunks.len(), 1, &|lo, hi| {
                    let _in_wide = crate::shadow::enter_refresh_wide();
                    for &(span_idx, c_from, c_to) in &chunks[lo..hi] {
                        let shadow = all_spans[span_idx].shadow();
                        let ti = prof.then(std::time::Instant::now);
                        Self::update_with(ahead_snap, shadow, c_from, c_to);
                        if let Some(t) = ti {
                            let ns = t.elapsed().as_nanos() as u64;
                            FRONT_DETAIL[2].fetch_add(ns, Ordering::Relaxed);
                            max_item.fetch_max(ns, Ordering::Relaxed);
                            max_large.fetch_max(ns, Ordering::Relaxed);
                            if ns > FRONT_LARGE_MAX[0].load(Ordering::Relaxed)
                                && FRONT_LARGE_MAX[0].fetch_max(ns, Ordering::Relaxed) < ns
                            {
                                FRONT_LARGE_MAX[1].store((c_to - c_from) as u64, Ordering::Relaxed);
                                let fl = u64::from(shadow.asked_ahead())
                                    | (u64::from(shadow.carded()) << 1);
                                FRONT_LARGE_MAX[2].store(fl, Ordering::Relaxed);
                            }
                        }
                    }
                });
            }
        }
        if prof {
            FRONT_DETAIL[4].fetch_add(max_item.load(Ordering::Relaxed), Ordering::Relaxed);
            FRONT_DETAIL[5].fetch_add(max_tex.load(Ordering::Relaxed), Ordering::Relaxed);
            FRONT_DETAIL[6].fetch_add(max_large.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        spans.clear();
        self.front_work = spans;
        self.fallback_front_spans.clear();
        FRONT[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if ahead {
            crate::watch::ask_ahead_done();
        }
        // The time counted is the time it took, not the threads' sum.
        let took = started.elapsed().as_micros() as u64;
        let summed = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed)).iter().zip(before).map(|(now, was)| now.saturating_sub(was)).collect::<Vec<_>>();
        PREPARING[2].fetch_sub(summed[1], Ordering::Relaxed);
        PREPARING[0].fetch_sub(summed[0], Ordering::Relaxed);
        PREPARING[0].fetch_add(took, Ordering::Relaxed);
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
    }

    /// Before the steps of `runs` ([`ahead_of_writes`]); copies and fills
    /// that `taken` names are not done on the CPU.
    pub(super) fn refresh_ahead(&mut self, runs: &[&HostList], taken: impl Fn(&HostList, usize) -> bool) {
        let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
        let mut touches = Vec::new();
        'steps: for list in runs {
            let def = list.deferred();
            let split = def.coming_bundle.as_ref().map(|(at, _)| (*at).min(def.copies.len()));
            for (i, step) in def.copies.iter().enumerate() {
                if split == Some(i)
                    && let Some((_, cb)) = &def.coming_bundle
                {
                    for &(ref shadow, from, to, _) in &cb.spans {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        touches.push(Touch::Refresh(key, from, to));
                    }
                }
                touches.push(match step {
                    Step::Refresh(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        Touch::Refresh(key, *at, *at + *len)
                    }
                    Step::GpuWrite(shadow, ..) | Step::GpuWriteResident(shadow, ..) => Touch::Write(std::sync::Arc::as_ptr(shadow) as usize),
                    Step::Copy(..) if taken(list, i) => Touch::Nothing,
                    Step::Copy(..) | Step::Run(_) | Step::Placed(_) => break 'steps,
                    _ => Touch::Nothing,
                });
            }
            if split == Some(def.copies.len())
                && let Some((_, cb)) = &def.coming_bundle
            {
                for &(ref shadow, from, to, _) in &cb.spans {
                    let key = std::sync::Arc::as_ptr(shadow) as usize;
                    copies.entry(key).or_insert_with(|| shadow.clone());
                    touches.push(Touch::Refresh(key, from, to));
                }
            }
        }
        let mut due: Vec<_> = written_spans(touches.into_iter())
            .into_iter()
            .filter_map(|(key, from, to)| Some((copies.get(&key)?.clone(), from, to)))
            .collect();
        for (shadow, from, to) in &due {
            self.ahead.insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        let started = std::time::Instant::now();
        crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
        let ahead_snap = &self.ahead_snap;
        due.retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
        if due.is_empty() {
            let ns = started.elapsed().as_nanos() as u64;
            SPLIT[6].fetch_add(ns, Ordering::Relaxed);
            SPLIT[9].fetch_add(ns, Ordering::Relaxed);
            HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
            return;
        }
        let before = PREPARING[0].load(Ordering::Relaxed);
        crate::shadow::wide_each(due.len(), move |i| {
            let (shadow, from, to) = &due[i];
            Self::update(shadow, *from, *to);
        });
        // The time counted is the time it took, not the threads' sum.
        let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
        HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
    }

    /// The fills noted are done.
    pub(super) fn fill(&mut self) {
        // Below this many the threads cost more than they save.
        const FEW: usize = 48;
        if self.fills.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        if self.fills.len() < FEW {
            for (dst, src, len) in self.fills.drain(..) {
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
        } else {
            let part = (self.fills.len() / 8).clamp(8, 32);
            crate::shadow::wide_each_scoped(self.fills.len(), part, &|lo, hi| {
                for &(dst, src, len) in &self.fills[lo..hi] {
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
            self.fills.clear();
        }
        let took = started.elapsed();
        let ns = took.as_nanos() as u64;
        PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        SPLIT[7].fetch_add(ns, Ordering::Relaxed);
        HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
    }

    fn refresh_staging_list(due: &mut Vec<std::sync::Arc<crate::texture::Staging>>) {
        if due.len() < 2 || !wide_refresh() {
            due.drain(..).for_each(|staging| staging.refresh());
            return;
        }
        let _textures = crate::timeline::span("textures brought up to date");
        // The time counted is the time it took, not the threads' sum.
        let started = std::time::Instant::now();
        let before = PREPARING[2].load(Ordering::Relaxed);
        crate::shadow::wide_each_scoped(due.len(), 1, &|lo, hi| {
            for staging in &due[lo..hi] {
                staging.refresh();
            }
        });
        due.clear();
        let summed = PREPARING[2].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[2].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
    }

    /// The textures due are brought up to date.
    pub(super) fn refresh_textures(&mut self) {
        Self::refresh_staging_list(&mut self.due);
    }

    pub(super) fn flush(&mut self) {
        self.refresh_textures();
        self.index.clear();
        self.local_write_ranges.clear();
        if self.refreshes.is_empty() {
            return;
        }
        let (began, all) = (std::time::Instant::now(), self.refreshes.len());
        let _flush = crate::timeline::span("refreshes of copies");
        self.flush_all();
        let ns = began.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        HUD_XFER_UP_NS.fetch_add(ns, Ordering::Relaxed);
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
    }

    pub(super) fn flush_all(&mut self) {
        // Most of a flush's copies are as they were: they are told so here,
        // from what the submission's asking found, before anything is asked
        // and any thread woken. (Thousands of them, the heap's buffer views
        // once a frame: on the threads, below.)
        // Wave 13 Rank #3: raise serial lock-free sift threshold `32 -> 256`
        // (88.8%-clean spans sift in <2us on `victory-submit` vs ~18 cross-CCD
        // `wide_each_scoped` wake/join barriers/frame), and reuse `ahead_snap`
        // across mid-submission flushes while `watch::is_kept()` holds.
        const FEW: usize = 256;
        let kept = crate::watch::is_kept();
        // Flush pending heap-hook remap/unmap notifications once before any
        // worker checks `Shadow::clean_shard_epoch` or `guard_ahead_ranges`.
        crate::heap_hooks::tell_watch();
        if kept {
            self.refresh_ahead_snap_if_stale();
        } else {
            let ep = crate::watch::ahead_asked_epoch();
            crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            self.ahead_snap_epoch = ep;
        }
        if self.refreshes.len() <= FEW {
            let started = std::time::Instant::now();
            let all = self.refreshes.len();
            let ahead_snap = &self.ahead_snap;
            self.refreshes.retain(|(shadow, from, to)| !shadow.nothing_new_with(ahead_snap, *from, *to - *from));
            crate::cores::log::note(crate::cores::log::COPIES, started.elapsed().as_micros() as u64);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            FLUSHES[2].fetch_add((all - self.refreshes.len()) as u64, Ordering::Relaxed);
        }
        let many = self.refreshes.len() > FEW;
        let mut lap = std::time::Instant::now();
        if many {
            AMONG[0].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
            lap = std::time::Instant::now();
        }
        // One write-watch asking for the copies that lie close together,
        // not one per copy.
        let ahead = !kept && self.refreshes.len() > 1;
        if ahead {
            let started = std::time::Instant::now();
            let ranges: Vec<(usize, usize)> = self
                .refreshes
                .iter()
                .filter(|r| r.0.asked_ahead())
                .map(|r| (r.1, r.2))
                .collect();
            if many {
                AMONG[3].fetch_add(ranges.len() as u64, Ordering::Relaxed);
            }
            crate::watch::ask_ahead(&ranges);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if many {
            AMONG[1].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
            lap = std::time::Instant::now();
        }
        if wide_refresh() && self.refreshes.len() >= 2 {
            // Each copy on its own, several at a time: a copy's refresh
            // writes that copy and reads title memory, nothing of another's.
            // The time counted is the time it took, not the threads' sum.
            let started = std::time::Instant::now();
            let before = PREPARING[0].load(Ordering::Relaxed);
            FLUSHES[3].fetch_add(self.refreshes.len() as u64, Ordering::Relaxed);
            // A number to a free thread, not a job to each copy.
            let check_noop = self.refreshes.len() > FEW;
            if ahead {
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
            let ahead_snap = &self.ahead_snap;
            crate::shadow::wide_each_scoped(self.refreshes.len(), if check_noop { 8 } else { 1 }, &|lo, hi| {
                let _in_wide = crate::shadow::enter_refresh_wide();
                let mut noops = 0u64;
                for (shadow, from, to) in &self.refreshes[lo..hi] {
                    if check_noop && shadow.nothing_new_with(ahead_snap, *from, *to - *from) {
                        noops += 1;
                        continue;
                    }
                    Self::update_with(ahead_snap, shadow, *from, *to);
                }
                if noops > 0 {
                    FLUSHES[2].fetch_add(noops, Ordering::Relaxed);
                }
            });
            self.refreshes.clear();
            let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
            PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        } else {
            if ahead {
                crate::watch::ahead_snapshot_into(&mut self.ahead_snap);
            }
            let ahead_snap = &self.ahead_snap;
            for (shadow, from, to) in self.refreshes.drain(..) {
                Self::update_with(ahead_snap, &shadow, from, to);
            }
        }
        if many {
            AMONG[2].fetch_add(lap.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if ahead {
            crate::watch::ask_ahead_done();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/refresh.rs"]
mod tests;

