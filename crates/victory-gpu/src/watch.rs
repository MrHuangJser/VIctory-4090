//! Which title memory the title wrote since a host copy took it (decision
//! 0007, "Copies of title memory"). The runtime reserves title GPU memory
//! with write watching (`victory-hle` xmem), so the kernel keeps a dirty bit
//! per 4 KiB page; asking for a range's written pages also clears them. Host
//! copies of the same memory can overlap (nested buffers, textures in
//! buffers), so what one asks is kept here for the others: a journal of
//! each page's last write, numbered by the asking.
//!
//! Physical-page views (xmem's sections) cannot be write-watched. There a
//! copy leaves each 64 KiB block it took read-only, and our vectored handler
//! takes the first write to it: it notes the block as written and gives the
//! write access back. The runtime tells us when it maps or unmaps views
//! ([`title_memory_remapped`]), which resets their protection. Blocks found
//! wholly uncommitted are skipped while they remain so; one query can
//! confirm a whole region, including ordinary reservations between views.
//!
//! The title shows one physical page at several addresses, and writes it
//! through one while the card reads it at another. So a block is clean, and
//! known by its bit, only while every view of its page is read-only
//! ([`cover`]): a write through any of them faults, opens them all and takes
//! clean and bit from all of them ([`open`]). A view mapped anew of a page
//! that is guarded elsewhere has the others looked at again
//! ([`views_mapped`]). What we write ourselves is told at one address and
//! counts at all ([`writing`], [`landed_beside`], [`wrote`]). Not so for a
//! page shown in more than [`MANY_VIEWS`] places (what the title shows where
//! it has nothing). `VICTORY_VIEW_GUARD=0`: each address for itself, as
//! before.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, RangeBounds};
use std::sync::{Condvar, Mutex, RwLock};

/// The unit tracked and copied: 64 KiB, the console's page (the kernel's
/// 4 KiB pages fold into it). Finer units made the checks of the world's
/// big buffers cost more than the copies they saved.
pub(crate) const PAGE: usize = 64 << 10;
/// The kernel's page, the unit of its answers.
const KERNEL_PAGE: usize = 4096;

/// The parts of a page.
const PARTS: usize = PAGE / KERNEL_PAGE;
/// All of them.
const WHOLE: u16 = u16::MAX;

/// 64-shard 1 MiB-striped table of per-page 4 KiB write epochs, mirroring
/// [`Journal::parts`] outside [`JOURNAL`] so parallel `Shadow::copy_stale_lockfree`
/// workers querying [`parts_written`] never stall behind `JOURNAL.write()`.
const PARTS_SHARD_COUNT: usize = 64;
type PartsMap = std::collections::HashMap<usize, [u64; PARTS], std::hash::BuildHasherDefault<PageHash>>;
static PARTS_SHARDS: [RwLock<Option<PartsMap>>; PARTS_SHARD_COUNT] =
    [const { RwLock::new(None) }; PARTS_SHARD_COUNT];

#[inline]
fn parts_shard_idx(page: usize) -> usize {
    (page >> 4) & (PARTS_SHARD_COUNT - 1)
}

#[inline]
fn parts_mask_from(all: &[u64; PARTS], taken: u64) -> u16 {
    let mut mask = 0u16;
    for (k, &at) in all.iter().enumerate() {
        if at > taken {
            mask |= 1u16 << k;
        }
    }
    mask
}

/// Lock-free bitmap of 64 KiB pages that currently have sub-page (4 KiB)
/// entries in `PARTS_SHARDS`. Allows `Journal::note(..., WHOLE, ...)` and
/// `parts_written(...)` to skip `PARTS_SHARDS` locks entirely on the 99%+
/// whole-page write path.
static HAS_PARTIAL: Bits = Bits::new();

impl Journal {
    /// Page `page` was found written by asking `now`: the parts in `parts`
    /// (a bit each). The asking that found it written before (0: none).
    fn note(&mut self, page: usize, parts: u16, now: u64) -> u64 {
        if self.sync_epochs {
            return note_global_page(page, parts, now);
        }
        let before = self.written.insert(page, now).unwrap_or(0);
        if parts == WHOLE {
            self.parts.remove(&page);
            return before;
        }
        let all = self.parts.entry(page).or_insert([before; PARTS]);
        for (k, at) in all.iter_mut().enumerate() {
            if parts >> k & 1 != 0 {
                *at = now;
            }
        }
        before
    }

    /// The parts of `page` written by an asking after `taken`.
    #[cfg_attr(not(test), allow(dead_code))]
    fn parts_since(&self, page: usize, taken: u64) -> u16 {
        match self.parts.get(&page) {
            Some(all) => parts_mask_from(all, taken),
            None => WHOLE,
        }
    }
}

/// Of the pages of a copy that were written after it took them (page number,
/// the asking it took the page at): the parts to take again, a bit for each
/// 4 KiB, in the same order.
pub(crate) fn parts_written(pages: &[(usize, u64)]) -> Vec<u16> {
    if pages.is_empty() {
        return Vec::new();
    }
    let mut out = vec![WHOLE; pages.len()];
    let mut i = 0;
    while i < pages.len() {
        if !HAS_PARTIAL.any(pages[i].0, pages[i].0 + 1) {
            i += 1;
            continue;
        }
        let s = parts_shard_idx(pages[i].0);
        let shard = PARTS_SHARDS[s].read().unwrap_or_else(|e| e.into_inner());
        while i < pages.len() && parts_shard_idx(pages[i].0) == s {
            let (page, taken) = pages[i];
            if HAS_PARTIAL.any(page, page + 1)
                && let Some(all) = shard.as_ref().and_then(|map| map.get(&page))
            {
                out[i] = parts_mask_from(all, taken);
            }
            i += 1;
        }
    }
    out
}

/// Consecutive written 4 KiB parts within one 64 KiB page, in address order.
pub(crate) fn part_runs(parts: u16) -> impl Iterator<Item = (usize, usize)> {
    // Widen so clearing a run ending at bit 16 is an ordinary shift.
    let mut remaining = u32::from(parts);
    std::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        let first = remaining.trailing_zeros();
        let shifted = remaining >> first;
        let end = if shifted & 2 == 0 {
            remaining &= remaining - 1;
            first + 1
        } else {
            let end = first + shifted.trailing_ones();
            remaining &= u32::MAX << end;
            end
        };
        Some((first as usize, end as usize))
    })
}

/// Numbers the askings; 0 is "never". Counted up with the journal held
/// (shared will do: what notes an answer holds it alone).
static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_asking() -> u64 {
    ASKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// Page ranges `(first, last)` of memory of ours that only its owner writes,
/// and whose owner tells every write ([`owner_wrote`]): the kernel is not
/// asked about them, the journal alone answers.
///
/// The arenas of title memory by address (`crate::memory`) are such memory:
/// 64 MiB each, 18-21 of them with the title's ray tracing on, and every
/// list that reaches them refreshes all of them whole. Asked of the kernel
/// that was 5-9 GB of page tables walked a frame, 6.5-11 ms of the
/// submitting thread (i7-13700K, the office and the boat of the opening;
/// the time follows the megabytes, not the number of askings), to find the
/// few pages `crate::memory` itself had just written.
static OWNED: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());
static HAS_OWNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `[start, start + len)` (whole pages) is written by its owner alone from
/// here on, and every write of it is told with [`owner_wrote`], after the
/// bytes are in. Whether it was taken: if not, the kernel goes on answering.
pub(crate) fn own(start: usize, len: usize) -> bool {
    if len == 0 || !start.is_multiple_of(PAGE) || !len.is_multiple_of(PAGE) {
        return false;
    }
    let mut owned = OWNED.write().unwrap_or_else(|e| e.into_inner());
    owned.push((start / PAGE, (start + len) / PAGE));
    HAS_OWNED.store(true, std::sync::atomic::Ordering::Release);
    true
}

/// [`own`] undone: the memory is given back.
pub(crate) fn disown(start: usize) {
    let mut owned = OWNED.write().unwrap_or_else(|e| e.into_inner());
    owned.retain(|r| r.0 != start / PAGE);
    HAS_OWNED.store(!owned.is_empty(), std::sync::atomic::Ordering::Release);
}

/// Whether the pages `[first, last)` lie in one range that is [`own`]ed.
fn owned(first: usize, last: usize) -> bool {
    let owned = OWNED.read().unwrap_or_else(|e| e.into_inner());
    owned_in(&owned, first, last)
}

#[inline]
fn owned_in(owned: &[(usize, usize)], first: usize, last: usize) -> bool {
    owned.iter().any(|&(a, b)| a <= first && last <= b)
}

fn owned_snapshot() -> Vec<(usize, usize)> {
    OWNED.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The owner of memory wrote `[at, at + len)` of it: noted as a write found
/// by an asking of its own, so the refreshes that follow copy it. For memory
/// that is not [`own`]ed this is [`wrote`].
///
/// Called after the bytes are in. A copy that began before them took its
/// asking's number before this one was counted, so it finds the pages
/// written since and takes them again; one that began after has the bytes.
pub(crate) fn owner_wrote(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (first, last) = (at / PAGE, (at + len).div_ceil(PAGE));
    if !owned(first, last) {
        return wrote(at, len);
    }
    let mut j = journal_mut();
    let now = next_asking();
    for page in first..last {
        let (from, to) = (at.max(page * PAGE) - page * PAGE, (at + len).min((page + 1) * PAGE) - page * PAGE);
        let (a, b) = (from / KERNEL_PAGE, to.div_ceil(KERNEL_PAGE));
        let parts = if b - a >= PARTS { WHOLE } else { (((1u32 << (b - a)) - 1) << a) as u16 };
        j.note(page, parts, now);
    }
    // As in `wrote`: what is copied from now on is copied after this write.
    if j.kept {
        j.ahead_asked = now;
        AHEAD_ASKED.store(now, std::sync::atomic::Ordering::Release);
    }
    JOURNAL_COMMITTED.store(now, std::sync::atomic::Ordering::Release);
}

/// A title-memory range whose changed pages another subsystem needs to read.
pub(crate) struct Tracked {
    start: usize,
    end: usize,
    seen: Mutex<BTreeMap<usize, u64>>,
}

/// Tracks a runtime GPU-memory range, including physical-page views when
/// `views` is true. Other process memory is not tracked.
pub(crate) fn track(start: usize, len: usize, views: bool) -> Option<Tracked> {
    let end = start.checked_add(len)?;
    if len == 0 || writes(start, end, views).is_none() {
        return None;
    }
    Some(Tracked {
        start,
        end,
        seen: Mutex::default(),
    })
}

struct Journal {
    /// Page number â?the asking that last found it written.
    written: BTreeMap<usize, u64>,
    /// The same for each of a page's sixteen parts ([`KERNEL_PAGE`]), where
    /// the parts are known ([`parts_on`]); a page that is not here was
    /// written whole, as far as anyone knows.
    parts: std::collections::HashMap<usize, [u64; PARTS], std::hash::BuildHasherDefault<PageHash>>,
    /// Page ranges asked ahead for a submission's refreshes ([`ask_ahead`])
    /// and the asking that did: `writes` answers for a range inside one
    /// from the journal, without another kernel call.
    ahead: Vec<(usize, usize)>,
    ahead_asked: u64,
    /// The ahead asking stands for a whole submission ([`ask_once`]): no
    /// other ahead asking is made, and `ahead` stays, until
    /// [`ask_once_end`].
    kept: bool,
    /// Mirror writes into lock-free [`WRITTEN_EPOCHS`] (true for global `JOURNAL`, false for isolated unit tests).
    sync_epochs: bool,
}

/// Lock-free mirror of [`Journal::kept`] so callers can skip redundant `ask_ahead`/`ask_ahead_done` locks.
static KEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lock-free mirror of [`Journal::ahead_asked`], stored with `Release` inside
/// `journal_mut()` AFTER every `j.note(...)` of the asking finishes.
static AHEAD_ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Highest asking number whose `j.note(...)` updates are fully visible in
/// [`WRITTEN_EPOCHS`], stored with `Release` at the end of every `journal_mut()`
/// writer. Allows lock-free `published` and `owned` readers to read
/// [`WRITTEN_EPOCHS`] without taking `JOURNAL.read()`.
static JOURNAL_COMMITTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the submission's one asking ([`ask_once`]) currently stands.
pub(crate) fn is_kept() -> bool {
    KEPT.load(std::sync::atomic::Ordering::Acquire)
}

/// Snapshot of the current `ahead` page ranges into a reusable buffer so
/// batched `nothing_new_with` checks avoid locking [`JOURNAL`] or allocating.
pub(crate) fn ahead_snapshot_into(out: &mut Vec<(usize, usize)>) {
    out.clear();
    out.extend_from_slice(&journal().ahead);
}

/// 3-level lock-free page-write epoch table mirroring [`Journal::written`] for 128 TiB of 64 KiB pages.
/// Level 0: 32,768 Ã 4 GiB; Level 1: 64 Ã 64 MiB; Level 2: 1,024 Ã 64 KiB.
struct PageEpochs([std::sync::atomic::AtomicPtr<EpochMid>; PageEpochs::L0_LEN]);

type EpochLeaf = [std::sync::atomic::AtomicU64; PageEpochs::L2_LEN];
type EpochMid = [std::sync::atomic::AtomicPtr<EpochLeaf>; PageEpochs::L1_LEN];

impl PageEpochs {
    const L0_LEN: usize = 1 << 15;
    const L1_LEN: usize = 1 << 6;
    const L2_LEN: usize = 1 << 10;
    const L1_SHIFT: usize = 10;
    const L0_SHIFT: usize = 16;
    const MAX_PAGES: usize = Self::L0_LEN * Self::L1_LEN * Self::L2_LEN;

    const fn new() -> Self {
        Self([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Self::L0_LEN])
    }

    fn get(&self, page: usize) -> u64 {
        use std::sync::atomic::Ordering::Acquire;
        let l0 = page >> Self::L0_SHIFT;
        let Some(slot0) = self.0.get(l0) else {
            return 0;
        };
        let mid_ptr = slot0.load(Acquire);
        if mid_ptr.is_null() {
            return 0;
        }
        // SAFETY: `mid_ptr` is non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let leaf_ptr = mid[(page >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
        if leaf_ptr.is_null() {
            return 0;
        }
        // SAFETY: `leaf_ptr` is non-null and permanently allocated.
        let leaf = unsafe { &*leaf_ptr };
        leaf[page & (Self::L2_LEN - 1)].load(Acquire)
    }

    /// Lock-free monotonic update of `page`'s write epoch to `max(cur, now)`,
    /// returning the previous epoch (`0` if never written). Safe for concurrent
    /// writers across disjoint or overlapping askings/landings without `JOURNAL.write()`.
    fn swap_max(&self, page: usize, now: u64) -> u64 {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let l0 = page >> Self::L0_SHIFT;
        let Some(slot0) = self.0.get(l0) else {
            return 0;
        };
        let mut mid_ptr = slot0.load(Acquire);
        if mid_ptr.is_null() {
            let fresh = Box::into_raw(Box::new([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Self::L1_LEN]));
            match slot0.compare_exchange(std::ptr::null_mut(), fresh, AcqRel, Acquire) {
                Ok(_) => mid_ptr = fresh,
                Err(existing) => {
                    // SAFETY: allocated just above, lost race and not shared.
                    drop(unsafe { Box::from_raw(fresh) });
                    mid_ptr = existing;
                }
            }
        }
        // SAFETY: `mid_ptr` is non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
        let slot1 = &mid[l1];
        let mut leaf_ptr = slot1.load(Acquire);
        if leaf_ptr.is_null() {
            let fresh = Box::into_raw(Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Self::L2_LEN]));
            match slot1.compare_exchange(std::ptr::null_mut(), fresh, AcqRel, Acquire) {
                Ok(_) => leaf_ptr = fresh,
                Err(existing) => {
                    // SAFETY: allocated just above, lost race and not shared.
                    drop(unsafe { Box::from_raw(fresh) });
                    leaf_ptr = existing;
                }
            }
        }
        // SAFETY: `leaf_ptr` is non-null and permanently allocated.
        let leaf = unsafe { &*leaf_ptr };
        leaf[page & (Self::L2_LEN - 1)].fetch_max(now, AcqRel)
    }

    /// Batched lock-free monotonic update of up to 64 contiguous pages in one
    /// 4 MiB stripe (`word = block >> 6`), hoisting L0/L1 lookups once per stripe.
    fn swap_max_word_mask(&self, word: usize, mask: u64, now: u64) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        if mask == 0 {
            return;
        }
        let word_base = word << 6;
        let l0 = word_base >> Self::L0_SHIFT;
        let Some(slot0) = self.0.get(l0) else {
            return;
        };
        let mut mid_ptr = slot0.load(Acquire);
        if mid_ptr.is_null() {
            let fresh = Box::into_raw(Box::new([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Self::L1_LEN]));
            match slot0.compare_exchange(std::ptr::null_mut(), fresh, AcqRel, Acquire) {
                Ok(_) => mid_ptr = fresh,
                Err(existing) => {
                    // SAFETY: allocated just above, lost race and not shared.
                    drop(unsafe { Box::from_raw(fresh) });
                    mid_ptr = existing;
                }
            }
        }
        // SAFETY: `mid_ptr` is non-null and permanently allocated.
        let mid = unsafe { &*mid_ptr };
        let l1 = (word_base >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
        let slot1 = &mid[l1];
        let mut leaf_ptr = slot1.load(Acquire);
        if leaf_ptr.is_null() {
            let fresh = Box::into_raw(Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Self::L2_LEN]));
            match slot1.compare_exchange(std::ptr::null_mut(), fresh, AcqRel, Acquire) {
                Ok(_) => leaf_ptr = fresh,
                Err(existing) => {
                    // SAFETY: allocated just above, lost race and not shared.
                    drop(unsafe { Box::from_raw(fresh) });
                    leaf_ptr = existing;
                }
            }
        }
        // SAFETY: `leaf_ptr` is non-null and permanently allocated.
        let leaf = unsafe { &*leaf_ptr };
        let leaf_base = word_base & (Self::L2_LEN - 1);
        for bit in BitsOf(mask) {
            leaf[leaf_base + bit].fetch_max(now, AcqRel);
        }
        bump_shard_epoch(word & (GUARD_SHARDS - 1));
        for sub in 0..4 {
            bump_watch_stripe_epoch(word_base + (sub << 4));
        }
    }

    fn collect_range(&self, first: usize, last: usize) -> Vec<(usize, u64)> {
        let mut out = Vec::new();
        self.visit_range(first, last, |page, w| {
            if w != 0 {
                out.push((page, w));
            }
        });
        out
    }

    fn all_within(&self, first: usize, last: usize, taken: &[std::sync::atomic::AtomicU64], ranged: u64) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        if last > Self::MAX_PAGES {
            return false;
        }
        // Ultra-common fast path (~95% of buffers): single 64 KiB page.
        if last == first + 1 {
            let t = taken[0].load(Acquire).max(ranged);
            if t == 0 {
                return false;
            }
            let l0 = first >> Self::L0_SHIFT;
            let mid_ptr = self.0[l0].load(Acquire);
            if mid_ptr.is_null() {
                return true;
            }
            // SAFETY: non-null and permanently allocated.
            let mid = unsafe { &*mid_ptr };
            let leaf_ptr = mid[(first >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
            if leaf_ptr.is_null() {
                return true;
            }
            // SAFETY: non-null and permanently allocated.
            let leaf = unsafe { &*leaf_ptr };
            let w = leaf[first & (Self::L2_LEN - 1)].load(Acquire);
            return w <= t;
        }
        if ranged == 0 && taken.iter().any(|at| at.load(Acquire) == 0) {
            return false;
        }
        let mut page = first;
        while page < last {
            let l0 = page >> Self::L0_SHIFT;
            let mid_ptr = self.0[l0].load(Acquire);
            if mid_ptr.is_null() {
                page = ((l0 + 1) << Self::L0_SHIFT).min(last);
                continue;
            }
            // SAFETY: non-null and permanently allocated.
            let mid = unsafe { &*mid_ptr };
            let l0_end = ((l0 + 1) << Self::L0_SHIFT).min(last);
            while page < l0_end {
                let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
                let l1_end = (((page >> Self::L1_SHIFT) + 1) << Self::L1_SHIFT).min(l0_end);
                let leaf_ptr = mid[l1].load(Acquire);
                if leaf_ptr.is_null() {
                    page = l1_end;
                    continue;
                }
                // SAFETY: non-null and permanently allocated.
                let leaf = unsafe { &*leaf_ptr };
                while page < l1_end {
                    let w = leaf[page & (Self::L2_LEN - 1)].load(Acquire);
                    if w != 0 {
                        let t = taken[page - first].load(Acquire).max(ranged);
                        if w > t {
                            return false;
                        }
                    }
                    page += 1;
                }
            }
        }
        true
    }

    /// Lock-free check for whether any page in `[first, last)` has a recorded
    /// write epoch strictly greater than `since`.
    fn any_after(&self, first: usize, last: usize, since: u64) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        if first >= last || last > Self::MAX_PAGES {
            return false;
        }
        let mut page = first;
        while page < last {
            let l0 = page >> Self::L0_SHIFT;
            let mid_ptr = self.0[l0].load(Acquire);
            let l0_end = ((l0 + 1) << Self::L0_SHIFT).min(last);
            if mid_ptr.is_null() {
                page = l0_end;
                continue;
            }
            // SAFETY: non-null and permanently allocated.
            let mid = unsafe { &*mid_ptr };
            while page < l0_end {
                let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
                let l1_end = (((page >> Self::L1_SHIFT) + 1) << Self::L1_SHIFT).min(l0_end);
                let leaf_ptr = mid[l1].load(Acquire);
                if leaf_ptr.is_null() {
                    page = l1_end;
                    continue;
                }
                // SAFETY: non-null and permanently allocated.
                let leaf = unsafe { &*leaf_ptr };
                while page < l1_end {
                    if leaf[page & (Self::L2_LEN - 1)].load(Acquire) > since {
                        return true;
                    }
                    page += 1;
                }
            }
        }
        false
    }

    /// Visits every page in `[first, last)`, passing `(page, last_written_epoch)`
    /// with hoisted L0/L1 lookups so multi-page lock-free refreshes touch no
    /// locks and do zero heap allocations.
    #[inline]
    fn visit_range(&self, first: usize, last: usize, mut f: impl FnMut(usize, u64)) {
        use std::sync::atomic::Ordering::Acquire;
        if first >= last {
            return;
        }
        let limit = last.min(Self::MAX_PAGES);
        // Ultra-common fast path (~95% of buffers): single 64 KiB page.
        if first + 1 == last && first < Self::MAX_PAGES {
            let mid_ptr = self.0[first >> Self::L0_SHIFT].load(Acquire);
            let w = if mid_ptr.is_null() {
                0
            } else {
                // SAFETY: non-null and permanently allocated.
                let mid = unsafe { &*mid_ptr };
                let leaf_ptr = mid[(first >> Self::L1_SHIFT) & (Self::L1_LEN - 1)].load(Acquire);
                if leaf_ptr.is_null() {
                    0
                } else {
                    // SAFETY: non-null and permanently allocated.
                    let leaf = unsafe { &*leaf_ptr };
                    leaf[first & (Self::L2_LEN - 1)].load(Acquire)
                }
            };
            f(first, w);
            return;
        }
        let mut page = first;
        while page < limit {
            let l0 = page >> Self::L0_SHIFT;
            let mid_ptr = self.0[l0].load(Acquire);
            let l0_end = ((l0 + 1) << Self::L0_SHIFT).min(limit);
            if mid_ptr.is_null() {
                while page < l0_end {
                    f(page, 0);
                    page += 1;
                }
                continue;
            }
            // SAFETY: non-null and permanently allocated.
            let mid = unsafe { &*mid_ptr };
            while page < l0_end {
                let l1 = (page >> Self::L1_SHIFT) & (Self::L1_LEN - 1);
                let l1_end = (((page >> Self::L1_SHIFT) + 1) << Self::L1_SHIFT).min(l0_end);
                let leaf_ptr = mid[l1].load(Acquire);
                if leaf_ptr.is_null() {
                    while page < l1_end {
                        f(page, 0);
                        page += 1;
                    }
                    continue;
                }
                // SAFETY: non-null and permanently allocated.
                let leaf = unsafe { &*leaf_ptr };
                while page < l1_end {
                    f(page, leaf[page & (Self::L2_LEN - 1)].load(Acquire));
                    page += 1;
                }
            }
        }
        while page < last {
            f(page, 0);
            page += 1;
        }
    }
}

static WRITTEN_EPOCHS: PageEpochs = PageEpochs::new();

/// Lock-free monotonic update of `JOURNAL_COMMITTED` after [`note_global_page`]
/// writes finish, avoiding any global `JOURNAL.write()` lock on the hot path.
#[inline]
fn advance_journal_committed(now: u64) {
    JOURNAL_COMMITTED.fetch_max(now, std::sync::atomic::Ordering::AcqRel);
}

/// Records `page` (with 4 KiB `parts` bitmask) as written at asking epoch `now`
/// directly into `PARTS_SHARDS` + lock-free [`WRITTEN_EPOCHS`] without taking
/// the global `JOURNAL` write lock. Returns the page's previous write epoch.
#[inline]
fn note_global_page(page: usize, parts: u16, now: u64) -> u64 {
    bump_shard_epoch(guard_shard(page));
    bump_watch_stripe_epoch(page);
    if parts == WHOLE {
        if HAS_PARTIAL.any(page, page + 1) {
            let mut shard = PARTS_SHARDS[parts_shard_idx(page)]
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(map) = shard.as_mut() {
                map.remove(&page);
            }
            drop(shard);
            HAS_PARTIAL.clear(page);
        }
        return WRITTEN_EPOCHS.swap_max(page, now);
    }
    let mut shard = PARTS_SHARDS[parts_shard_idx(page)]
        .write()
        .unwrap_or_else(|e| e.into_inner());
    let before = WRITTEN_EPOCHS.get(page);
    let map = shard.get_or_insert_with(Default::default);
    let all = map.entry(page).or_insert([before; PARTS]);
    for (k, at) in all.iter_mut().enumerate() {
        if parts >> k & 1 != 0 && now > *at {
            *at = now;
        }
    }
    drop(shard);
    HAS_PARTIAL.set(page);
    WRITTEN_EPOCHS.swap_max(page, now)
}

/// Visits the last-written asking epoch of every 64 KiB page in `[first, last)`
/// lock-free from [`WRITTEN_EPOCHS`].
#[inline]
pub(crate) fn for_each_written_epoch(first: usize, last: usize, f: impl FnMut(usize, u64)) {
    WRITTEN_EPOCHS.visit_range(first, last, f);
}

/// Lock-free fast path for [`writes_with_kind_pages`]: if `[start, end)` is
/// already answered by `ahead`, by read-only view guards ([`published`]), or
/// by [`own`]ed memory, returns `(now, was_guarded)` without locking `JOURNAL`,
/// walking `BTreeMap`, or allocating a `Vec`. The caller reads per-page epochs
/// from [`for_each_written_epoch`]. Returns `None` if the range must be asked.
#[inline]
pub(crate) fn lockfree_known_epoch(ahead: &[(usize, usize)], start: usize, end: usize) -> Option<(u64, bool)> {
    use std::sync::atomic::Ordering::Acquire;
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    if ahead_contains(ahead, first, last) {
        let now = AHEAD_ASKED.load(Acquire);
        if now != 0 {
            let was_guarded = PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last);
            return Some((now, was_guarded));
        }
    }
    if published(start, end) {
        let now = JOURNAL_COMMITTED.load(Acquire);
        if now != 0 {
            #[cfg(feature = "diagnostics")]
            {
                tally(2, 1);
                crate::faultbook::note(crate::faultbook::What::Known, first, last, 0);
            }
            return Some((now, true));
        }
    }
    if HAS_OWNED.load(Acquire) && owned(first, last) {
        let now = JOURNAL_COMMITTED.load(Acquire);
        if now != 0 {
            return Some((now, false));
        }
    }
    None
}

/// Read by many threads at once (a submission's refreshes run on several),
/// written only to note an answer: the kernel is asked, and view memory
/// guarded, with the range held in [`ASKING`] and not under this lock. Under
/// one lock for all of it those threads ran one at a time: 22 of 96 looks at
/// the submitting thread, and one in six of those at the six threads beside
/// it, found it waiting for that lock (run pooloff1).
static JOURNAL: RwLock<Journal> = RwLock::new(Journal {
    written: BTreeMap::new(),
    parts: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
    ahead: Vec::new(),
    ahead_asked: 0,
    kept: false,
    sync_epochs: true,
});

fn journal() -> std::sync::RwLockReadGuard<'static, Journal> {
    if let Ok(j) = JOURNAL.try_read() {
        return j;
    }
    waited(1, || JOURNAL.read().unwrap_or_else(|e| e.into_inner()))
}

fn journal_mut() -> std::sync::RwLockWriteGuard<'static, Journal> {
    if let Ok(j) = JOURNAL.try_write() {
        return j;
    }
    waited(2, || JOURNAL.write().unwrap_or_else(|e| e.into_inner()))
}

/// Since the last line: waits and nanoseconds of waiting, of all threads, for
/// the ranges held ([`ASKING`]), the journal to read it, the journal to note
/// in it, and the guards (faults of the title's among them).
#[cfg(feature = "diagnostics")]
static WAITS: [[std::sync::atomic::AtomicU64; 2]; 4] = [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; 4];

#[cfg(feature = "diagnostics")]
fn waited<T>(what: usize, f: impl FnOnce() -> T) -> T {
    use std::sync::atomic::Ordering::Relaxed;
    let began = std::time::Instant::now();
    let got = f();
    WAITS[what][0].fetch_add(1, Relaxed);
    WAITS[what][1].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    got
}

#[cfg(not(feature = "diagnostics"))]
fn waited<T>(_: usize, f: impl FnOnce() -> T) -> T {
    f()
}

/// [`WAITS`], taken, for the log: per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn lock_waits(frames: f64) -> String {
    let of = |what: usize| {
        let [n, ns] = [0, 1].map(|i| WAITS[what][i].swap(0, std::sync::atomic::Ordering::Relaxed));
        format!("{:.0} {:.2} ms", n as f64 / frames, ns as f64 / 1e6 / frames)
    };
    let [locked, waiting, holding, unlocked, opening, fell] =
        std::array::from_fn(|i| FAULTS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames);
    format!(
        "ranges held {}, journal read {}, journal noted in {}, guards {}; write faults opened under the guards' lock {locked:.0} \
         ({:.2} ms waiting for it, {:.2} ms holding it), without it {unlocked:.0} ({:.2} ms), going the locked way after all \
         {fell:.0}",
        of(0),
        of(1),
        of(2),
        of(3),
        waiting / 1e6,
        holding / 1e6,
        opening / 1e6
    )
}

/// The page ranges some thread is asking about: asking forgets what it
/// answers, so until the answer is in the journal no other thread may ask
struct AskingState {
    held: Vec<(usize, usize)>,
    waiters: usize,
}

/// The page ranges some thread is asking about: asking forgets what it
/// answers, so until the answer is in the journal no other thread may ask
/// about any of the same pages (it would be told they were not written).
/// Taken before the journal's lock, never under it.
static ASKING: (Mutex<AskingState>, Condvar) = (
    Mutex::new(AskingState { held: Vec::new(), waiters: 0 }),
    Condvar::new(),
);

/// Pages `[first, last)` held in [`ASKING`] until dropped.
struct Asking(usize, usize);

impl Asking {
    fn hold(first: usize, last: usize) -> Asking {
        let mut st = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.held.iter().any(|&(a, b)| a < last && first < b) {
            st = waited(0, || {
                let mut st = st;
                while st.held.iter().any(|&(a, b)| a < last && first < b) {
                    st.waiters += 1;
                    st = ASKING.1.wait(st).unwrap_or_else(|e| e.into_inner());
                    st.waiters -= 1;
                }
                st
            });
        }
        st.held.push((first, last));
        Asking(first, last)
    }

    /// Everything: an asking for a whole submission.
    fn hold_all() -> Asking {
        Asking::hold(0, usize::MAX)
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut st = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = st.held.iter().position(|&r| r == (self.0, self.1)) {
            st.held.swap_remove(i);
        }
        let wake = st.waiters > 0;
        drop(st);
        if wake {
            ASKING.1.notify_all();
        }
    }
}

/// Whether a submission's askings ([`ask_ahead`], [`ask_rest`]) hold only
/// the pages they ask about ([`Askings`]). On by default;
/// `VICTORY_ASK_HOLD_ALL=1`: they hold all memory, as before.
///
/// Holding all memory, each waited for every other asking to end and made
/// every other wait for it: the descriptor heaps' thread, which holds a
/// heap's pages through its asking and through guarding them again, began
/// its round just before the submission's asking (the log of 2026-11-28:
/// 5.1-6.4 ms of its asking a frame, in some 16 rounds), and texture
/// refreshes on the helpers ask too. Neither asks about the submission's
/// pages more often than before: only about others, at the same time.
fn hold_pages() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ASK_HOLD_ALL").is_none_or(|v| v != "1"))
}

/// Page ranges held in [`ASKING`] together until dropped: all of them or
/// none, so that two threads that each hold several never wait for each
/// other in a circle.
struct Askings(Vec<(usize, usize)>);

impl Askings {
    /// `ranges`: page ranges in order, none touching another ([`merged`]).
    fn hold(ranges: Vec<(usize, usize)>) -> Askings {
        let mut st = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.held.iter().any(|&(a, b)| overlaps(&ranges, a, b)) {
            st = waited(0, || {
                let mut st = st;
                while st.held.iter().any(|&(a, b)| overlaps(&ranges, a, b)) {
                    st.waiters += 1;
                    st = ASKING.1.wait(st).unwrap_or_else(|e| e.into_inner());
                    st.waiters -= 1;
                }
                st
            });
        }
        st.held.extend_from_slice(&ranges);
        Askings(ranges)
    }

    /// Those of `ranges` (in order, none touching another) if
    /// [`hold_pages`], else all memory.
    fn hold_or_all(ranges: Vec<(usize, usize)>) -> Result<Askings, Asking> {
        if hold_pages() { Ok(Askings::hold(ranges)) } else { Err(Asking::hold_all()) }
    }
}

impl Drop for Askings {
    fn drop(&mut self) {
        let mut st = ASKING.0.lock().unwrap_or_else(|e| e.into_inner());
        for range in &self.0 {
            if let Some(i) = st.held.iter().position(|r| r == range) {
                st.held.swap_remove(i);
            }
        }
        let wake = st.waiters > 0;
        drop(st);
        if wake {
            ASKING.1.notify_all();
        }
    }
}

/// Whether `[a, b)` overlaps one of `ranges` (in order, none touching
/// another).
fn overlaps(ranges: &[(usize, usize)], a: usize, b: usize) -> bool {
    // The first that ends after `a`: it overlaps if it begins before `b`.
    let i = ranges.partition_point(|&(_, end)| end <= a);
    ranges.get(i).is_some_and(|&(start, _)| start < b)
}

/// `ranges` in order, those that overlap or touch made one, empty ones
/// left out.
fn merged(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|r| r.0 < r.1);
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

thread_local! {
    /// Room for the kernel's answer.
    static FOUND: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// Ranges (first page, past the last) the kernel refused this thread,
    /// the [`refusals_stand`] they stand under, and how many of the ranges
    /// in [`GIVEN`] it has looked at.
    static REFUSED: std::cell::RefCell<(u64, u64, std::collections::HashSet<(usize, usize)>)> =
        std::cell::RefCell::new((u64::MAX, 0, Default::default()));
}

/// Process-wide mirror of refused ranges so `victory-ask` (`ask_first`) and
/// `victory-submit` (`ask_more`) share kernel refusals instead of re-probing
/// non-write-watched ranges across thread-local caches.
static SHARED_REFUSED: RwLock<Option<(u64, u64, std::collections::HashSet<(usize, usize)>)>> = RwLock::new(None);

fn shared_refused_has(first: usize, last: usize) -> bool {
    use std::sync::atomic::Ordering::Acquire;
    let stand = refusals_stand();
    let told = GIVEN_TOLD.load(Acquire);
    let r = SHARED_REFUSED.read().unwrap_or_else(|e| e.into_inner());
    r.as_ref()
        .is_some_and(|(at, seen, set)| *at == stand && *seen == told && set.contains(&(first, last)))
}

fn shared_refused_insert(first: usize, last: usize) {
    use std::sync::atomic::Ordering::Acquire;
    let stand = refusals_stand();
    let mut w = SHARED_REFUSED.write().unwrap_or_else(|e| e.into_inner());
    let (at, seen, ranges) = w.get_or_insert_with(|| (u64::MAX, 0, Default::default()));
    if *at != stand {
        *at = stand;
        *seen = GIVEN_TOLD.load(Acquire);
        ranges.clear();
    } else if GIVEN_TOLD.load(Acquire) != *seen {
        let g = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
        let new = (g.0 - *seen) as usize;
        if new > g.1.len() {
            ranges.clear();
        } else {
            for &(a, b) in g.1.iter().skip(g.1.len() - new) {
                ranges.retain(|&(f, l)| b <= f || l <= a);
            }
        }
        *seen = g.0;
    }
    ranges.insert((first, last));
}

/// Memory the title was given near a refused range (pages, first and past
/// the last), the last [`GIVEN_KEPT`] of it, and how many were ever put in.
static GIVEN: Mutex<(u64, std::collections::VecDeque<(usize, usize)>)> = Mutex::new((0, std::collections::VecDeque::new()));
/// [`GIVEN`]'s count, read with no lock.
static GIVEN_TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const GIVEN_KEPT: usize = 256;

/// The MiB of address space a refused range touched, hashed to one bit
/// each: memory given anywhere else is not put in [`GIVEN`].
static NEAR: [std::sync::atomic::AtomicU64; 128] = [const { std::sync::atomic::AtomicU64::new(0) }; 128];

/// The bits of [`NEAR`] for the MiB of `[at, end)`, `f` called on each
/// (word, bit) until it says to stop; all of them past 8,192 MiB.
fn near_bits(at: usize, end: usize, mut f: impl FnMut(usize, u64) -> bool) {
    let (from, to) = (at >> 20, end.saturating_sub(1).max(at) >> 20);
    if to - from >= 8192 {
        for word in 0..NEAR.len() {
            if !f(word, u64::MAX) {
                return;
            }
        }
        return;
    }
    for mib in from..=to {
        let hash = (mib as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 51;
        if !f(hash as usize / 64, 1 << (hash % 64)) {
            return;
        }
    }
}

/// What a refusal stands under: the 64 frames it was made in. Inside that
/// it stands until the title is given memory over it ([`refusals_given`]):
/// only memory allocated write-watched turns a refusal into an answer.
/// Freed memory, and views mapped or unmapped, stay refused.
///
/// In a 20 s stretch of a title's intro, 65 askings a frame were refused
/// (ranges across reservations, and views), the same ranges again every
/// frame though nothing about them changed, 2.6 ms of kernel calls a
/// frame. Each thread keeps its own, so asking takes no lock all threads
/// share. A refusal kept by mistake costs time, not correctness: the range
/// is guarded, as any range the kernel refuses, and the asking after
/// finds every page written since. Every 64 frames all are asked again, in
/// case memory changed with nobody telling.
fn refusals_stand() -> u64 {
    crate::frame::current() / 64
}

/// The title was given memory at `[at, at + len)`: refusals of ranges that
/// overlap it are asked again.
fn refusals_given(at: usize, len: usize) {
    use std::sync::atomic::Ordering::{Relaxed, Release};
    if len == 0 {
        return;
    }
    let mut near = false;
    near_bits(at, at.saturating_add(len), |word, bit| {
        near = NEAR[word].load(Relaxed) & bit != 0;
        !near
    });
    if !near {
        return;
    }
    let mut g = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    g.1.push_back((at / PAGE, at.saturating_add(len).div_ceil(PAGE)));
    if g.1.len() > GIVEN_KEPT {
        g.1.pop_front();
    }
    g.0 += 1;
    GIVEN_TOLD.store(g.0, Release);
}

/// This thread's refusals as they stand now: all gone with a new
/// [`refusals_stand`], those the title was given memory over since gone.
fn refusals<T>(f: impl FnOnce(&mut std::collections::HashSet<(usize, usize)>) -> T) -> T {
    use std::sync::atomic::Ordering::Acquire;
    let stand = refusals_stand();
    REFUSED.with(|r| {
        let mut r = r.borrow_mut();
        let (at, seen, ranges) = &mut *r;
        if *at != stand {
            *at = stand;
            *seen = GIVEN_TOLD.load(Acquire);
            ranges.clear();
        } else if GIVEN_TOLD.load(Acquire) != *seen {
            let g = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
            let new = (g.0 - *seen) as usize;
            if new > g.1.len() {
                ranges.clear();
            } else {
                for &(a, b) in g.1.iter().skip(g.1.len() - new) {
                    ranges.retain(|&(first, last)| b <= first || last <= a);
                }
            }
            *seen = g.0;
        }
        f(ranges)
    })
}

/// Serializes `GetWriteWatch(WRITE_WATCH_FLAG_RESET)` across all threads
/// (`victory-ask` vs `victory-heap-sync`, `texspk`, etc.) so concurrent
/// callers never collide on Windows' process-wide `WorkingSetMutex` /
/// `AddressCreationLock` convoy (Wave 18 Rank #3a; Iter 6B measured
/// `3.95 ms -> 11.07 ms` under concurrent `GetWriteWatch(RESET)`).
/// Leaf lock: only wraps the OS syscall and is dropped immediately after.
static KERNEL_WATCH_LOCK: Mutex<()> = Mutex::new(());

/// Always-on lock-free `victory-ask` telemetry (`W10-B3`): flushed once per
/// `ask_once` (zero mutexes, zero per-syscall `Instant::now()`).
/// `[0: ask_calls, 1: kok_calls, 2: kok_zero_dirty, 3: kok_kpages,
///   4: kok_dirty_kpages, 5: run_ns, 6: cpu_mask]`.
static ASK_DIAG: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];

thread_local! {
    /// Active flag + per-`ask_once` TLS accumulators (`[kok_calls, kok_zero, kok_kpages, kok_dirty]`)
    /// so `kernel_written_into` adds zero atomic traffic per syscall.
    static ASK_DIAG_TLS: std::cell::Cell<(bool, [u64; 4])> = const { std::cell::Cell::new((false, [0; 4])) };
}

/// Takes and resets the always-on `victory-ask` counters alongside the current
/// `COLD_WW_LIVE_BLOCKS` gauge for the 1 Hz summary line in `host.rs`.
pub(crate) fn ask_diag_take() -> ([u64; 7], u64) {
    let vals = std::array::from_fn(|i| ASK_DIAG[i].swap(0, std::sync::atomic::Ordering::Relaxed));
    let cold_live = COLD_WW_LIVE_BLOCKS.load(std::sync::atomic::Ordering::Relaxed);
    (vals, cold_live)
}

/// Appends the pages of `[first, last)` the kernel says were written since it
/// was last asked directly into `out`, returning `false` if the range is not
/// write-watched memory of one reservation. The caller holds the range ([`Asking`]).
fn kernel_written_into(first: usize, last: usize, out: &mut Vec<(usize, u16)>) -> bool {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    if refusals(|r| r.contains(&(first, last))) {
        return false;
    }
    FOUND.with(|found| {
        let mut found = found.borrow_mut();
        let mut count = (last - first) * PAGE / KERNEL_PAGE;
        let walked_kpages = count;
        if found.len() < count {
            found.resize(count, 0);
        }
        let mut granularity = 0;
        let prof = prof_refresh();
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(not(feature = "diagnostics"))]
        let started = prof.then(std::time::Instant::now);
        let lock_t = prof.then(std::time::Instant::now);
        let kernel_guard = KERNEL_WATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lock_wait_ns = lock_t.map_or(0, |t| t.elapsed().as_nanos() as u64);
        // SAFETY: the answer buffer holds `count` entries.
        let failed = unsafe {
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                (first * PAGE) as *const _,
                (last - first) * PAGE,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        } != 0;
        drop(kernel_guard);
        #[cfg(feature = "diagnostics")]
        {
            let ns = started.elapsed().as_nanos() as u64;
            tally(10, u64::from(failed));
            tally(11, ns);
            if prof {
                if failed { WPROF[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                else { WPROF[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed); WPROF[5].fetch_add(ns, std::sync::atomic::Ordering::Relaxed); }
            }
        }
        #[cfg(not(feature = "diagnostics"))]
        if let Some(s) = started {
            if failed { WPROF[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
            else { WPROF[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed); WPROF[5].fetch_add(s.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed); }
        }
        if failed {
            WATCHED_BLOCKS.clear_all(first, last);
            near_bits(first * PAGE, last * PAGE, |word, bit| {
                NEAR[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
                true
            });
            refusals(|r| r.insert((first, last)));
            shared_refused_insert(first, last);
            return false;
        }
        if !WATCHED_BLOCKS.all(first, last) {
            WATCHED_BLOCKS.set_range(first, last);
            note_watched_region(first, last);
        }
        ASK_DIAG_TLS.with(|tls| {
            let (active, mut acc) = tls.get();
            if active {
                acc[0] += 1;
                acc[1] += u64::from(count == 0);
                acc[2] += walked_kpages as u64;
                acc[3] += count as u64;
                tls.set((true, acc));
            }
        });
        if prof {
            let region = {
                let regs = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
                watched_region_of(&regs, first).map(|(lo, hi)| (lo * PAGE, (hi - lo) * PAGE))
            };
            record_walk_prof(first * PAGE, (last - first) * PAGE, walked_kpages, count, lock_wait_ns, region);
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(12, count as u64);
            use crate::copystat::{C, add};
            add(C::Watches, 1);
            add(C::WatchUs, started.elapsed().as_micros() as u64);
            slow(started.elapsed().as_micros() as u64);
            tally(0, 1);
            tally(1, ((last - first) * (PAGE >> 10)) as u64);
        }
        let base_len = out.len();
        for &at in &found[..count] {
            let (page, part) = (at / PAGE, 1u16 << (at % PAGE / KERNEL_PAGE));
            if out.len() > base_len
                && let Some((last, parts)) = out.last_mut()
                && *last == page
            {
                *parts |= part;
            } else {
                out.push((page, part));
            }
        }
        true
    })
}

/// The pages of `[first, last)` the kernel says were written since it was
/// last asked, in order, each once, with their written parts; `None` if the range is not write-watched
/// memory of one reservation. The caller holds the range ([`Asking`]).
fn kernel_written(first: usize, last: usize) -> Option<Vec<(usize, u16)>> {
    let mut pages = Vec::new();
    kernel_written_into(first, last, &mut pages).then_some(pages)
}

/// Confirmed `MEM_WRITE_WATCH` `VirtualAlloc` reservation intervals
/// `(base_page, end_page)`, sorted and disjoint. Used by [`ask_once`] and
/// [`ask_ahead`] so adjacent write-watched pieces from DIFFERENT reservations
/// are never merged across unrelated address space (preventing wasted
/// `GetWriteWatch` bisections and false `Askings::hold` stalls against
/// `victory-heap-sync` / `texspk`).
static WATCHED_REGIONS: RwLock<Vec<(usize, usize)>> = RwLock::new(Vec::new());

fn note_watched_region(first: usize, last: usize) {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    if first >= last {
        return;
    }
    {
        let regs = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
        let i = regs.partition_point(|&(a, _)| a <= first);
        if i > 0 && regs[i - 1].1 >= last {
            return;
        }
    }
    // SAFETY: plain out struct filled by `VirtualQuery`.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid address probed by a just-succeeded `GetWriteWatch`.
    let n = unsafe { VirtualQuery((first * PAGE) as *const _, &mut info, size_of_val(&info)) };
    if n == 0 || info.AllocationBase.is_null() {
        return;
    }
    let base = info.AllocationBase as usize;
    let end = allocation_end(base, (last - 1) * PAGE);
    let (r_lo, r_hi) = (base / PAGE, end.div_ceil(PAGE));
    if r_lo >= r_hi {
        return;
    }
    let mut regs = WATCHED_REGIONS.write().unwrap_or_else(|e| e.into_inner());
    regs.retain(|&(a, b)| b <= r_lo || a >= r_hi);
    let pos = regs.partition_point(|&(a, _)| a < r_lo);
    regs.insert(pos, (r_lo, r_hi));
}

fn forget_watched_regions(first: usize, last: usize) {
    if first >= last {
        return;
    }
    let needs = {
        let regs = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
        if regs.is_empty() {
            return;
        }
        overlaps(&regs, first, last)
    };
    if needs {
        let mut regs = WATCHED_REGIONS.write().unwrap_or_else(|e| e.into_inner());
        regs.retain(|&(a, b)| b <= first || a >= last);
    }
}

#[inline]
fn watched_region_of(regions: &[(usize, usize)], page: usize) -> Option<(usize, usize)> {
    let i = regions.partition_point(|&(a, _)| a <= page);
    (i > 0 && page < regions[i - 1].1).then(|| regions[i - 1])
}

/// Whether merging `[first, last)` with the next piece `[next_first, next_last)`
/// in `ask_once`/`ask_ahead` is safe (same reservation if known, and gap does
/// not cross guarded/view memory).
#[inline]
fn can_merge_ask_run(
    regions: &[(usize, usize)],
    first: usize,
    last: usize,
    next_first: usize,
    next_last: usize,
    gap: usize,
) -> bool {
    if next_first > last + gap || last.max(next_last) - first > AHEAD_MAX {
        return false;
    }
    if next_first > last && (PROTECTED.any(last, next_first) || VIEW_BLOCKS.any(last, next_first)) {
        return false;
    }
    match (watched_region_of(regions, first), watched_region_of(regions, next_first)) {
        (Some(r1), Some(r2)) => r1 == r2,
        (Some(r1), None) => next_last <= r1.1,
        (None, Some(r2)) => first >= r2.0,
        (None, None) => true,
    }
}

/// Ranges of one submission closer than this are asked about together:
/// walking the pages between them costs less than another kernel call (a
/// call that resets written pages costs 30-70 microseconds whatever the
/// range), whereas bridging multi-MB gaps scans and resets unrelated hot
/// pages (`a148b`: 32 MiB gap regressed `kok` 3.27 -> 4.66 ms). Overridable
/// via `VICTORY_AHEAD_GAP_KB` or `VICTORY_AHEAD_GAP_MB` (default 1024 KiB).
fn ahead_gap() -> usize {
    static GAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *GAP.get_or_init(|| {
        if let Some(kb) = std::env::var("VICTORY_AHEAD_GAP_KB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            return (kb.clamp(0, 512 * 1024) << 10) / PAGE;
        }
        if let Some(mb) = std::env::var("VICTORY_AHEAD_GAP_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            return (mb.clamp(0, 512) << 20) / PAGE;
        }
        (1024usize << 10) / PAGE
    })
}
/// The most one asking covers (its answer needs 8 bytes per 4 KiB page).
const AHEAD_MAX: usize = (1 << 30) / PAGE;

/// Asks the kernel about many ranges `(start, end)` at once, before the
/// [`writes`] of each: ranges close together are one asking, and `writes`
/// then answers from the journal until [`ask_ahead_done`]. The world's
/// submissions refresh thousands of host copies (6,664 askings a frame,
/// 456 ms, in run 14). Ranges that are not write-watched, or lie alone, are
/// left to `writes`.
pub(crate) fn ask_ahead(ranges: &[(usize, usize)]) {
    if is_kept() {
        return;
    }
    crate::heap_hooks::tell_watch();
    let owned_ranges = owned_snapshot();
    let mut pieces: Vec<(usize, usize)> = ranges
        .iter()
        // Not view memory known by its bits: the kernel would refuse the
        // asking (and, asked together with others, theirs).
        .filter(|r| r.0 < r.1 && !published_after_tell(r.0, r.1))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        // Nor memory whose owner tells its writes.
        .filter(|&(first, last)| !owned_in(&owned_ranges, first, last))
        .collect();
    if pieces.len() < 2 {
        return;
    }
    pieces.sort_unstable();
    // The submission's one asking stands ([`ask_once`]): what it does not
    // hold is left to `writes`.
    if journal().kept {
        return;
    }
    // The runs asked about: pieces close together, with the pages between
    // them, which the kernel's asking walks and resets too.
    let gap = ahead_gap();
    let regions = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < pieces.len() {
        let first = pieces[i].0;
        let mut last = pieces[i].1;
        let mut k = i + 1;
        while k < pieces.len() && can_merge_ask_run(&regions, first, last, pieces[k].0, pieces[k].1, gap) {
            last = last.max(pieces[k].1);
            k += 1;
        }
        runs.push((i, k, first, last));
        i = k;
    }
    // Those pages held ([`hold_pages`]) until the answers are in the journal.
    let _held = Askings::hold_or_all(merged(runs.iter().map(|&(.., first, last)| (first, last)).collect()));
    let (mut asked, mut written) = (Vec::new(), Vec::new());
    for &(i, k, ..) in &runs {
        ask_run(&pieces[i..k], &mut asked, &mut written);
    }
    note_hot(&written);
    let now = next_asking();
    for (page, parts) in written {
        note_global_page(page, parts, now);
    }
    advance_journal_committed(now);
    let ahead = merged(asked);
    {
        let mut j = journal_mut();
        j.ahead_asked = now;
        j.ahead = ahead;
        AHEAD_ASKED.store(now, std::sync::atomic::Ordering::Release);
    }
}

/// Since the last frame line: the kernel askings that took a millisecond
/// or more, their microseconds, and the longest asking's. An asking walks
/// page tables, some ten microseconds for most ranges; in run 75 the 2,644
/// askings of a frame took 219 ms in the lines where the pass over the
/// heap's views ran long, 25-50 ms in the others. These numbers say
/// whether a few askings wait for something or all of them are slow.
#[cfg(feature = "diagnostics")]
static SLOW: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

#[cfg(feature = "diagnostics")]
fn slow(us: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    if us >= 1000 {
        SLOW[0].fetch_add(1, Relaxed);
        SLOW[1].fetch_add(us, Relaxed);
    }
    SLOW[2].fetch_max(us, Relaxed);
}

/// [`SLOW`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn slow_asks() -> [u64; 3] {
    [0, 1, 2].map(|i| SLOW[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// Whether a thread asks, between a submission's askings, about the memory
/// they found written (`VICTORY_ASK_EARLY=<ms>` between its rounds; off
/// unless given: in run cpu-2 the submissions' own askings were none the
/// cheaper for its 650 a frame, 12 to 18 ms where 9 were).
///
/// An asking's cost is the pages it finds written and resets, some 1.4
/// microseconds each, and the title writes 7,000 a frame: the first
/// submission that refreshes its 174 MB heap stood 8 to 10 ms in one call
/// (session play-1125-0203). Asked a little at a time while the title
/// records, the same pages are in the journal when the submission comes, and
/// its own asking finds those written since.
///
/// Nothing is seen later than before: a page goes into the journal as found
/// written by an asking of its own number, as from any thread that asks, and
/// the submission still asks for itself. A page the title writes again after
/// such a round faults once more.
fn early() -> Option<std::time::Duration> {
    static EVERY: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        let ms = match std::env::var("VICTORY_ASK_EARLY") {
            Ok(v) => v.trim().parse::<f64>().unwrap_or(2.0),
            Err(_) => 0.0,
        };
        std::time::Duration::try_from_secs_f64(ms / 1000.0).ok().filter(|d| !d.is_zero())
    })
}

/// The pieces of memory (by [`EARLY_PIECE`] pages) that submissions' askings
/// found written lately: how many pages each, halved every round of 64.
static HOT: Mutex<BTreeMap<usize, u32>> = Mutex::new(BTreeMap::new());
/// The pieces asked in a round, at most.
const EARLY_MOST: usize = 24;
/// The pages of a piece: 2 MiB.
const EARLY_PIECE: usize = (2 << 20) / PAGE;
/// Told when a submission asked.
static HOT_MOVED: Condvar = Condvar::new();

/// Since the last frame line: pieces asked early, the microseconds of it.
static EARLY: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// [`EARLY`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn early_asks() -> [u64; 2] {
    [0, 1].map(|i| EARLY[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// A submission's asking found `written` (pages).
fn note_hot(written: &[(usize, u16)]) {
    let Some(every) = early() else {
        return;
    };
    let mut hot = HOT.lock().unwrap_or_else(|e| e.into_inner());
    for (page, _) in written {
        let n = hot.entry(page / EARLY_PIECE).or_default();
        *n = (*n + 1).min(1 << 10);
    }
    HOT_MOVED.notify_one();
    drop(hot);
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-ask-early".into()).spawn(move || ask_early(every));
    });
}

fn ask_early(every: std::time::Duration) {
    use std::sync::atomic::Ordering::Relaxed;
    // So many rounds without a submission's asking: wait for one.
    const IDLE: u32 = 100;
    let mut round = 0u32;
    let mut idle = 0;
    let mut last = 0u64;
    loop {
        std::thread::sleep(every);
        let pieces: Vec<usize> = {
            let mut hot = HOT.lock().unwrap_or_else(|e| e.into_inner());
            let now = ASKED.load(Relaxed);
            idle = if now == last { idle + 1 } else { 0 };
            while idle > IDLE {
                hot = HOT_MOVED.wait(hot).unwrap_or_else(|e| e.into_inner());
                idle = 0;
            }
            round += 1;
            if round.is_multiple_of(64) {
                hot.retain(|_, n| {
                    *n /= 2;
                    *n > 0
                });
            }
            // The most written: a piece with a few pages is as dear to ask as
            // one with many.
            let mut most: Vec<(u32, usize)> = hot.iter().filter(|h| *h.1 >= 16).map(|(&p, &n)| (n, p)).collect();
            most.sort_unstable_by(|a, b| b.cmp(a));
            most.into_iter().take(EARLY_MOST).map(|(_, p)| p).collect()
        };
        let began = std::time::Instant::now();
        let mut asked = 0;
        for piece in pieces {
            // (A submission's asking stands: what it holds is answered from
            // the journal, and costs nothing here.)
            if published(piece * EARLY_PIECE * PAGE, (piece + 1) * EARLY_PIECE * PAGE) {
                continue;
            }
            asked += 1;
            let _ = writes(piece * EARLY_PIECE * PAGE, (piece + 1) * EARLY_PIECE * PAGE, false);
        }
        EARLY[0].fetch_add(asked, Relaxed);
        EARLY[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        last = ASKED.load(Relaxed);
    }
}

/// The submission's refreshes are done: `writes` asks the kernel again.
pub(crate) fn ask_ahead_done() {
    if is_kept() {
        return;
    }
    let mut j = journal_mut();
    if !j.kept {
        j.ahead.clear();
    }
}

/// Tier 1 (`W11-1` / `W13-4`): max contiguous `COLD_WW_PROTECTED` gap (in 64 KiB
/// blocks) bridged inside the same confirmed `WATCHED_REGIONS` reservation during
/// `ask_once` Pass 1 (`VICTORY_COLD_WW_SMALL_BRIDGE_BLOCKS`, default `8` =
/// `512 KiB`, `0` disables). Microbench on 7900X3D showed walking 512 KiB costs
/// `~0.56 us` vs `~3.1 us` per saved syscall (`5.5x` win), while `>= 9`-block
/// (`>= 576 KiB`) cold deserts stay skipped.
fn cold_ww_small_bridge_blocks() -> usize {
    static BLOCKS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BLOCKS.get_or_init(|| {
        std::env::var("VICTORY_COLD_WW_SMALL_BRIDGE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(8)
    })
}

/// Pass 1 of `ask_once`: groups sorted `pieces` into `(i, k, first, last)` runs
/// within `gap` and `AHEAD_MAX`, never crossing `is_blocked` (`PROTECTED` /
/// `VIEW_BLOCKS`) or distinct `WATCHED_REGIONS` reservations, and bridging
/// `COLD_WW_PROTECTED` gaps only when `<= small_cold_bridge` inside a confirmed
/// reservation (`first_region.is_some()`).
fn build_ask_runs(
    pieces: &[(usize, usize)],
    regions: &[(usize, usize)],
    gap: usize,
    cold_bridge: Option<usize>,
    mut is_blocked: impl FnMut(usize, usize) -> bool,
    mut is_cold: impl FnMut(usize, usize) -> bool,
    out: &mut Vec<(usize, usize, usize, usize)>,
) {
    let mut i = 0;
    while i < pieces.len() {
        let first = pieces[i].0;
        let mut last = pieces[i].1;
        let first_region = watched_region_of(regions, first);
        let mut k = i + 1;
        while k < pieces.len() {
            let (next_first, next_last) = pieces[k];
            if next_first > last + gap || last.max(next_last) - first > AHEAD_MAX {
                break;
            }
            if next_first > last && is_blocked(last, next_first) {
                break;
            }
            let same_region = match first_region {
                Some(r1) => {
                    if next_last <= r1.1 {
                        true
                    } else {
                        watched_region_of(regions, next_first).is_some_and(|r2| r1 == r2)
                    }
                }
                None => match watched_region_of(regions, next_first) {
                    Some(r2) => first >= r2.0,
                    None => true,
                },
            };
            if !same_region {
                break;
            }
            if let Some(small_cold_bridge) = cold_bridge
                && next_first > last
                && is_cold(last, next_first)
            {
                let can_bridge_small =
                    small_cold_bridge > 0 && first_region.is_some() && next_first - last <= small_cold_bridge;
                if !can_bridge_small {
                    break;
                }
            }
            last = last.max(next_last);
            k += 1;
        }
        out.push((i, k, first, last));
        i = k;
    }
}

/// Asks about `ranges` (everything a submission's lists refresh) in a single
/// pass, including lone ranges, and lets that asking stand until
/// [`ask_once_end`].
pub(crate) fn ask_once(ranges: &[(usize, usize)]) {
    #[derive(Default)]
    struct AskScratch {
        pieces: Vec<(usize, usize)>,
        runs: Vec<(usize, usize, usize, usize)>,
        hold_ranges: Vec<(usize, usize)>,
        asked: Vec<(usize, usize)>,
        written: Vec<(usize, u16)>,
    }
    thread_local! {
        static ASK_TLS: std::cell::RefCell<AskScratch> = const {
            std::cell::RefCell::new(AskScratch {
                pieces: Vec::new(),
                runs: Vec::new(),
                hold_ranges: Vec::new(),
                asked: Vec::new(),
                written: Vec::new(),
            })
        };
    }
    ask_once_end();
    crate::heap_hooks::tell_watch();
    let mut scratch = ASK_TLS.with_borrow_mut(std::mem::take);
    scratch.pieces.clear();
    scratch.runs.clear();
    scratch.hold_ranges.clear();
    scratch.asked.clear();
    scratch.written.clear();
    // Filter against L1-cached `PUBLISHED`/`OWNED`/`PROTECTED`/`VIEW_BLOCKS`
    // bitmaps BEFORE sorting: `perf_screen_wave9_ask_once_dedup_first` proved
    // sorting 3,000 interleaved spans first is 3.35x SLOWER (`28.1us` vs `8.4us`,
    // `-234.5%`) because `Acquire` bitmap probes cost ~2ns on x86-64 TSO while
    // `sort_unstable` over 3,000 spans swamps the savings.
    let cold_ww = cold_ww_guard_on();
    let prof = prof_refresh();
    {
        let has_owned = HAS_OWNED.load(std::sync::atomic::Ordering::Acquire);
        let owned_guard = has_owned.then(|| OWNED.read().unwrap_or_else(|e| e.into_inner()));
        let owned_slice: &[(usize, usize)] = owned_guard.as_deref().map_or(&[], Vec::as_slice);
        let mut prev_span = (usize::MAX, 0usize);
        for &(start, end) in ranges {
            if start >= end {
                continue;
            }
            let (first, last) = (start / PAGE, end.div_ceil(PAGE));
            if (first, last) == prev_span {
                continue;
            }
            prev_span = (first, last);
            if published_pages_after_tell(first, last) {
                continue;
            }
            if !owned_slice.is_empty() && owned_in(owned_slice, first, last) {
                continue;
            }
            if PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last) {
                continue;
            }
            if cold_ww {
                if COLD_WW_PROTECTED.all(first, last) {
                    scratch.asked.push((first, last));
                    if prof {
                        COLD_WW_SKIP_BLOCKS.fetch_add((last - first) as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
                if COLD_WW_PROTECTED.any(first, last) {
                    let skipped = split_cold_ww_range(first, last, &mut scratch.asked, &mut scratch.pieces);
                    if prof && skipped > 0 {
                        COLD_WW_SKIP_BLOCKS.fetch_add(skipped as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
            }
            scratch.pieces.push((first, last));
        }
    }
    if scratch.pieces.is_empty() && scratch.asked.is_empty() {
        ASK_TLS.with_borrow_mut(|slot| *slot = scratch);
        return;
    }
    if !scratch.pieces.is_empty() {
        scratch.pieces.sort_unstable();
        scratch.pieces.dedup();
        let gap = ahead_gap();
        let small_cold_bridge = cold_ww_small_bridge_blocks();
        {
            let regions = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
            build_ask_runs(
                &scratch.pieces,
                &regions,
                gap,
                cold_ww.then_some(small_cold_bridge),
                |lo, hi| PROTECTED.any(lo, hi) || VIEW_BLOCKS.any(lo, hi),
                |lo, hi| COLD_WW_PROTECTED.any(lo, hi),
                &mut scratch.runs,
            );
        }
        for &(.., first, last) in &scratch.runs {
            if let Some(prev) = scratch.hold_ranges.last_mut()
                && first <= prev.1
            {
                prev.1 = prev.1.max(last);
            } else {
                scratch.hold_ranges.push((first, last));
            }
        }
        let _held = Askings::hold_or_all(std::mem::take(&mut scratch.hold_ranges));
        // Keep `GetWriteWatch(..., RESET)` serial on `victory-ask`: calling it from
        // multiple threads concurrently hits Windows' process-wide working-set lock
        // convoy (3.95 ms -> 11.07 ms in Iter 6B).
        if prof {
            WALK_PROF.lock().unwrap_or_else(|e| e.into_inner()).ask_calls += 1;
        }
        ASK_DIAG_TLS.with(|tls| tls.set((true, [0; 4])));
        let diag_started = std::time::Instant::now();
        for &(i, k, ..) in &scratch.runs {
            ask_run_all(&scratch.pieces[i..k], &mut scratch.asked, &mut scratch.written);
        }
        let diag_run_ns = diag_started.elapsed().as_nanos() as u64;
        let diag_acc = ASK_DIAG_TLS.with(|tls| {
            let (_, acc) = tls.get();
            tls.set((false, [0; 4]));
            acc
        });
        // SAFETY: querying the calling thread's current logical processor index.
        let diag_cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
        ASK_DIAG[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[1].fetch_add(diag_acc[0], std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[2].fetch_add(diag_acc[1], std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[3].fetch_add(diag_acc[2], std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[4].fetch_add(diag_acc[3], std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[5].fetch_add(diag_run_ns, std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[6].fetch_or(1u64 << (diag_cpu & 63), std::sync::atomic::Ordering::Relaxed);
        if cold_ww {
            promote_cold_ww(&scratch.runs, &mut scratch.written);
        }
        let ahead = merged(std::mem::take(&mut scratch.asked));
        note_hot(&scratch.written);
        let jw_t = prof.then(std::time::Instant::now);
        let now = next_asking();
        for &(page, parts) in &scratch.written {
            note_global_page(page, parts, now);
        }
        advance_journal_committed(now);
        {
            let mut j = journal_mut();
            j.ahead_asked = now;
            AHEAD_ASKED.store(now, std::sync::atomic::Ordering::Release);
            j.kept = !ahead.is_empty();
            KEPT.store(j.kept, std::sync::atomic::Ordering::Release);
            j.ahead = ahead;
        }
        if let Some(t) = jw_t {
            WPROF[8].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    } else {
        if prof {
            WALK_PROF.lock().unwrap_or_else(|e| e.into_inner()).ask_calls += 1;
        }
        // SAFETY: querying the calling thread's current logical processor index.
        let diag_cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
        ASK_DIAG[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ASK_DIAG[6].fetch_or(1u64 << (diag_cpu & 63), std::sync::atomic::Ordering::Relaxed);
        let ahead = merged(std::mem::take(&mut scratch.asked));
        let jw_t = prof.then(std::time::Instant::now);
        let now = next_asking();
        {
            let mut j = journal_mut();
            j.ahead_asked = now;
            AHEAD_ASKED.store(now, std::sync::atomic::Ordering::Release);
            j.kept = !ahead.is_empty();
            KEPT.store(j.kept, std::sync::atomic::Ordering::Release);
            j.ahead = ahead;
        }
        if let Some(t) = jw_t {
            WPROF[8].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
    ASK_TLS.with_borrow_mut(|slot| *slot = scratch);
}

/// `VICTORY_ASK_FIRST=1` (off by default; with [`once`]): a submission's one
/// asking is begun as soon as the submission has the lock, on a thread kept
/// for it ([`ask_first`]), beside the planning of the steps done on the card
/// and the look at the flights in the air; the submission waits for it where
/// it asked before, and asks for more there if it has to ([`ask_more`]).
///
/// Why: the asking is the kernel resetting the pages found written, 4 to 5
/// ms a frame on the thread a frame waits for, and it reads nothing the
/// steps before it make (session 2026-11-28 00:45: 4.3 to 5.4 ms of asking,
/// 5.8 to 18.5 ms of planning ahead of it, a frame).
///
/// What changes: the asking is made a few hundred microseconds earlier in
/// the submission. Memory the title's other threads write in that time is
/// seen by the next submission's asking, as what they write while the
/// refreshes run is today ([`once`]); what this submission's lists read was
/// written before they were submitted. What does not change: after a wait
/// for flights (what they landed is title memory written) the asking is made
/// again, whole, where it was made before; and the ranges of the list of
/// steps done on the card, which is made after the asking was begun, are
/// asked there.
pub(crate) fn first() -> bool {
    crate::prod_default!("VICTORY_ASK_FIRST")
}

/// Persistent zero-allocation handoff slot between `victory-submit` and
/// `victory-ask` for [`ask_first`]. Avoids per-submission `mpsc`, `Box`,
/// `Arc<(Mutex, Condvar)>`, and `Vec` allocations, and uses bounded spinning
/// before parking so short submissions avoid kernel scheduler wakeup latency.
struct AskSlot {
    state: Mutex<(Vec<(usize, usize)>, Option<std::time::Instant>)>,
    req_cv: Condvar,
    done_cv: Condvar,
    req_seq: std::sync::atomic::AtomicU64,
    done_seq: std::sync::atomic::AtomicU64,
    worker_parked: std::sync::atomic::AtomicBool,
    waiter_parked: std::sync::atomic::AtomicBool,
}

/// `VICTORY_PROF_REFRESH=1` breakdown of `victory-ask`:
/// `[0]` = enqueue-to-worker-start scheduling delay ns, `[1]` = `ask_once` body ns, `[2]` = input ranges.
static ASK_PROF: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

pub(crate) fn ask_prof_take() -> [u64; 3] {
    std::array::from_fn(|i| ASK_PROF[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

impl AskSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new((Vec::new(), None)),
            req_cv: Condvar::new(),
            done_cv: Condvar::new(),
            req_seq: std::sync::atomic::AtomicU64::new(0),
            done_seq: std::sync::atomic::AtomicU64::new(0),
            worker_parked: std::sync::atomic::AtomicBool::new(false),
            waiter_parked: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn wait_for(&self, target: u64) {
        use std::sync::atomic::Ordering::SeqCst;
        if target == 0 || self.done_seq.load(SeqCst) >= target {
            return;
        }
        // `victory-submit` typically owns a dedicated core (`VICTORY_SUBMIT_CORE_ALONE=1`),
        // so bounded spinning avoids Condvar sleep/wakeup latency (~50-80 us per submission).
        let spin_us = crate::shadow::wait_spin().max(500);
        crate::shadow::spin_for(spin_us, || self.done_seq.load(SeqCst) >= target);
        if self.done_seq.load(SeqCst) >= target {
            return;
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while self.done_seq.load(SeqCst) < target {
            self.waiter_parked.store(true, SeqCst);
            if self.done_seq.load(SeqCst) >= target {
                self.waiter_parked.store(false, SeqCst);
                break;
            }
            g = self.done_cv.wait(g).unwrap_or_else(|e| e.into_inner());
            self.waiter_parked.store(false, SeqCst);
        }
    }
}

fn ask_slot() -> Option<&'static AskSlot> {
    static SLOT: std::sync::OnceLock<Option<&'static AskSlot>> = std::sync::OnceLock::new();
    *SLOT.get_or_init(|| {
        let slot: &'static AskSlot = Box::leak(Box::new(AskSlot::new()));
        let spawned = std::thread::Builder::new()
            .name("victory-ask".into())
            .spawn(move || {
                use std::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};
                crate::cores::keep_ask_core("victory-ask");
                // Keep `THREAD_PRIORITY_HIGHEST` set by `keep_ask_core` (do NOT
                // wrap in `cores::Priority`, which previously downgraded this
                // thread back to `ABOVE_NORMAL` behind `victory-send`/`wide`).
                let mut work_ranges: Vec<(usize, usize)> = Vec::new();
                let mut seen = 0u64;
                loop {
                    // Brief hot spin for tight back-to-back submissions before parking.
                    crate::shadow::spin_for(150, || slot.req_seq.load(Acquire) > seen);
                    let (target, enqueued_at) = {
                        let mut g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                        while slot.req_seq.load(Acquire) <= seen {
                            slot.worker_parked.store(true, Relaxed);
                            g = slot.req_cv.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                        slot.worker_parked.store(false, Relaxed);
                        let target = slot.req_seq.load(Acquire);
                        std::mem::swap(&mut work_ranges, &mut g.0);
                        (target, g.1.take())
                    };
                    let body_t = if let Some(t0) = enqueued_at {
                        ASK_PROF[0].fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
                        ASK_PROF[2].fetch_add(work_ranges.len() as u64, Relaxed);
                        Some(std::time::Instant::now())
                    } else {
                        None
                    };
                    // (However it ends, the submission that waits goes on: where no
                    // asking stands it makes its own.)
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask_once(&work_ranges)));
                    if let Some(t) = body_t {
                        ASK_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
                    }
                    seen = target;
                    slot.done_seq.store(target, SeqCst);
                    if slot.waiter_parked.load(SeqCst) {
                        let _g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                        slot.done_cv.notify_all();
                    }
                }
            })
            .is_ok();
        spawned.then_some(slot)
    })
}

/// A submission's one asking, begun by [`ask_first`]: whether it is made.
pub(crate) struct AskedFirst(u64);

impl AskedFirst {
    /// Until that asking is made (or has given up: [`ask_more`] finds out).
    pub(crate) fn wait(self) {
        if self.0 != 0
            && let Some(slot) = ask_slot()
        {
            slot.wait_for(self.0);
        }
    }
}

/// [`ask_once`] of `ranges`, begun on the thread kept for it ([`first`]);
/// here and now if there is no such thread.
pub(crate) fn ask_first(ranges: &[(usize, usize)]) -> AskedFirst {
    use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let Some(slot) = ask_slot() else {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask_once(ranges)));
        return AskedFirst(0);
    };
    // Ensure any previous unawaited request finished consuming `slot.state` before reusing it.
    let prev = slot.req_seq.load(Acquire);
    if slot.done_seq.load(Acquire) < prev {
        slot.wait_for(prev);
    }
    let (target, wake) = {
        let mut g = slot.state.lock().unwrap_or_else(|e| e.into_inner());
        g.0.clear();
        g.0.extend_from_slice(ranges);
        g.1 = prof_refresh().then(std::time::Instant::now);
        let target = slot.req_seq.fetch_add(1, Release) + 1;
        let wake = slot.worker_parked.load(Relaxed);
        (target, wake)
    };
    if wake {
        slot.req_cv.notify_one();
    }
    AskedFirst(target)
}

/// After [`ask_first`] was waited for: asks about what of `ranges` the
/// asking that stands does not hold, and it stands on; all of them, as
/// [`ask_once`] does, if none stands (the first found nothing to hold, or
/// gave up). Whether anything was asked.
pub(crate) fn ask_more(ranges: &[(usize, usize)]) -> bool {
    if !KEPT.load(std::sync::atomic::Ordering::Acquire) {
        ask_once(ranges);
        return true;
    }
    // Fast read-only check under `journal()` before cloning `j.ahead` or
    // taking `owned`/`refusals` locks: most `extra_ranges` from `own.list()`
    // are either already covered by `j.ahead` or lie in guarded view memory
    // (which `ask_rest` skips anyway).
    let quick_hit = {
        let j = journal();
        if !j.kept {
            None
        } else {
            Some(ranges.iter().all(|&(start, end)| {
                if start >= end {
                    return true;
                }
                let (first, last) = (start / PAGE, end.div_ceil(PAGE));
                ahead_contains(&j.ahead, first, last)
                    || PROTECTED.any(first, last)
                    || VIEW_BLOCKS.any(first, last)
            }))
        }
    };
    match quick_hit {
        None => {
            ask_once(ranges);
            return true;
        }
        Some(true) => return false,
        Some(false) => {}
    }
    let held = {
        let j = journal();
        j.kept.then(|| j.ahead.clone())
    };
    let Some(held) = held else {
        ask_once(ranges);
        return true;
    };
    // (Outside the journal's lock: `published`, `owned` and `refusals` have locks of their own.)
    crate::heap_hooks::tell_watch();
    let owned_ranges = owned_snapshot();
    let all_held = ranges.iter().all(|&(start, end)| {
        if start >= end || published_after_tell(start, end) {
            return true;
        }
        let (first, last) = (start / PAGE, end.div_ceil(PAGE));
        ahead_contains(&held, first, last)
            || owned_in(&owned_ranges, first, last)
            || PROTECTED.any(first, last)
            || VIEW_BLOCKS.any(first, last)
            || refusals(|r| r.contains(&(first, last)))
            || shared_refused_has(first, last)
    });
    if all_held {
        return false;
    }
    ask_rest(ranges);
    true
}

/// [`ask_once`] after its [`ask_ahead`]: what that left to `writes`, and the
/// asking stands.
fn ask_rest(ranges: &[(usize, usize)]) {
    // (Read, not taken: holding only its own pages ([`hold_pages`]), this
    // asking lets other threads ask meanwhile, and the journal goes on
    // answering them for what `ask_ahead` asked.)
    let mut ahead = journal().ahead.clone();
    // The ranges it asks about: those `ask_ahead` left, held until the
    // answers are in the journal.
    crate::heap_hooks::tell_watch();
    let owned_ranges = owned_snapshot();
    let mut pieces: Vec<(usize, usize)> = ranges
        .iter()
        .filter(|&&(start, end)| start < end && !published_after_tell(start, end))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        .filter(|&(first, last)| {
            !ahead_contains(&ahead, first, last)
                && !owned_in(&owned_ranges, first, last)
                && !(PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last))
        })
        .collect();
    if pieces.is_empty() {
        return;
    }
    pieces.sort_unstable();
    pieces.dedup();
    let alone = merged(pieces.clone());
    let _held = Askings::hold_or_all(alone.clone());
    // `ask_ahead` leaves a range that lies alone to `writes`, which asks
    // once per flush: with one asking for the submission that was every
    // such range asked again at each of its 70 flushes (run 76: 2,300
    // askings a frame with the switch on, as without it). They are asked
    // here, once; what is not write-watched stays with `writes`.
    // (Those held, and no others: a range's bits found since are no reason
    // to ask about a range not held.)
    let mut written = Vec::new();
    let mut added = Vec::new();
    for (first, last) in alone {
        if let Some(pages) = kernel_written(first, last) {
            written.extend(pages);
            added.push((first, last));
            continue;
        }
        // Pieces are sorted by start and the merged groups are disjoint.
        // Within this group, an earlier successful probe covers a piece
        // exactly when its end reaches the end of that piece.
        let begin = pieces.partition_point(|&(a, _)| a < first);
        let end = begin + pieces[begin..].partition_point(|&(a, _)| a < last);
        let mut covered_to = first;
        for &(a, b) in &pieces[begin..end] {
            if covered_to < b && let Some(pages) = kernel_written(a, b) {
                written.extend(pages);
                added.push((a, b));
                covered_to = b;
            }
        }
    }
    if !added.is_empty() {
        ahead.extend(added);
        ahead = merged(ahead);
    }
    note_hot(&written);
    let now = next_asking();
    for (page, parts) in written {
        note_global_page(page, parts, now);
    }
    advance_journal_committed(now);
    let mut j = journal_mut();
    // A number of its own, and the one this asking stands under: between
    // the two parts another thread may have asked about a range of the
    // second, copied it, and the title written it since. Under the first
    // part's number that write was older than the copy, and never copied.
    j.ahead_asked = now;
    AHEAD_ASKED.store(now, std::sync::atomic::Ordering::Release);
    j.kept = !ahead.is_empty();
    KEPT.store(j.kept, std::sync::atomic::Ordering::Release);
    j.ahead = ahead;
}

/// The submission's one asking stands no longer: its refreshes are done,
/// or title memory was written in a way the journal was not told.
pub(crate) fn ask_once_end() {
    if !is_kept() {
        return;
    }
    let mut j = journal_mut();
    if j.kept {
        j.kept = false;
        KEPT.store(false, std::sync::atomic::Ordering::Release);
        j.ahead.clear();
    }
}

/// Current monotonic asking epoch published by [`ask_once`], [`ask_ahead`],
/// or [`wrote`]. Callers caching `ahead_snapshot_into` bind their snapshot to
/// this epoch so stale coverage can never authorize a false clean skip.
#[inline]
pub(crate) fn ahead_asked_epoch() -> u64 {
    AHEAD_ASKED.load(std::sync::atomic::Ordering::Acquire)
}

/// We wrote title memory `[at, at + len)` while a submission's one asking
/// stands (the title's buffer copies, done at submission): its pages count
/// as written after that asking, so the refreshes that follow copy them.
pub(crate) fn wrote(at: usize, len: usize) {
    if len == 0 || !is_kept() {
        return;
    }
    let aliases = elsewhere(at, len);
    let now = next_asking();
    for page in at / PAGE..at.saturating_add(len).div_ceil(PAGE) {
        note_global_page(page, WHOLE, now);
    }
    for (_, others) in aliases {
        for other in others {
            note_global_page(other / PAGE, WHOLE, now);
        }
    }
    advance_journal_committed(now);
    let mut j = journal_mut();
    if !j.kept {
        return;
    }
    // What is copied from now on counts as copied after these writes (fork
    // PR 410): answers older than the writes in them made every refresh
    // until the next asking copy the pages again.
    j.ahead_asked = now;
    AHEAD_ASKED.store(now, std::sync::atomic::Ordering::Release);
}

/// The blocks of `[at, at + len)` whose pages the title shows at other
/// addresses too, and there.
fn elsewhere(at: usize, len: usize) -> Vec<(usize, Vec<usize>)> {
    elsewhere_in([(at, len)])
}

fn elsewhere_in(spans: impl IntoIterator<Item = (usize, usize)>) -> Vec<(usize, Vec<usize>)> {
    let mut spans = spans.into_iter()
        .filter(|&(_, len)| len != 0)
        .map(|(at, len)| (at / BLOCK * BLOCK, at.saturating_add(len)))
        .peekable();
    if spans.peek().is_none() {
        return Vec::new();
    }
    crate::inplace::shown_elsewhere_in(spans)
}

/// One kernel asking for `pieces` (page ranges in order); by halves if it
/// fails, as a run across two reservations or into memory that is not
/// write-watched does. A piece alone is left to [`writes`]. Adds what was
/// asked to `asked` and the pages found written to `written`.
fn ask_run(pieces: &[(usize, usize)], asked: &mut Vec<(usize, usize)>, written: &mut Vec<(usize, u16)>) {
    if pieces.len() < 2 {
        return;
    }
    let first = pieces[0].0;
    let last = pieces.iter().map(|p| p.1).max().unwrap_or(first);
    if kernel_written_into(first, last, written) {
        asked.push((first, last));
        return;
    }
    let (a, b) = pieces.split_at(pieces.len() / 2);
    ask_run(a, asked, written);
    ask_run(b, asked, written);
}

/// As [`ask_run`], but also asks single write-watched pieces directly when
/// `pieces.len() == 1` (used by single-pass [`ask_once`]).
fn ask_run_all(pieces: &[(usize, usize)], asked: &mut Vec<(usize, usize)>, written: &mut Vec<(usize, u16)>) {
    if pieces.is_empty() {
        return;
    }
    let first = pieces[0].0;
    let last = pieces.iter().map(|p| p.1).max().unwrap_or(first);
    if asked.iter().rev().take(4).any(|&(x, y)| x <= first && last <= y) {
        return;
    }
    if pieces.len() == 1 && (PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last)) {
        return;
    }
    if kernel_written_into(first, last, written) {
        asked.push((first, last));
        return;
    }
    if pieces.len() == 1 {
        return;
    }
    let (a, b) = pieces.split_at(pieces.len() / 2);
    ask_run_all(a, asked, written);
    ask_run_all(b, asked, written);
}

/// Whether `[first, last)` lies inside a sorted, non-touching `ahead` slice.
#[inline]
fn ahead_contains(ahead: &[(usize, usize)], first: usize, last: usize) -> bool {
    debug_assert!(ahead.windows(2).all(|w| w[0].1 < w[1].0));
    if ahead.len() <= 8 {
        ahead.iter().any(|&(a, b)| a <= first && last <= b)
    } else {
        let i = ahead.partition_point(|&(a, _)| a <= first);
        i > 0 && ahead[i - 1].1 >= last
    }
}

/// What [`writes`] would say of `[start, end)` from the journal alone, if
/// the range lies in one asked ahead ([`ask_ahead`], [`ask_once`]): the
/// pages written since tracking began and the asking that last found each
/// written, with the number of the asking that stands (as [`writes`] gives
/// it). `None` if the kernel would have to be asked.
pub(crate) fn asked(start: usize, end: usize) -> Option<(u64, Vec<(usize, u64)>)> {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let hit = {
        let j = journal();
        ahead_contains(&j.ahead, first, last).then_some(j.ahead_asked)
    };
    if let Some(asked) = hit {
        return Some((asked, WRITTEN_EPOCHS.collect_range(first, last)));
    }
    // Its owner tells its writes: an asking of its own, with nothing asked.
    owned(first, last).then(|| (next_asking(), WRITTEN_EPOCHS.collect_range(first, last)))
}

/// Whether [`writes`] of `[start, end)` would wait for another thread's
/// asking of some of it (a submission's holds everything).
pub(crate) fn would_wait(start: usize, end: usize, guarded: bool) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let ahead = ahead_contains(&journal().ahead, first, last);
    if ahead || guarded && published(start, end) {
        return false;
    }
    ASKING.0.lock().unwrap_or_else(|e| e.into_inner()).held.iter().any(|&(a, b)| a < last && first < b)
}

/// The pages of `[start, end)` (whole pages) as last written, for pages
/// written since tracking began: `(page number, asking)` in page order, and
/// this asking's number, which is higher than any in the list but those the
/// kernel just reported. `None` if the memory is not write-watched (nor,
/// with `guarded`, view memory, which is then guarded).
pub(crate) fn writes(start: usize, end: usize, guarded: bool) -> Option<(u64, Vec<(usize, u64)>)> {
    writes_with_kind(start, end, guarded, |first, last| WRITTEN_EPOCHS.collect_range(first, last))
        .map(|(now, pages, _)| (now, pages))
}

/// Like [`writes`], also returning whether view-memory guards answered (`true`)
/// so callers avoid redundant `watch::guarded(from, to)` scans.
#[allow(dead_code)]
pub(crate) fn writes_with_kind_pages(start: usize, end: usize, guarded: bool) -> Option<(u64, Vec<(usize, u64)>, bool)> {
    writes_with_kind(start, end, guarded, |first, last| WRITTEN_EPOCHS.collect_range(first, last))
}

#[cfg(test)]
pub(crate) fn writes_since(start: usize, end: usize, guarded: bool, since: u64) -> Option<(u64, bool)> {
    writes_since_with_kind(start, end, guarded, since).map(|(now, changed, _)| (now, changed))
}

/// Like [`writes_since`], additionally reporting whether the range was
/// answered by view-memory guards (`true`) rather than kernel write-watch
/// (`false`), so texture refreshes probe write-watch or view guards in one
/// call instead of issuing a failing `writes_since(..., false)` first.
pub(crate) fn writes_since_with_kind(start: usize, end: usize, guarded: bool, since: u64) -> Option<(u64, bool, bool)> {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    if last <= PageEpochs::MAX_PAGES {
        let (now, via_guard) = ensure_asked(start, end, guarded)?;
        let _ = JOURNAL_COMMITTED.load(std::sync::atomic::Ordering::Acquire);
        return Some((now, WRITTEN_EPOCHS.any_after(first, last, since), via_guard));
    }
    writes_with_kind(start, end, guarded, |f, l| WRITTEN_EPOCHS.any_after(f, l, since))
}

/// Like [`writes_with_kind_pages`], returning only `(now, was_guarded)` so
/// callers that read per-page epochs lock-free from [`WRITTEN_EPOCHS`] skip
/// `JOURNAL.read()` and avoid allocating a `Vec<(usize, u64)>` under the lock.
pub(crate) fn ensure_asked(start: usize, end: usize, guarded: bool) -> Option<(u64, bool)> {
    if guarded && soft().is_none() {
        materialize(start, end.saturating_sub(start));
    }
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    if HAS_OWNED.load(std::sync::atomic::Ordering::Acquire) && owned(first, last) {
        return Some((next_asking(), false));
    }
    if guarded && published(start, end) {
        if prof_refresh() {
            WPROF[13].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(2, 1);
            crate::faultbook::note(crate::faultbook::What::Known, first, last, 0);
        }
        return Some((next_asking(), true));
    }
    if KEPT.load(std::sync::atomic::Ordering::Acquire) {
        let jr_t = prof_refresh().then(std::time::Instant::now);
        let j = journal();
        let hit = ahead_contains(&j.ahead, first, last).then_some(j.ahead_asked);
        drop(j);
        if let Some(t) = jr_t {
            WPROF[7].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(asked) = hit {
            let via_guard = PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last);
            return Some((asked, via_guard));
        }
    }
    // Known view memory (`PROTECTED` or `VIEW_BLOCKS`): bypass the global
    // `Asking::hold` mutex/condvar completely because view guards serialize
    // per-shard via `GUARDS[shard]` and commit written epochs + `PUBLISHED`
    // directly under each shard lock before releasing it (`guard_and_commit`).
    let known_view = guarded && (PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last));
    if known_view {
        #[cfg(feature = "diagnostics")]
        let guarding = std::time::Instant::now();
        let now = guard_and_commit(first * PAGE, last * PAGE);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            let us = guarding.elapsed().as_micros() as u64;
            add(C::GuardUs, us);
            if now.is_some() {
                add(C::Watches, 1);
                add(C::WatchUs, us);
                slow(us);
            }
        }
        return now.map(|n| (n, true));
    }
    let hold_t = prof_refresh().then(std::time::Instant::now);
    let _range = Asking::hold(first, last);
    if let Some(t) = hold_t {
        WPROF[6].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    if KEPT.load(std::sync::atomic::Ordering::Acquire) {
        let jr_t = prof_refresh().then(std::time::Instant::now);
        let j = journal();
        let hit = ahead_contains(&j.ahead, first, last).then_some(j.ahead_asked);
        drop(j);
        if let Some(t) = jr_t {
            WPROF[7].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(asked) = hit {
            let via_guard = PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last);
            return Some((asked, via_guard));
        }
    }
    let refused = guarded && (PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last));
    if !refused && cold_ww_guard_on() {
        if COLD_WW_PROTECTED.all(first, last) {
            if prof_refresh() {
                COLD_WW_SKIP_BLOCKS.fetch_add((last - first) as u64, std::sync::atomic::Ordering::Relaxed);
            }
            return Some((next_asking(), false));
        }
        if COLD_WW_PROTECTED.any(first, last) {
            let mut non_cold = Vec::new();
            let mut cold_dummy = Vec::new();
            let skipped = split_cold_ww_range(first, last, &mut cold_dummy, &mut non_cold);
            if prof_refresh() && skipped > 0 {
                COLD_WW_SKIP_BLOCKS.fetch_add(skipped as u64, std::sync::atomic::Ordering::Relaxed);
            }
            let mut pages = Vec::new();
            let mut ok = true;
            for (lo, hi) in non_cold {
                if !kernel_written_into(lo, hi, &mut pages) {
                    ok = false;
                    break;
                }
            }
            if ok {
                if pages.is_empty() {
                    return Some((next_asking(), false));
                }
                let now = {
                    let jw_t = prof_refresh().then(std::time::Instant::now);
                    let now = next_asking();
                    for &(page, parts) in &pages {
                        note_global_page(page, parts, now);
                    }
                    advance_journal_committed(now);
                    if let Some(t) = jw_t {
                        WPROF[8].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    now
                };
                return Some((now, false));
            }
        }
    }
    let pages = match if refused { None } else { kernel_written(first, last) } {
        Some(pages) => pages,
        None => {
            if !guarded {
                return None;
            }
            #[cfg(feature = "diagnostics")]
            let guarding = std::time::Instant::now();
            // Commit written epochs and `PUBLISHED` atomically under each
            // shard lock (`guard_and_commit`), matching the `known_view` fast
            // path above so a concurrent asker taking `known_view` after we
            // set `PROTECTED`/`g.clean` can never observe a clean block whose
            // write epoch has not yet reached `WRITTEN_EPOCHS`.
            let now = guard_and_commit(first * PAGE, last * PAGE);
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                let us = guarding.elapsed().as_micros() as u64;
                add(C::GuardUs, us);
                if now.is_some() {
                    add(C::Watches, 1);
                    add(C::WatchUs, us);
                    slow(us);
                }
            }
            return now.map(|n| (n, true));
        }
    };
    if pages.is_empty() {
        return Some((next_asking(), false));
    }
    let now = {
        let jw_t = prof_refresh().then(std::time::Instant::now);
        let now = next_asking();
        for &(page, parts) in &pages {
            note_global_page(page, parts, now);
        }
        advance_journal_committed(now);
        if let Some(t) = jw_t {
            WPROF[8].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        now
    };
    Some((now, false))
}

fn writes_with_kind<T>(
    start: usize,
    end: usize,
    guarded: bool,
    project: impl Fn(usize, usize) -> T,
) -> Option<(u64, T, bool)> {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let (now, via_guard) = ensure_asked(start, end, guarded)?;
    let _ = JOURNAL_COMMITTED.load(std::sync::atomic::Ordering::Acquire);
    Some((now, project(first, last), via_guard))
}

/// Whether nothing of `[start, end)` was written that a copy with the notes
/// `copied_at` (the asking after which each page from page `base` on was taken)
/// and `ranged` (the asking after which a range that holds this one was taken
/// whole, or 0) does not hold, using a pre-snapshotted `ahead` list and
/// [`WRITTEN_EPOCHS`]. Acquires zero locks; `false` if something would have to
/// be asked.
pub(crate) fn nothing_new_with(
    ahead: &[(usize, usize)],
    start: usize,
    end: usize,
    base: usize,
    copied_at: &[std::sync::atomic::AtomicU64],
    ranged: u64,
) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let known = published(start, end);
    #[cfg(feature = "diagnostics")]
    if known {
        crate::faultbook::note(crate::faultbook::What::Known, first, last, 1);
    }
    // Check lock-free `ahead` snapshot before touching `OWNED.read()`, avoiding
    // ~18k RwLock refcount bounces per frame on ordinary write-watched spans.
    if !known
        && !ahead_contains(ahead, first, last)
        && !(HAS_OWNED.load(std::sync::atomic::Ordering::Acquire) && owned(first, last))
    {
        return false;
    }
    let Some(taken) = first.checked_sub(base).and_then(|from| copied_at.get(from..last - base)) else {
        return false;
    };
    WRITTEN_EPOCHS.all_within(first, last, taken, ranged)
}

/// Fast-path [`nothing_new_with`] when the caller has already verified
/// lock-free coverage via [`is_covered_by_ahead_lockfree`] (skipping
/// duplicate `published()`/`ahead_contains()`/`owned()` probes).
#[inline]
pub(crate) fn nothing_new_covered(
    start: usize,
    end: usize,
    base: usize,
    copied_at: &[std::sync::atomic::AtomicU64],
    ranged: u64,
) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let Some(taken) = first.checked_sub(base).and_then(|from| copied_at.get(from..last - base)) else {
        return false;
    };
    WRITTEN_EPOCHS.all_within(first, last, taken, ranged)
}

/// Zero-allocation single-range lock-free [`nothing_new_with`]: skips [`JOURNAL`]
/// entirely when `published(start, end)` is true, otherwise borrows `j.ahead`
/// without cloning.
pub(crate) fn nothing_new_single(
    start: usize,
    end: usize,
    base: usize,
    copied_at: &[std::sync::atomic::AtomicU64],
    ranged: u64,
) -> bool {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let known = published(start, end);
    #[cfg(feature = "diagnostics")]
    if known {
        crate::faultbook::note(crate::faultbook::What::Known, first, last, 1);
    }
    if !known
        && !ahead_contains(&journal().ahead, first, last)
        && !(HAS_OWNED.load(std::sync::atomic::Ordering::Acquire) && owned(first, last))
    {
        return false;
    }
    let Some(taken) = first.checked_sub(base).and_then(|from| copied_at.get(from..last - base)) else {
        return false;
    };
    WRITTEN_EPOCHS.all_within(first, last, taken, ranged)
}

impl Tracked {
    /// Takes changed pages of `[from, to)`, cut to the tracked range. A
    /// partial page stays changed so a later take can read its other bytes.
    pub(crate) fn take(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        let (from, to) = (from.max(self.start), to.min(self.end));
        if from >= to {
            return Vec::new();
        }
        let Some((_, pages)) = writes(from, to, true) else {
            return Vec::new();
        };
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let mut new: Vec<(usize, u64)> = Vec::new();
        for (page, write) in pages {
            let last = seen.get(&page).copied();
            if last.is_some_and(|last| last >= write) || (page * PAGE).max(from) >= ((page + 1) * PAGE).min(to) {
                continue;
            }
            // Keep partial pages dirty: the caller has not taken the rest.
            if (page * PAGE).max(self.start) >= from
                && ((page + 1) * PAGE).min(self.end) <= to
            {
                seen.insert(page, write);
            }
            new.push((page, last.unwrap_or(0)));
        }
        // Of a page taken before, the parts written since, where they are known.
        let parts = parts_written(&new);
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for (&(page, last), &parts) in new.iter().zip(&parts) {
            for (first, past) in part_runs(if last == 0 { WHOLE } else { parts }) {
                let (start, end) = ((page * PAGE + first * KERNEL_PAGE).max(from), (page * PAGE + past * KERNEL_PAGE).min(to));
                if start >= end {
                    continue;
                }
                match ranges.last_mut() {
                    Some((_, last)) if *last == start => *last = end,
                    _ => ranges.push((start, end)),
                }
            }
        }
        ranges
    }
}

/// Guarded blocks of view memory.
const BLOCK: usize = PAGE;

/// A bit per block of the address space, in pieces made when first needed
/// and never let go.
pub(crate) struct Bits([std::sync::atomic::AtomicPtr<BitsPiece>; Bits::PIECES]);

/// The bits of 4 GiB.
type BitsPiece = [std::sync::atomic::AtomicU64; Bits::WORDS];

impl Bits {
    pub(crate) const WORDS: usize = 1 << 10;
    /// 128 TiB, what a process has.
    pub(crate) const PIECES: usize = 1 << 15;
    pub(crate) const PIECE_BLOCKS: usize = Self::WORDS * 64;
    pub(crate) const MAX_BLOCKS: usize = Self::PIECES * Self::PIECE_BLOCKS;

    pub(crate) const fn new() -> Bits {
        Bits([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
    }

    fn piece(&self, word: usize) -> Option<&BitsPiece> {
        let piece = self.0.get(word / Bits::WORDS)?.load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: null, or a piece made by `set`, which is never freed.
        unsafe { piece.as_ref() }
    }

    pub(crate) fn set(&self, block: usize) {
        self.swap_on(block);
    }

    /// Sets every bit of `[first, last)`.
    pub(crate) fn set_range(&self, first: usize, last: usize) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
        let last = last.min(Bits::PIECES * Bits::WORDS * 64);
        let mut block = first;
        while block < last {
            let word = block / 64;
            let until = ((word + 1) * 64).min(last);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            let Some(place) = self.0.get(word / Bits::WORDS) else {
                break;
            };
            if place.load(Acquire).is_null() {
                let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
                let piece = Box::into_raw(piece);
                if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
                    // SAFETY: made just now, and another thread's is there.
                    drop(unsafe { Box::from_raw(piece) });
                }
            }
            if let Some(piece) = self.piece(word) {
                piece[word % Bits::WORDS].fetch_or(mask, SeqCst);
            }
            block = until;
        }
    }

    /// Sets it; whether it was set already (so too of a block outside the
    /// address space, which has no bit).
    fn swap_on(&self, block: usize) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
        let word = block / 64;
        let Some(place) = self.0.get(word / Bits::WORDS) else {
            return true;
        };
        if place.load(Acquire).is_null() {
            let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
            let piece = Box::into_raw(piece);
            if place.compare_exchange(std::ptr::null_mut(), piece, AcqRel, Acquire).is_err() {
                // SAFETY: made just now, and another thread's is there.
                drop(unsafe { Box::from_raw(piece) });
            }
        }
        let bit = 1 << (block % 64);
        self.piece(word).is_none_or(|piece| piece[word % Bits::WORDS].fetch_or(bit, SeqCst) & bit != 0)
    }

    /// Sixty-four of them.
    pub(crate) fn word(&self, word: usize) -> u64 {
        self.piece(word).map_or(0, |piece| piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Whether it was set, and is no more.
    fn take(&self, block: usize) -> bool {
        self.any(block, block + 1) && {
            let (word, bit) = (block / 64, 1 << (block % 64));
            self.piece(word)
                .is_some_and(|piece| piece[word % Bits::WORDS].fetch_and(!bit, std::sync::atomic::Ordering::SeqCst) & bit != 0)
        }
    }

    pub(crate) fn clear(&self, block: usize) {
        let word = block / 64;
        if let Some(piece) = self.piece(word) {
            // Ahead of the protection's change, and seen by whoever the
            // writer tells of its write.
            piece[word % Bits::WORDS].fetch_and(!(1 << (block % 64)), std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Clears those of `[first, last)`.
    pub(crate) fn clear_all(&self, first: usize, last: usize) {
        // (No bit past the address space's end.)
        let last = last.min(Bits::PIECES * Bits::WORDS * 64);
        let mut block = first;
        while block < last {
            let word = block / 64;
            let until = ((word + 1) * 64).min(last);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            match self.piece(word) {
                Some(piece) => {
                    piece[word % Bits::WORDS].fetch_and(!mask, std::sync::atomic::Ordering::SeqCst);
                    block = until;
                }
                // None of the piece's.
                None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
            }
        }
    }

    /// Whether a single bit is set (`SeqCst`, matching [`any`]).
    #[inline]
    pub(crate) fn has(&self, block: usize) -> bool {
        let word = block >> 6;
        self.piece(word)
            .is_some_and(|piece| (piece[word & (Bits::WORDS - 1)].load(std::sync::atomic::Ordering::SeqCst) >> (block & 63)) & 1 != 0)
    }

    /// Whether a single bit is set (`Acquire`, matching [`all`]).
    #[inline]
    fn has_acquire(&self, block: usize) -> bool {
        let word = block >> 6;
        self.piece(word)
            .is_some_and(|piece| (piece[word & (Bits::WORDS - 1)].load(std::sync::atomic::Ordering::Acquire) >> (block & 63)) & 1 != 0)
    }

    /// Sets all bits in `mask` of 64-block word `word` in one atomic `SeqCst` RMW.
    #[inline]
    fn set_word_mask(&self, word: usize, mask: u64) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, SeqCst};
        if mask == 0 {
            return;
        }
        let Some(place) = self.0.get(word / Bits::WORDS) else {
            return;
        };
        let mut ptr = place.load(Acquire);
        if ptr.is_null() {
            let piece: Box<BitsPiece> = Box::new([const { std::sync::atomic::AtomicU64::new(0) }; Bits::WORDS]);
            let raw = Box::into_raw(piece);
            match place.compare_exchange(std::ptr::null_mut(), raw, AcqRel, Acquire) {
                Ok(_) => ptr = raw,
                Err(existing) => {
                    // SAFETY: made just now, and another thread's is there.
                    drop(unsafe { Box::from_raw(raw) });
                    ptr = existing;
                }
            }
        }
        // SAFETY: non-null and permanently allocated.
        let piece = unsafe { &*ptr };
        piece[word % Bits::WORDS].fetch_or(mask, SeqCst);
    }

    /// Clears all bits in `mask` of 64-block word `word` in one atomic `SeqCst` RMW.
    #[inline]
    fn clear_word_mask(&self, word: usize, mask: u64) {
        if mask == 0 {
            return;
        }
        if let Some(piece) = self.piece(word) {
            piece[word % Bits::WORDS].fetch_and(!mask, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Atomically clears all bits in `mask` of 64-block word `word` and returns
    /// which of those bits were set. Skips the atomic RMW when no bits are set.
    #[inline]
    fn take_word_mask(&self, word: usize, mask: u64) -> u64 {
        use std::sync::atomic::Ordering::SeqCst;
        if mask == 0 {
            return 0;
        }
        let Some(piece) = self.piece(word) else {
            return 0;
        };
        let slot = &piece[word % Bits::WORDS];
        if slot.load(SeqCst) & mask == 0 {
            return 0;
        }
        slot.fetch_and(!mask, SeqCst) & mask
    }

    /// Whether a bit of `[first, last)` is set.
    #[inline]
    pub(crate) fn any(&self, first: usize, last: usize) -> bool {
        if first >= last {
            return false;
        }
        if first + 1 == last {
            return self.has(first);
        }
        let w0 = first >> 6;
        let w1 = (last - 1) >> 6;
        if w0 == w1 {
            let mask = (u64::MAX >> (64 - (last - first))) << (first & 63);
            return self
                .piece(w0)
                .is_some_and(|piece| piece[w0 & (Bits::WORDS - 1)].load(std::sync::atomic::Ordering::SeqCst) & mask != 0);
        }
        let mut block = first;
        while block < last {
            let word = block / 64;
            let until = ((word + 1) * 64).min(last);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            match self.piece(word) {
                Some(piece) => {
                    if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::SeqCst) & mask != 0 {
                        return true;
                    }
                    block = until;
                }
                // None of the piece's.
                None => block = (word / Bits::WORDS + 1) * Bits::WORDS * 64,
            }
        }
        false
    }

    /// Whether the bits of all of `[first, last)` are set (not so of none).
    #[inline]
    pub(crate) fn all(&self, first: usize, last: usize) -> bool {
        if first >= last {
            return false;
        }
        if first + 1 == last {
            return self.has_acquire(first);
        }
        let w0 = first >> 6;
        let w1 = (last - 1) >> 6;
        if w0 == w1 {
            let mask = (u64::MAX >> (64 - (last - first))) << (first & 63);
            return self
                .piece(w0)
                .is_some_and(|piece| piece[w0 & (Bits::WORDS - 1)].load(std::sync::atomic::Ordering::Acquire) & mask == mask);
        }
        let mut block = first;
        while block < last {
            let word = block / 64;
            let until = ((word + 1) * 64).min(last);
            let mask = (u64::MAX >> (64 - (until - block))) << (block % 64);
            let Some(piece) = self.piece(word) else {
                return false;
            };
            if piece[word % Bits::WORDS].load(std::sync::atomic::Ordering::Acquire) & mask != mask {
                return false;
            }
            block = until;
        }
        true
    }
}

/// The blocks that are read-only by our hand, not written since, and of
/// which the journal holds every write from before that: for those, what
/// [`writes`] answers is in the journal, and neither the kernel, nor the
/// guards' lock, nor [`ASKING`] need be asked.
///
/// Why that is so: a block's bit is set under the guards' lock while the
/// block is clean, by the asking that made it clean, after that asking noted
/// in the journal what it found ([`publish`]). It is cleared under the same
/// lock, before the block becomes writable again ([`open`]) or is forgotten
/// ([`title_memory_remapped`]). So while the bit is set nothing can have
/// written the block through this address, and who sees the bit and looks
/// at the journal after that finds every earlier write in it. A write that
/// comes while the bit is looked at is no different from one that comes just
/// after an asking: the next asking finds the block open.
///
/// So too for the blocks of placeholders that were copied as zeros
/// (`Guards::held`): nothing can be there before the runtime maps it, and
/// it tells of that ([`title_memory_remapped`]) before the title is.
/// Cache-line-aligned per-guard-shard dirty epoch counter (`256 Ã 4 MiB`
/// shards). Incremented on EVERY `PUBLISHED` invalidation (`clear`,
/// `clear_word_mask`, `clear_all`) and EVERY journal write (`note_global_page`,
/// `swap_max_word_mask`), enabling O(1) lock-free clean-shadow pre-filtering
/// (`clean_shard_epoch` + `shard_epoch_unchanged`) with zero missed writes.
#[repr(align(64))]
struct AlignedEpoch(std::sync::atomic::AtomicU64);

static SHARD_EPOCH: [AlignedEpoch; GUARD_SHARDS] =
    [const { AlignedEpoch(std::sync::atomic::AtomicU64::new(1)) }; GUARD_SHARDS];

/// 4096-entry L1/L2-resident (`32 KiB`) per-1-MiB-stripe monotonic write epoch
/// table for `MEM_WRITE_WATCH` (`watched == 1`) shadows (`VICTORY_WATCH_CLEAN_STRIPES`).
/// Bumped via `fetch_add(1, Release)` on every `note_global_page` so out-of-order
/// asking epochs can never miss an invalidation.
const WATCH_STRIPE_BUCKETS: usize = 4096;
static WATCH_STRIPE_EPOCHS: [std::sync::atomic::AtomicU64; WATCH_STRIPE_BUCKETS] =
    [const { std::sync::atomic::AtomicU64::new(1) }; WATCH_STRIPE_BUCKETS];

#[inline]
fn watch_stripe_bucket(stripe_1mb: usize) -> usize {
    (stripe_1mb.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52) & (WATCH_STRIPE_BUCKETS - 1)
}

#[inline]
fn bump_watch_stripe_epoch(page: usize) {
    WATCH_STRIPE_EPOCHS[watch_stripe_bucket(page >> 4)]
        .fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Snapshots the `(bucket_idx, epoch)` for a 1 MiB virtual-address stripe
/// (`stripe_1mb = va >> 20`).
#[inline]
pub(crate) fn watch_stripe_epoch(stripe_1mb: usize) -> (u16, u64) {
    let idx = watch_stripe_bucket(stripe_1mb);
    (idx as u16, WATCH_STRIPE_EPOCHS[idx].load(std::sync::atomic::Ordering::Acquire))
}

/// Fast 1-load check: returns `true` iff no `note_global_page` touched bucket
/// `idx` since `watch_stripe_epoch` returned `(idx, epoch)` (masked to 48 bits).
#[inline]
pub(crate) fn watch_stripe_epoch_unchanged(idx: u16, epoch48: u64) -> bool {
    const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
    (WATCH_STRIPE_EPOCHS[(idx as usize) & (WATCH_STRIPE_BUCKETS - 1)]
        .load(std::sync::atomic::Ordering::Acquire)
        & EP48_MASK)
        == epoch48
}

#[inline]
fn bump_shard_epoch(shard: usize) {
    SHARD_EPOCH[shard & (GUARD_SHARDS - 1)]
        .0
        .fetch_add(1, std::sync::atomic::Ordering::Release);
}

#[cfg(test)]
#[inline]
fn bump_shard_epochs(first: usize, last: usize) {
    if first >= last {
        return;
    }
    let w0 = first >> STRIPE_SHIFT;
    let w1 = (last - 1) >> STRIPE_SHIFT;
    if w1 - w0 >= GUARD_SHARDS - 1 {
        for s in 0..GUARD_SHARDS {
            bump_shard_epoch(s);
        }
    } else {
        for w in w0..=w1 {
            bump_shard_epoch(w & (GUARD_SHARDS - 1));
        }
    }
}

/// Lock-free check whether `[start, end)` is covered by the pre-snapshotted
/// `ahead` list (without walking `PageEpochs`).
#[inline]
pub(crate) fn is_covered_by_ahead_lockfree(ahead: &[(usize, usize)], start: usize, end: usize) -> bool {
    lockfree_known_epoch(ahead, start, end).is_some()
}

/// Lock-free per-shard guard-epoch snapshot for `[start, end)` when the range
/// fits within a single 4 MiB guard shard and is currently `published(start, end)`.
/// Returns `Some((shard, epoch))` (`epoch != 0`); any subsequent fault, remap,
/// unmap, free, beside-write, or journal write in `shard` bumps its epoch.
#[allow(dead_code)]
#[inline]
pub(crate) fn clean_shard_epoch(start: usize, end: usize) -> Option<(u8, u64)> {
    use std::sync::atomic::Ordering::{Acquire, SeqCst};
    if start >= end {
        return None;
    }
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    if (first >> STRIPE_SHIFT) != ((last - 1) >> STRIPE_SHIFT) {
        return None;
    }
    let s = guard_shard(first);
    let epoch = SHARD_EPOCH[s].0.load(SeqCst);
    if !published(start, end) {
        return None;
    }
    if SHARD_EPOCH[s].0.load(Acquire) != epoch {
        return None;
    }
    Some((s as u8, epoch))
}

#[cfg(test)]
pub(crate) fn test_guard_epoch(shard: u8) -> u64 {
    SHARD_EPOCH[shard as usize].0.load(std::sync::atomic::Ordering::Acquire)
}

/// Fast 1-load check: returns `true` iff zero faults, remaps, unmaps, frees,
/// beside-writes, or journal writes touched `shard` since `clean_shard_epoch`
/// returned `(shard, epoch)`. Callers must call `crate::heap_hooks::tell_watch()`
/// once per submission before relying on this check.
#[allow(dead_code)]
#[inline]
pub(crate) fn shard_epoch_unchanged(shard: u8, epoch: u64) -> bool {
    epoch != 0 && SHARD_EPOCH[shard as usize].0.load(std::sync::atomic::Ordering::Acquire) == epoch
}

/// Wrapper around [`Bits`] for [`PUBLISHED`] that structurally guarantees
/// [`SHARD_EPOCH`] is bumped on every `clear` / `clear_word_mask` / `clear_all`.
struct PublishedBits(Bits);

impl PublishedBits {
    const fn new() -> Self {
        Self(Bits::new())
    }
    #[inline]
    fn word(&self, word: usize) -> u64 {
        self.0.word(word)
    }
    #[inline]
    fn all(&self, first: usize, last: usize) -> bool {
        self.0.all(first, last)
    }
    #[inline]
    fn has_acquire(&self, block: usize) -> bool {
        self.0.has_acquire(block)
    }
    #[inline]
    fn set(&self, block: usize) {
        self.0.set(block);
    }
    #[inline]
    #[cfg(test)]
    fn set_range(&self, first: usize, last: usize) {
        self.0.set_range(first, last);
    }
    #[inline]
    fn set_word_mask(&self, word: usize, mask: u64) {
        self.0.set_word_mask(word, mask);
    }
    #[inline]
    fn clear(&self, block: usize) {
        self.0.clear(block);
        bump_shard_epoch(guard_shard(block));
    }
    #[inline]
    fn clear_word_mask(&self, word: usize, mask: u64) {
        self.0.clear_word_mask(word, mask);
        if mask != 0 {
            bump_shard_epoch(word & (GUARD_SHARDS - 1));
        }
    }
    #[inline]
    #[cfg(test)]
    fn clear_all(&self, first: usize, last: usize) {
        self.0.clear_all(first, last);
        bump_shard_epochs(first, last);
    }
}

static PUBLISHED: PublishedBits = PublishedBits::new();

/// The blocks read-only by our hand, or about to be: set under the guards'
/// lock ahead of the protection, cleared under it when the block is open
/// again. Who finds none set has no guard to open and need not wait for the
/// lock ([`writing`]): some 700 pieces a frame are landed in memory that is
/// no view.
static PROTECTED: Bits = Bits::new();

/// Lock-free hint bitset of 64 KiB blocks previously observed as view memory
/// (`MEM_MAPPED`): lets `writes_with_kind` skip failing `GetWriteWatch` calls
/// and lets `guard_with_publishable` skip `is_view` (`VirtualQuery`) and bridge
/// `VirtualProtect` calls safely across already-protected view blocks.
static VIEW_BLOCKS: Bits = Bits::new();

/// Lock-free mirror of `Guards::pending_protect`: 64 KiB blocks currently
/// undergoing out-of-lock `VirtualProtect(..., PAGE_READONLY)`. Cleared under
/// `GUARD_VP_GATE.write()` by `open_range` / `views_mapped` / `title_memory_unmapping`
/// so no out-of-lock protection can race with unguarding or kernel writes.
static PENDING_PROTECT: Bits = Bits::new();

/// Reader-writer barrier synchronizing out-of-lock `VirtualProtect(..., PAGE_READONLY)`
/// calls (`read()`, held across Pass 1 -> VP -> Pass 2) against `open_range` /
/// `views_mapped` / `title_memory_unmapping` (`write()`). Lock hierarchy is
/// strictly `GUARD_VP_GATE -> GUARDS[0..N] -> SHARD_PENDING -> LEFT_ALONE.read()`.
static GUARD_VP_GATE: RwLock<()> = RwLock::new(());

/// Whether `VirtualProtect(..., PAGE_READONLY)` in `guard_stripe`,
/// `cover_in_shard_plan`, and `finish_deferred_aliases` executes outside
/// `GUARDS[shard]` mutexes under `GUARD_VP_GATE.read()` (`VICTORY_GUARD_UNLOCKED_VP`,
/// default on via `toggled!`).
#[inline]
fn unlocked_vp() -> bool {
    crate::toggled!("VICTORY_GUARD_UNLOCKED_VP")
}

/// Lock-free hint bitset of 64 KiB blocks previously confirmed as private
/// `MEM_WRITE_WATCH` memory by a successful `GetWriteWatch` call. Lets newly
/// created or recycled [`crate::shadow::Shadow`] copies start with `watched = 1`
/// so `ask_first` coalesces them in one overlapped pass instead of issuing
/// per-shadow `GetWriteWatch` calls (`kok`) and `Asking::hold` waits inside
/// `refresh_front`. Cleared on every remap, unmap, free, view-guard, or
/// `GetWriteWatch` failure.
static WATCHED_BLOCKS: Bits = Bits::new();

/// Lock-free bitsets classifying 64 KiB guarded (`ww=0`) blocks for scoped
/// hot-block rest (`VICTORY_GUARD_HOT_DIFF_MS`):
/// - `DIFF_ELIGIBLE_BLOCKS`: blocks owned by a `can_diff_guarded()` carded
///   shadow whose 4 KiB AVX2 diff (`diff_copy_into`) prevents redundant PCIe
///   uploads while resting.
/// - `NON_DIFF_BLOCKS`: blocks touched by any guarded shadow that is NOT
///   `can_diff_guarded()` (non-carded or `changes_only`). Any overlap vetoes
///   hot-diff rest immediately so non-carded staging (`nc_mb`) never regresses.
static DIFF_ELIGIBLE_BLOCKS: Bits = Bits::new();
static NON_DIFF_BLOCKS: Bits = Bits::new();

/// Notes whether `[start, end)` is currently refreshed by a `can_diff_guarded()`
/// carded shadow (`diff_guarded = true`) or a non-diff guarded shadow (`false`).
/// Fast-path read check avoids atomic cache-line writes once steady state is set.
#[inline]
pub(crate) fn note_shadow_diff_guarded(start: usize, end: usize, diff_guarded: bool) {
    if start >= end {
        return;
    }
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    if diff_guarded {
        if !DIFF_ELIGIBLE_BLOCKS.all(first, last) {
            DIFF_ELIGIBLE_BLOCKS.set_range(first, last);
        }
    } else if !NON_DIFF_BLOCKS.all(first, last) {
        NON_DIFF_BLOCKS.set_range(first, last);
    }
}

#[inline]
fn clear_diff_blocks(first: usize, last: usize) {
    DIFF_ELIGIBLE_BLOCKS.clear_all(first, last);
    NON_DIFF_BLOCKS.clear_all(first, last);
}

#[inline]
fn block_hot_diff_eligible(block: usize) -> bool {
    DIFF_ELIGIBLE_BLOCKS.any(block, block + 1) && !NON_DIFF_BLOCKS.any(block, block + 1)
}

#[inline]
fn alias_views_non_diff_free(views: &[usize]) -> bool {
    views.iter().all(|&at| !NON_DIFF_BLOCKS.any(at / BLOCK, at / BLOCK + 1))
}

/// Whether every 64 KiB block of `[start, end)` was previously confirmed as
/// `MEM_WRITE_WATCH` memory and is neither view-mapped nor read-only guarded.
pub(crate) fn all_known_watched(start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    WATCHED_BLOCKS.all(first, last) && !VIEW_BLOCKS.any(first, last) && !PROTECTED.any(first, last)
}

/// The blocks the title's bytes were put in beside their guards
/// ([`put_beside`]) and that no asking has told as written since. Such a
/// block is as it was else: read-only, clean, and an asking that finds its
/// bit here takes the bit and tells it as written.
///
/// The bit is set when the bytes are in, at every view of the page, and
/// [`PUBLISHED`]'s is cleared after that. So an asking either finds the bit
/// or came before the title's thread went on from its write; and who takes
/// the bit reads the bytes after.
///
/// A write fault that opens a block without the guards' lock
/// ([`open_unlocked`]) sets it as well, for the block and for every other
/// view of its page, before the block can be written: those are told as
/// written by the next asking that finds them, as these are, whatever the
/// guards' notes of them still say. A change of what the address shows
/// ([`title_memory_remapped`], [`title_memory_unmapping`]) forgets the bit:
/// the block is told as written then anyway.
static BESIDE: Bits = Bits::new();

/// The blocks a write fault is opening, or has opened, without the guards'
/// lock ([`open_unlocked`]), until the next holder of the lock has brought
/// the guards' notes of them up to date ([`settle`]); the fault that sets a
/// block's bit owns it, and a fault that finds it set goes the locked way.
/// Such a block is told as written at every asking and left as it is: it is
/// not made read-only, nor noted clean or published, nor counted read-only
/// for another view of its page ([`protect_alias`]).
///
/// Why no write is missed: the fault sets this bit and [`BESIDE`]'s, and
/// clears [`PUBLISHED`]'s, all before the block is writable. Until the notes
/// are settled the guards may still have the block read-only and clean: who
/// relies on those notes under the lock (an asking, [`publish`], a guard of
/// another view) looks at this bit first, and who notes the block published
/// looks at it after, and takes the note back if it is set, as for
/// `BESIDE`. Whoever asks by the bits alone finds `PUBLISHED`'s cleared or
/// `BESIDE`'s set, as for bytes put in beside the guard. The fault is
/// settled under the lock by whoever takes it next, before anything else
/// (`guards`): a write the title makes after the fault, and before it asks
/// for anything to be taken, is in the guards' notes when the asking is.
static OPENING: Bits = Bits::new();

/// Of the blocks in [`OPENING`], those whose protection the fault has
/// changed: read-write from here until the fault is settled (nothing makes a
/// block of `OPENING` read-only). Set after the change, cleared by
/// [`settle`] before `OPENING`'s bit is.
///
/// For the other faults on the same block: they waited for it by asking
/// Windows whether the address was writable (`VirtualQuery`), which in a
/// cutscene took 0.3 to 0.4 ms a call on the title's threads, 35 to 46 calls
/// a frame, 11 to 15 ms a frame (`readmet3xt-lab/foxhound` timelines opt8
/// tl.55 and tl.70: the query waits for the address space lock behind the
/// opening fault's change of protection). The bit answers it.
///
/// Ported from `readmet3xt-lab/foxhound` commit `4349ab56` (GPL-3.0-or-later).
static OPEN_DONE: Bits = Bits::new();

thread_local! {
    /// The address this thread's last write fault was sent back to without
    /// a question to Windows ([`again`]), how often in a row, and when last.
    static AGAIN: std::cell::Cell<(usize, u32, Option<std::time::Instant>)> =
        const { std::cell::Cell::new((0, 0, None)) };
}

/// Whether this thread's write to `at`, which faulted, is made again with no
/// question asked: the block is open by what our bits say, so the write goes
/// through. `most` times in a row for one address (each within a millisecond
/// of the one before); after that `false`, and the caller asks Windows, as
/// before: what is read-only for another reason than ours faults `most`
/// times more and is then looked at as it always was.
fn again(at: usize, most: u32) -> bool {
    again_at(at, most, std::time::Instant::now())
}

fn again_at(at: usize, most: u32, now: std::time::Instant) -> bool {
    const NEAR: std::time::Duration = std::time::Duration::from_millis(1);
    let (last, times, when) = AGAIN.get();
    let recent = last == at && when.is_some_and(|w| now.saturating_duration_since(w) < NEAR);
    let times = if recent { times } else { 0 };
    if times >= most {
        AGAIN.set((at, times, Some(now)));
        return false;
    }
    AGAIN.set((at, times + 1, Some(now)));
    true
}

/// The other views of the pages of the blocks in [`OPENING`]: written by way
/// of a view a fault opened, and read-only still. Told as written at every
/// asking, and not noted clean or published, until the fault is settled,
/// which takes their clean notes.
static TOLD: Bits = Bits::new();

/// The blocks in `Guards::aliased`, for a fault that takes no lock: one that
/// finds its block's bit here tells the other views of its page as written,
/// as [`open`] does; one that does not, opens its block alone. The bit is
/// set before [`protect_alias`] looks at [`OPENING`]'s, and a fault sets that
/// before it looks here: of a fault and a guard that counts the block
/// read-only for another view, one sees the other.
static ALIASED: Bits = Bits::new();

/// A block a write fault opened without the guards' lock, when, whether its
/// aliases were already recorded, and [`hot`] as the faulting thread found it.
struct Opened {
    block: usize,
    at: std::time::Instant,
    had_others: bool,
    hot: Option<std::time::Duration>,
    /// The fault made the block writable; false when another fault opened it
    /// and it was settled in between, so a newer guard must be kept.
    took: bool,
}

/// Per-shard queue of unlocked fault settlements (`opened` blocks in this
/// shard, plus `(other_block, took)` alias clean-invalidations targeting this
/// shard) so locking shard `s` never needs to lock any other guard shard.
struct ShardPending {
    opened: Vec<Opened>,
    clears: Vec<(usize, bool)>,
}

static SHARD_PENDING: [Mutex<ShardPending>; GUARD_SHARDS] =
    [const { Mutex::new(ShardPending { opened: Vec::new(), clears: Vec::new() }) }; GUARD_SHARDS];
static SHARD_TO_SETTLE: [std::sync::atomic::AtomicU64; GUARD_SHARD_WORDS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; GUARD_SHARD_WORDS];

#[inline]
fn mark_shard_to_settle(shard: usize) {
    SHARD_TO_SETTLE[shard >> 6].fetch_or(1u64 << (shard & 63), std::sync::atomic::Ordering::SeqCst);
}

#[inline]
fn shard_needs_settle(shard: usize) -> bool {
    SHARD_TO_SETTLE[shard >> 6].load(std::sync::atomic::Ordering::SeqCst) & (1u64 << (shard & 63)) != 0
}

#[inline]
fn clear_shard_to_settle(shard: usize) {
    SHARD_TO_SETTLE[shard >> 6].fetch_and(!(1u64 << (shard & 63)), std::sync::atomic::Ordering::SeqCst);
}

/// Held by every test that maps, guards or asks about views of its own: the
/// guards, the views and the askings are global, so tests beside each other
/// see each other's. A view one test maps beside another's guarded block
/// makes that block be told as written again (a range a test expects clean
/// came back with its page), and one test's asking can take a write another
/// waits for. (After TaynanGT/Vice-Tay#246.) A test that runs others as part
/// of it (`faults_that_take_no_lock_tell_the_same`) holds it for them: on the
/// thread that holds it, it is not taken again.
#[cfg(test)]
pub(crate) fn one_view_test() -> ViewTest {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if VIEW_TEST_HELD.get() {
        return ViewTest(None);
    }
    let held = ONE.lock().unwrap_or_else(|e| e.into_inner());
    VIEW_TEST_HELD.set(true);
    ViewTest(Some(held))
}

/// Serializes unit tests that drive the global `ask_once` / `ask_once_end`
/// submission window (`JOURNAL.ahead` / `KEPT`) across `watch` and `host`.
#[cfg(test)]
pub(crate) fn one_submission_test() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
thread_local! {
    /// Whether this thread holds [`one_view_test`]'s lock.
    static VIEW_TEST_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`one_view_test`]'s hold: the lock, unless this thread had it already.
#[cfg(test)]
pub(crate) struct ViewTest(Option<std::sync::MutexGuard<'static, ()>>);

#[cfg(test)]
impl Drop for ViewTest {
    fn drop(&mut self) {
        if self.0.take().is_some() {
            VIEW_TEST_HELD.set(false);
        }
    }
}

/// Diagnostics, since the last line: write faults opened under the lock,
/// nanoseconds waiting for it, nanoseconds holding it; opened without it,
/// nanoseconds of that; and those that went the locked way after all.
#[cfg(feature = "diagnostics")]
static FAULTS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Opens guarded block `block` for a write fault without the guards' lock
/// ([`unlocked`]); whether it is writable now. `false`: the caller opens it
/// under the lock, as before, with nothing changed here but what that does
/// again (another thread is opening it, every view is to be opened, or its
/// protection could not be changed).
fn open_unlocked(block: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    #[cfg(feature = "diagnostics")]
    let began = std::time::Instant::now();
    if OPENING.swap_on(block) {
        return false;
    }
    // (Looked at after the bit above is set: see `ALIASED`.)
    let others: Vec<usize> = if ALIASED.any(block, block + 1) {
        crate::inplace::pages_of(block * BLOCK).into_iter().map(|page| page / BLOCK).filter(|&other| other != block).collect()
    } else {
        Vec::new()
    };
    // All told as written before the first can be.
    for &other in &others {
        TOLD.set(other);
        BESIDE.set(other);
    }
    BESIDE.set(block);
    for &other in &others {
        PUBLISHED.clear(other);
    }
    PUBLISHED.clear(block);
    put_count(block).store(0, Relaxed);
    let at = std::time::Instant::now();
    let mut old = 0;
    // SAFETY: a block we made read-only.
    let mut done = unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) } != 0;
    // `old == PAGE_READWRITE`: another fault had already made it writable,
    // and this one found it so; a guard taken since must be kept.
    let took = !(done && old == PAGE_READWRITE);
    if done && !matches!(old, PAGE_READONLY | PAGE_READWRITE) {
        // Not what we left there (as in `unguard`): other memory's, which
        // keeps its protection.
        // SAFETY: as above.
        unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old) };
        done = false;
    }
    if done {
        OPEN_DONE.set(block);
    }
    #[cfg(feature = "diagnostics")]
    let told = others.len();
    let had_others = !others.is_empty();
    // After the protection: who settles each shard may let its block be guarded again.
    for other in others {
        let os = guard_shard(other);
        let mut p = SHARD_PENDING[os].lock().unwrap_or_else(|e| e.into_inner());
        p.clears.push((other, took));
        mark_shard_to_settle(os);
    }
    {
        let bs = guard_shard(block);
        let mut p = SHARD_PENDING[bs].lock().unwrap_or_else(|e| e.into_inner());
        p.opened.push(Opened { block, at, had_others, hot: hot(), took });
        mark_shard_to_settle(bs);
    }
    #[cfg(feature = "diagnostics")]
    {
        tally(8, at.elapsed().as_nanos() as u64);
        if done {
            let ns = began.elapsed().as_nanos() as u64;
            FAULTS[3].fetch_add(1, Relaxed);
            FAULTS[4].fetch_add(ns, Relaxed);
            crate::faultbook::note(crate::faultbook::What::Unlocked, block, told, ns);
        }
    }
    done
}

/// Brings into shard `shard`'s guard notes any blocks faults opened without
/// their lock ([`open_unlocked`]) and any alias clean-invalidations targeting
/// `shard`. Called by [`guard_lock`] before returning the shard's lock.
fn settle_shard(shard: usize, g: &mut Guards) {
    if !shard_needs_settle(shard) {
        return;
    }
    let (opened, clears) = {
        let mut p = SHARD_PENDING[shard].lock().unwrap_or_else(|e| e.into_inner());
        let o = std::mem::take(&mut p.opened);
        let c = std::mem::take(&mut p.clears);
        clear_shard_to_settle(shard);
        (o, c)
    };
    for (other, took) in clears {
        if took {
            g.clean.remove(other);
            PUBLISHED.clear(other);
        }
        TOLD.clear(other);
    }
    for Opened { block, at, had_others, hot, took } in opened {
        if !took {
            OPEN_DONE.clear(block);
            OPENING.clear(block);
            continue;
        }
        let was_aliased = g.aliased.contains(block);
        if was_aliased {
            if !had_others {
                // Guarded with its other views after the fault looked: queue
                // clean-invalidations onto each alias's shard without taking
                // any other guard shard lock while holding `shard`.
                for other in crate::inplace::pages_of(block * BLOCK)
                    .into_iter()
                    .map(|page| page / BLOCK)
                    .filter(|&other| other != block)
                {
                    PUBLISHED.clear(other);
                    let os = guard_shard(other);
                    if os == shard {
                        g.clean.remove(other);
                    } else {
                        TOLD.set(other);
                        let mut p = SHARD_PENDING[os].lock().unwrap_or_else(|e| e.into_inner());
                        p.clears.push((other, true));
                        mark_shard_to_settle(os);
                    }
                }
            }
            g.unalias(block);
        }
        if g.cancel_pending(block) {
            PROTECTED.clear(block);
        }
        if g.protected.remove(block) {
            g.clean.remove(block);
            PUBLISHED.clear(block);
            PROTECTED.clear(block);
        }
        let is_aliased = was_aliased || had_others;
        let eff_hot = if is_aliased {
            match (hot, hot_alias()) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        } else {
            hot
        };
        g.opened_at(block, at, eff_hot);
        OPEN_DONE.clear(block);
        OPENING.clear(block);
    }
}

/// Whether a block of `[first, last)` is being opened by a fault without the
/// guards' lock, or is another view of such a block's page, and the guards'
/// notes of it are not settled yet.
fn unsettled(first: usize, last: usize) -> bool {
    OPENING.any(first, last) || TOLD.any(first, last)
}

/// How much was put into a block beside its guard since it was last told as
/// written (`crate::titlewrite::MOST`), by a few bits of its number.
static PUT: [std::sync::atomic::AtomicU32; 1 << 13] = [const { std::sync::atomic::AtomicU32::new(0) }; 1 << 13];

fn put_count(block: usize) -> &'static std::sync::atomic::AtomicU32 {
    &PUT[block % PUT.len()]
}

/// Whether [`put_beside`] put it there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Beside {
    Done,
    /// The block has had its share.
    Full,
    /// Not guarded, or there is no other way to its page, or the runtime is
    /// changing a mapping.
    Cannot,
}

/// Whether a block of `[at, at + len)` is (or is about to be) read-only by
/// our hand. `len` is not 0.
#[inline]
pub(crate) fn guards_any(at: usize, len: usize) -> bool {
    let (first, last) = (at / BLOCK, (at.saturating_add(len) - 1) / BLOCK + 1);
    PROTECTED.any(first, last) || PENDING_PROTECT.any(first, last)
}

/// Whether EVERY 64 KiB block in `[first, last)` is guarded (`PROTECTED` or
/// `PENDING_PROTECT`). Fast-paths via 64-block word loads on `PROTECTED.all`.
#[inline]
pub(crate) fn guards_all(first: usize, last: usize) -> bool {
    if first >= last {
        return true;
    }
    if PROTECTED.all(first, last) {
        return true;
    }
    (first..last).all(|b| PROTECTED.has(b) || PENDING_PROTECT.has(b))
}

/// The title's bytes for a guarded block, put in by `put` at our own view of
/// the same page: it is given what to add to an address of the block (as by
/// `wrapping_add`). `weight`: how much of the block's share it is.
pub(crate) fn put_beside(block: usize, weight: u32, put: impl FnOnce(usize)) -> Beside {
    use std::sync::atomic::Ordering::Relaxed;
    // (Being opened by a fault that took no lock: guarded no more.)
    if !PROTECTED.any(block, block + 1) || OPENING.any(block, block + 1) {
        return Beside::Cannot;
    }
    let count = put_count(block);
    if count.load(Relaxed) + weight > crate::titlewrite::MOST {
        return Beside::Full;
    }
    // No mapping changes until all is told: a view of the page that came
    // after the look at them would not be.
    let Some(_reading) = title_memory_reading_now() else {
        return Beside::Cannot;
    };
    let Some((page, shown)) = crate::inplace::beside_page(block * BLOCK) else {
        return Beside::Cannot;
    };
    put(page.wrapping_sub(block * BLOCK));
    count.fetch_add(weight, Relaxed);
    for view in shown.iter().filter(|&&view| view != 0) {
        BESIDE.set(view / BLOCK);
    }
    for view in shown.iter().filter(|&&view| view != 0) {
        PUBLISHED.clear(view / BLOCK);
    }
    Beside::Done
}

/// A faulting store of the title's leaves `block` as it is: whether it may be
/// left out (until that has been so often, since the block was taken, that
/// the faults cost more than opening it).
pub(crate) fn nothing_put(block: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let count = put_count(block);
    count.load(Relaxed) < crate::titlewrite::MOST && count.fetch_add(1, Relaxed) < crate::titlewrite::MOST
}

/// Descriptor heap hooks (`crate::heap_hooks`): the 64 KiB block of title
/// memory at `at` was written through our own view of its page, with no
/// fault. It is told as written at every address the title shows the page
/// at, as [`put_beside`] tells it: the guard stays, the block is no longer
/// known by its bit, and the next asking takes it.
pub(crate) fn written_beside(at: usize) {
    let page = at / BLOCK * BLOCK;
    crate::inplace::with_pages_of(page, |views| {
        if views.is_empty() {
            let block = page / BLOCK;
            BESIDE.set(block);
            PUBLISHED.clear(block);
        } else {
            for &view in views {
                BESIDE.set(view / BLOCK);
            }
            for &view in views {
                PUBLISHED.clear(view / BLOCK);
            }
        }
    });
}

/// Batched word-level [`written_beside`] for `heap_hooks::tell_watch`: handles
/// all unaliased blocks in `word` (`mask`) with ONE `BESIDE.set_word_mask` and
/// ONE `PUBLISHED.clear_word_mask` (which bumps `SHARD_EPOCH`), routing only
/// aliased / many-aliased / sub-block bits to [`written_beside`].
pub(crate) fn written_beside_word(word: usize, mask: u64) {
    if mask == 0 {
        return;
    }
    let mut slow = if !crate::inplace::has_sub_block_views() {
        let slow = mask & (crate::inplace::aliased_word(word) | crate::inplace::many_aliased_word(word));
        let fast = mask & !slow;
        if fast != 0 {
            BESIDE.set_word_mask(word, fast);
            PUBLISHED.clear_word_mask(word, fast);
        }
        slow
    } else {
        mask
    };
    while slow != 0 {
        let bit = slow.trailing_zeros() as usize;
        written_beside((word * 64 + bit) * BLOCK);
        slow &= slow - 1;
    }
}

/// Descriptor heap hooks: the blocks of `[first, last)` that are neither
/// guarded nor known to be unmapped (memory that is to stay guarded, and was
/// opened by a change of mapping or by a write of ours).
pub(crate) fn unguarded(first: usize, last: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut cur = first;
    while cur < last {
        let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
        let g = guard_lock(guard_shard(cur));
        for block in cur..to {
            if !g.protected.contains(block) && !g.absent.contains(block) {
                out.push(block);
            }
        }
        cur = to;
    }
    out
}

/// The title is about to write block by block around `at`: as by a fault.
pub(crate) fn opened_for_writing(at: usize) {
    if open_range(at, at + 1, false) != 0 {
        guard_lock(guard_shard(at / BLOCK)).opened(at / BLOCK);
    }
}

/// Whether `block` lies in a placeholder: a reservation in which pages come
/// to be only by mapping a view (or an allocation) in its place, which an
/// ordinary commit cannot do.
fn placeholder(block: usize) -> bool {
    /// `MEMORY_REGION_INFORMATION` (ntddk).
    #[repr(C)]
    #[derive(Default)]
    struct Region {
        allocation_base: usize,
        allocation_protect: u32,
        region_type: u32,
        region_size: usize,
        commit_size: usize,
        partition_id: usize,
        node_preference: usize,
    }
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtQueryVirtualMemory(
            process: *mut std::ffi::c_void,
            at: *const std::ffi::c_void,
            class: u32,
            out: *mut std::ffi::c_void,
            len: usize,
            returned: *mut usize,
        ) -> i32;
    }
    // (Class 3 answers with the kind of memory in that word, not the flags.)
    const MEMORY_REGION_INFORMATION_EX: u32 = 7;
    const PLACEHOLDER_RESERVATION: u32 = 1 << 8;
    // `STATUS_INVALID_INFO_CLASS`: a host that does not know the class
    // (Wine and Proton). There the runtime's own placeholders tell
    // ([`title_placeholder_reserved`]); else no hole was ever known and each
    // asking put a question to the host for each of them (16,000 a frame
    // under the guards' lock on Proton, 50 ms a frame of all threads' time
    // waiting for it).
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
    static UNKNOWN_CLASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if UNKNOWN_CLASS.load(std::sync::atomic::Ordering::Relaxed) {
        return reserved_placeholder(block);
    }
    let mut region = Region::default();
    // SAFETY: the answer's room and its size.
    let status = unsafe {
        NtQueryVirtualMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            (block * BLOCK) as *const _,
            MEMORY_REGION_INFORMATION_EX,
            (&raw mut region).cast(),
            size_of::<Region>(),
            std::ptr::null_mut(),
        )
    };
    if status == STATUS_INVALID_INFO_CLASS {
        if !UNKNOWN_CLASS.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "the host does not tell placeholders (MemoryRegionInformationEx): the runtime's own reservations are taken instead"
            );
        }
        return reserved_placeholder(block);
    }
    status >= 0 && region.region_type & PLACEHOLDER_RESERVATION != 0
}

/// The title's placeholder reservations as the runtime made them: start to
/// end, in bytes. Asked only where the host cannot tell placeholders
/// ([`placeholder`]).
static PLACEHOLDERS: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

/// The runtime reserved `[at, at + len)` for the title as a placeholder,
/// into which pages come only by mapping a view (or an allocation) in its
/// place. Splitting it later keeps every part a placeholder.
pub fn title_placeholder_reserved(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner()).insert(at, at.saturating_add(len));
}

/// Whether `block` lies in a placeholder the runtime reserved.
fn reserved_placeholder(block: usize) -> bool {
    let at = block * BLOCK;
    let held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    held.range(..=at).next_back().is_some_and(|(_, &end)| at + BLOCK <= end)
}

/// The reservations of [`PLACEHOLDERS`] that `[at, at + len)` frees (with no
/// length: the one beginning at `at`) are none any more.
fn placeholders_freed(at: usize, len: usize) {
    let mut held = PLACEHOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    if held.is_empty() {
        return;
    }
    if len == 0 {
        held.remove(&at);
        return;
    }
    let end = at.saturating_add(len);
    let gone: Vec<usize> = held.range(..end).filter(|&(_, &e)| e > at).map(|(&s, _)| s).collect();
    for start in gone {
        held.remove(&start);
    }
}

/// The runtime gave the title memory at `[at, at + len)`, allocated or
/// committed: what was known of holes there is asked again.
pub fn title_memory_allocated(at: usize, len: usize) {
    refusals_given(at, len);
    if len == 0 {
        return;
    }
    let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    VIEW_BLOCKS.clear_all(first, last);
    WATCHED_BLOCKS.clear_all(first, last);
    clear_diff_blocks(first, last);
    forget_watched_regions(first, last);
    forget_gpu_resident_range(first, last);
    let mut cur = first;
    while cur < last {
        let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
        let mut g = guard_lock(guard_shard(cur));
        let blocks: Vec<usize> = g.held.range(cur..to).collect();
        for block in blocks {
            g.held.remove(block);
            PUBLISHED.clear(block);
        }
        cur = to;
    }
}

/// Once a frame: a fraction of the known holes are looked at, in case one
/// was filled with nobody telling ([`title_memory_allocated`],
/// [`title_memory_remapped`]), which no title we know does.
pub(crate) fn look_at_holes() {
    static SHARD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let s = SHARD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) & (GUARD_SHARDS - 1);
    let blocks: Vec<usize> = {
        let g = guard_lock(s);
        g.held.range(..).collect()
    };
    let mut until = 0;
    for block in blocks {
        if block >= until {
            until = uncommitted_end(block);
        }
        if block >= until {
            let mut g = guard_lock(s);
            if g.held.remove(block) {
                PUBLISHED.clear(block);
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    tracing::warn!(
                        address = format_args!("{:#x}", block * BLOCK),
                        "a placeholder of the title's was filled with nobody telling"
                    );
                });
            }
        }
    }
}

/// Whether a block of `[start, end)` is view memory read-only by our hand:
/// the kernel keeps no written pages of it and would refuse an asking.
#[cfg(feature = "diagnostics")]
pub(crate) fn guarded(start: usize, end: usize) -> bool {
    PROTECTED.any(start / BLOCK, end.div_ceil(BLOCK))
}

/// Whether nothing of `[start, end)` can have been written since an asking
/// noted it in the journal ([`PUBLISHED`]).
fn published(start: usize, end: usize) -> bool {
    // (Blocks written through our view by the heap hooks are told first.)
    crate::heap_hooks::tell_watch();
    published_after_tell(start, end)
}

#[inline]
fn published_pages_after_tell(first: usize, last: usize) -> bool {
    // (In this order: who puts something in beside a guard sets the one bit,
    // then clears the other, which an asking that is publishing the block may
    // just be setting.)
    if first + 1 == last {
        return PUBLISHED.has_acquire(first) && !BESIDE.has(first);
    }
    PUBLISHED.all(first, last) && !BESIDE.any(first, last)
}

#[inline]
fn published_after_tell(start: usize, end: usize) -> bool {
    published_pages_after_tell(start / BLOCK, end.div_ceil(BLOCK))
}

/// Since the last frame line: what asking about title memory was. Kernel
/// askings and the KiB they walked; view ranges answered by their bits, by
/// the guards whole clean, and block by block; blocks made read-only; blocks
/// opened by ourselves; nanoseconds waiting for the guards' lock and
/// nanoseconds of changing protections (all threads); questions to Windows
/// about holes; kernel askings refused; nanoseconds in kernel askings; the
/// 4 KiB pages they found written.
#[cfg(feature = "diagnostics")]
static ASKS: [std::sync::atomic::AtomicU64; 13] = [const { std::sync::atomic::AtomicU64::new(0) }; 13];

#[cfg(feature = "diagnostics")]
fn tally(what: usize, n: u64) {
    ASKS[what].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// [`ASKS`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn asks() -> [u64; 13] {
    std::array::from_fn(|i| ASKS[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

pub(crate) fn prof_refresh() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::asked_for!("VICTORY_PROF_REFRESH"))
}

/// Lightweight release-mode breakdown when `VICTORY_PROF_REFRESH=1`:
/// 0: guard calls, 1: guards_timed ns, 2: protect ns, 3: kernel refused,
/// 4: kernel ok calls, 5: kernel ok ns, 6: Asking::hold ns,
/// 7: journal_read ns, 8: journal_write ns, 9: unsure_vq ns,
/// 10: prot_cover ns, 11: publish_known ns, 12: unsure_calls, 13: pub_hit.
static WPROF: [std::sync::atomic::AtomicU64; 14] = [const { std::sync::atomic::AtomicU64::new(0) }; 14];
/// Fine-grained breakdown of `cover_in_shard` (`VICTORY_PROF_REFRESH=1`):
/// 0: aliased blocks visited, 1: alias VirtualProtect calls, 2: alias VirtualProtect ns,
/// 3: cross-shard deferred blocks, 4: blocks left non-clean (failed cover),
/// 5: alias blocks sent to VirtualProtect that were recently fault-opened (<100 ms).
static PCOV_PROF: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Windowed `GetWriteWatch(RESET)` walk/dirty-ratio/top-5 breakdown, strictly
/// active only when `VICTORY_PROF_REFRESH=1` (zero overhead when off).
struct WalkProf {
    ask_calls: u64,
    kok_calls: u64,
    walked_bytes: u64,
    walked_kpages: u64,
    dirty_kpages: u64,
    lock_wait_ns: u64,
    /// Top-5 widest distinct `(len_bytes, start_addr, dirty_kpages, walked_kpages)` spans.
    top5: [(usize, usize, usize, usize); 5],
    /// Per-reservation `(region_base, region_len, walked_bytes, dirty_kpages, calls)`.
    regions: Vec<(usize, usize, u64, u64, u64)>,
}

impl WalkProf {
    const fn empty() -> Self {
        Self {
            ask_calls: 0,
            kok_calls: 0,
            walked_bytes: 0,
            walked_kpages: 0,
            dirty_kpages: 0,
            lock_wait_ns: 0,
            top5: [(0, 0, 0, 0); 5],
            regions: Vec::new(),
        }
    }

    fn record(
        &mut self,
        start_addr: usize,
        len_bytes: usize,
        walked_kpages: usize,
        dirty_kpages: usize,
        lock_wait_ns: u64,
        region: Option<(usize, usize)>,
    ) {
        self.kok_calls += 1;
        self.walked_bytes += len_bytes as u64;
        self.walked_kpages += walked_kpages as u64;
        self.dirty_kpages += dirty_kpages as u64;
        self.lock_wait_ns += lock_wait_ns;

        if let Some((r_base, r_len)) = region {
            if let Some(entry) = self.regions.iter_mut().find(|r| r.0 == r_base) {
                entry.1 = entry.1.max(r_len);
                entry.2 += len_bytes as u64;
                entry.3 += dirty_kpages as u64;
                entry.4 += 1;
            } else if self.regions.len() < 16 {
                self.regions.push((r_base, r_len, len_bytes as u64, dirty_kpages as u64, 1));
            }
        }

        if let Some(slot) = self.top5.iter_mut().find(|e| e.0 > 0 && e.1 == start_addr) {
            if len_bytes >= slot.0 {
                *slot = (len_bytes, start_addr, dirty_kpages, walked_kpages);
            }
        } else if let Some(min_slot) = self.top5.iter_mut().min_by_key(|e| e.0)
            && len_bytes > min_slot.0
        {
            *min_slot = (len_bytes, start_addr, dirty_kpages, walked_kpages);
        }
    }
}

static WALK_PROF: Mutex<WalkProf> = Mutex::new(WalkProf::empty());

fn record_walk_prof(
    start_addr: usize,
    len_bytes: usize,
    walked_kpages: usize,
    dirty_kpages: usize,
    lock_wait_ns: u64,
    region: Option<(usize, usize)>,
) {
    WALK_PROF.lock().unwrap_or_else(|e| e.into_inner()).record(
        start_addr,
        len_bytes,
        walked_kpages,
        dirty_kpages,
        lock_wait_ns,
        region,
    );
}

fn log_walk_prof_window() {
    let mut wp = std::mem::replace(
        &mut *WALK_PROF.lock().unwrap_or_else(|e| e.into_inner()),
        WalkProf::empty(),
    );
    let cold_live = COLD_WW_LIVE_BLOCKS.load(std::sync::atomic::Ordering::Relaxed);
    let cold_skip = COLD_WW_SKIP_BLOCKS.swap(0, std::sync::atomic::Ordering::Relaxed);
    let cold_prom = COLD_WW_PROMOTE_BLOCKS.swap(0, std::sync::atomic::Ordering::Relaxed);
    let cold_faults = COLD_WW_FAULTS.swap(0, std::sync::atomic::Ordering::Relaxed);
    let cold_rej: [u64; 6] =
        std::array::from_fn(|i| COLD_WW_REJECTS[i].swap(0, std::sync::atomic::Ordering::Relaxed));
    if wp.kok_calls == 0 && cold_skip == 0 {
        return;
    }
    let dirty_pct = if wp.walked_kpages > 0 {
        100.0 * wp.dirty_kpages as f64 / wp.walked_kpages as f64
    } else {
        0.0
    };
    let mb_per_ask = if wp.ask_calls > 0 {
        (wp.walked_bytes as f64 / 1048576.0) / wp.ask_calls as f64
    } else {
        0.0
    };
    wp.regions.sort_unstable_by_key(|a| std::cmp::Reverse(a.2));
    let reg_str: String = wp
        .regions
        .iter()
        .take(5)
        .map(|&(base, rlen, wbytes, dk, calls)| {
            format!(
                "{:#x}({:.0}MB):{:.0}MB/{}d/{}c",
                base,
                rlen as f64 / 1048576.0,
                wbytes as f64 / 1048576.0,
                dk,
                calls,
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    wp.top5.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    let top_str: String = wp
        .top5
        .iter()
        .filter(|e| e.0 > 0)
        .map(|&(len, start, dk, wk)| {
            let pct = if wk > 0 { 100.0 * dk as f64 / wk as f64 } else { 0.0 };
            format!("{:#x}+{:.1}MB({:.1}%d)", start, len as f64 / 1048576.0, pct)
        })
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        "ask_walk_prof: ask={} kok={} walked={:.1}MB ({:.1}MB/ask) dirty={}/{} ({:.2}%) lock_wait={:.2}ms | cold(live={:.1}MB skip={:.1}MB prom={:.1}MB faults={} rej=r:{}/p4:{}/nrw:{}/la:{}/cd:{}/vp:{}) | regions=[{}] | top5=[{}]",
        wp.ask_calls,
        wp.kok_calls,
        wp.walked_bytes as f64 / 1048576.0,
        mb_per_ask,
        wp.dirty_kpages,
        wp.walked_kpages,
        dirty_pct,
        wp.lock_wait_ns as f64 / 1e6,
        (cold_live * PAGE as u64) as f64 / 1048576.0,
        (cold_skip * PAGE as u64) as f64 / 1048576.0,
        (cold_prom * PAGE as u64) as f64 / 1048576.0,
        cold_faults,
        cold_rej[0],
        cold_rej[1],
        cold_rej[2],
        cold_rej[3],
        cold_rej[4],
        cold_rej[5],
        reg_str,
        top_str,
    );
}

pub(crate) fn wprof_take() -> [u64; 14] {
    if prof_refresh() {
        log_walk_prof_window();
    }
    std::array::from_fn(|i| WPROF[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

pub(crate) fn pcov_prof_take() -> [u64; 6] {
    std::array::from_fn(|i| PCOV_PROF[i].swap(0, std::sync::atomic::Ordering::Relaxed))
}

/// 256 independent guard shards, one per 4 MiB stripe (`64 * 64 KiB` = 1 `u64`
/// bitmap word, wrapping every 1 GiB instead of 256 MiB to cut cross-heap shard
/// collisions by 4x). Multi-shard operations always lock in strictly ascending
/// shard order via [`GuardSet`], guaranteeing deadlock freedom.
const GUARD_SHARDS: usize = 256;
const GUARD_SHARD_WORDS: usize = GUARD_SHARDS / 64;
const STRIPE_SHIFT: usize = 6;

#[derive(Clone, Copy, Default)]
struct ShardMask([u64; GUARD_SHARD_WORDS]);

impl ShardMask {
    const EMPTY: Self = Self([0; GUARD_SHARD_WORDS]);
    const ALL: Self = Self([u64::MAX; GUARD_SHARD_WORDS]);

    #[inline]
    fn set(&mut self, shard: usize) {
        self.0[shard >> 6] |= 1u64 << (shard & 63);
    }

    #[inline]
    fn contains(&self, shard: usize) -> bool {
        (self.0[shard >> 6] >> (shard & 63)) & 1 != 0
    }

    #[inline]
    fn union_with(&mut self, other: Self) {
        for i in 0..GUARD_SHARD_WORDS {
            self.0[i] |= other.0[i];
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    #[inline]
    fn for_each(self, mut f: impl FnMut(usize)) {
        for (wi, mut bits) in self.0.into_iter().enumerate() {
            let base = wi << 6;
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                f(base + b);
            }
        }
    }
}

#[inline]
fn guard_shard(block: usize) -> usize {
    (block >> STRIPE_SHIFT) & (GUARD_SHARDS - 1)
}

#[inline]
fn shard_mask(first: usize, last: usize) -> ShardMask {
    if first >= last {
        return ShardMask::EMPTY;
    }
    let w0 = first >> STRIPE_SHIFT;
    let w1 = (last - 1) >> STRIPE_SHIFT;
    if w1 - w0 >= GUARD_SHARDS - 1 {
        return ShardMask::ALL;
    }
    let mut mask = ShardMask::EMPTY;
    for w in w0..=w1 {
        mask.set(w & (GUARD_SHARDS - 1));
    }
    mask
}

/// Locks shard `shard` of [`GUARDS`], settling any pending unlocked faults for
/// that shard first.
fn guard_lock(shard: usize) -> std::sync::MutexGuard<'static, Guards> {
    let mut g = match GUARDS[shard].try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => waited(3, || GUARDS[shard].lock().unwrap_or_else(|e| e.into_inner())),
    };
    settle_shard(shard, &mut g);
    g
}

/// [`guard_lock`], with wait time counted.
fn guard_lock_timed(shard: usize) -> std::sync::MutexGuard<'static, Guards> {
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    #[cfg(not(feature = "diagnostics"))]
    let started = prof_refresh().then(std::time::Instant::now);
    let g = guard_lock(shard);
    #[cfg(feature = "diagnostics")]
    {
        let ns = started.elapsed().as_nanos() as u64;
        tally(7, ns);
        if prof_refresh() {
            WPROF[1].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    if let Some(s) = started {
        WPROF[1].fetch_add(s.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    g
}

/// Ordered multi-shard guard lock set (`mask` bits locked strictly 0..256).
struct GuardSet {
    mask: ShardMask,
    guards: Vec<(usize, std::sync::MutexGuard<'static, Guards>)>,
}

impl GuardSet {
    fn lock(mask: ShardMask, timed: bool) -> GuardSet {
        let count: usize = mask.0.iter().map(|w| w.count_ones() as usize).sum();
        let mut guards = Vec::with_capacity(count);
        mask.for_each(|s| {
            guards.push((s, if timed { guard_lock_timed(s) } else { guard_lock(s) }));
        });
        GuardSet { mask, guards }
    }

    #[inline]
    fn has(&self, shard: usize) -> bool {
        self.mask.contains(shard)
    }

    #[inline]
    fn shard(&self, shard: usize) -> &Guards {
        let i = self.guards.binary_search_by_key(&shard, |&(s, _)| s).expect("guard shard locked");
        &self.guards[i].1
    }

    #[inline]
    fn shard_mut(&mut self, shard: usize) -> &mut Guards {
        let i = self.guards.binary_search_by_key(&shard, |&(s, _)| s).expect("guard shard locked");
        &mut self.guards[i].1
    }

    #[cfg(test)]
    #[inline]
    fn for_block(&self, block: usize) -> &Guards {
        self.shard(guard_shard(block))
    }

    #[inline]
    fn for_block_mut(&mut self, block: usize) -> &mut Guards {
        self.shard_mut(guard_shard(block))
    }
}

/// A set of blocks, a bit each: a fault, or a look at a range of thousands of
/// blocks, is a few words of it and no walk through a tree of every guarded
/// block there is.
struct Blocks(BTreeMap<usize, Box<[u64; Blocks::WORDS]>>);

impl Blocks {
    /// The words of 4 GiB.
    const WORDS: usize = 1 << 10;
    const IN_PIECE: usize = Blocks::WORDS * 64;

    const fn new() -> Blocks {
        Blocks(BTreeMap::new())
    }

    pub(crate) fn word(&self, word: usize) -> u64 {
        self.0.get(&(word / Blocks::WORDS)).map_or(0, |piece| piece[word % Blocks::WORDS])
    }

    fn contains(&self, block: usize) -> bool {
        self.word(block / 64) >> (block % 64) & 1 != 0
    }

    /// Whether it was not there.
    fn insert(&mut self, block: usize) -> bool {
        let piece = self.0.entry(block / Blocks::IN_PIECE).or_insert_with(|| Box::new([0; Blocks::WORDS]));
        let word = &mut piece[block % Blocks::IN_PIECE / 64];
        let was = *word;
        *word |= 1 << (block % 64);
        was != *word
    }

    /// Whether it was there.
    fn remove(&mut self, block: usize) -> bool {
        let Some(piece) = self.0.get_mut(&(block / Blocks::IN_PIECE)) else {
            return false;
        };
        let word = &mut piece[block % Blocks::IN_PIECE / 64];
        let was = *word;
        *word &= !(1 << (block % 64));
        was != *word
    }

    /// Inserts all bits in `mask` of 64-block word `word` in one tree lookup.
    #[inline]
    fn insert_word_mask(&mut self, word: usize, mask: u64) {
        if mask == 0 {
            return;
        }
        let piece = self.0.entry(word / Blocks::WORDS).or_insert_with(|| Box::new([0; Blocks::WORDS]));
        piece[word % Blocks::WORDS] |= mask;
    }

    /// Removes all bits in `mask` of 64-block word `word` in one tree lookup.
    #[inline]
    fn remove_word_mask(&mut self, word: usize, mask: u64) {
        if mask == 0 {
            return;
        }
        if let Some(piece) = self.0.get_mut(&(word / Blocks::WORDS)) {
            piece[word % Blocks::WORDS] &= !mask;
        }
    }

    fn insert_all(&mut self, blocks: std::ops::Range<usize>) {
        for block in blocks {
            self.insert(block);
        }
    }

    /// Those of `range`, in order.
    fn range(&self, range: impl RangeBounds<usize>) -> impl Iterator<Item = usize> + '_ {
        let first = match range.start_bound() {
            Bound::Included(&first) => first,
            Bound::Excluded(&before) => before.saturating_add(1),
            Bound::Unbounded => 0,
        };
        // (Exclusive. No block's number is near the top.)
        let last = match range.end_bound() {
            Bound::Included(&last) => last.saturating_add(1),
            Bound::Excluded(&last) => last,
            Bound::Unbounded => usize::MAX,
        }
        .max(first);
        self.0.range(first / Blocks::IN_PIECE..=last / Blocks::IN_PIECE).flat_map(move |(&piece, words)| {
            let base = piece * Blocks::IN_PIECE;
            let from = first.max(base) - base;
            let to = last.min(base + Blocks::IN_PIECE).saturating_sub(base);
            let words = if from < to { &words[from / 64..to.div_ceil(64)] } else { &[][..] };
            words.iter().enumerate().flat_map(move |(k, &bits)| {
                let at = (from / 64 + k) * 64;
                BitsOf(bits & in_word(at, from, to)).map(move |bit| base + at + bit)
            })
        })
    }

    #[allow(dead_code)]
    fn len(&self) -> usize {
        self.0.values().flat_map(|piece| piece.iter()).map(|word| word.count_ones() as usize).sum()
    }

    /// Whether every block of `[first, last)` is there (`range(first..last).count() == last - first`,
    /// a word at a time instead of a block at a time). [`guard`] asks it of every range it is given,
    /// under the guards' lock, and a frame's ranges are some 150,000 blocks.
    #[allow(dead_code)]
    fn all(&self, first: usize, last: usize) -> bool {
        let mut block = first;
        while block < last {
            let Some(piece) = self.0.get(&(block / Blocks::IN_PIECE)) else {
                return false;
            };
            let base = block / Blocks::IN_PIECE * Blocks::IN_PIECE;
            let piece_end = (base + Blocks::IN_PIECE).min(last);
            while block < piece_end {
                let at = block / 64 * 64;
                let mask = in_word(at, block, piece_end);
                if piece[(at - base) / 64] & mask != mask {
                    return false;
                }
                block = (at + 64).min(piece_end);
            }
        }
        true
    }
}

/// Of the 64 blocks from `at` on, those in `[from, to)`, a bit each.
fn in_word(at: usize, from: usize, to: usize) -> u64 {
    let low = from.saturating_sub(at).min(64);
    let high = to.saturating_sub(at).min(64);
    if low >= high { 0 } else { (u64::MAX >> (64 - (high - low))) << low }
}

/// The bits of a word that are set, by number.
struct BitsOf(u64);

impl Iterator for BitsOf {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        let bit = (self.0 != 0).then(|| self.0.trailing_zeros() as usize)?;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}

/// How long a block the title has just opened by a write is left open by
/// those that take it (`VICTORY_GUARD_REST=<microseconds>`, 3,000 unless
/// given; `0`: not at all, as before).
///
/// 220 of a frame's 586 faults came within 3 ms after a refresh had taken the
/// block and made it read-only, while the title was still writing it, and
/// what a refresh takes is asked about again by the next within a millisecond
/// (run faults-1): made read-only, written, opened, up to a dozen times a
/// frame. A block that rests counts as written at each asking, so nothing is
/// missed; it is read-only at the first asking after its rest, which the
/// title's later writes are seen by.
fn rest() -> std::time::Duration {
    #[cfg(test)]
    {
        REST_IN_TEST.get()
    }
    #[cfg(not(test))]
    {
        static US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        if !crate::toggled!("VICTORY_GUARD_REST") {
            return std::time::Duration::ZERO;
        }
        let us = *US.get_or_init(|| {
            std::env::var("VICTORY_GUARD_REST").ok().and_then(|v| v.trim().parse().ok()).filter(|us| *us > 1).unwrap_or(3_000)
        });
        std::time::Duration::from_micros(us)
    }
}

#[cfg(test)]
thread_local! {
    /// [`rest`], for what this thread asks.
    static REST_IN_TEST: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
    /// [`hot`], for this thread's faults.
    static HOT_IN_TEST: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
    /// [`hot_diff`], for scoped diff-guarded hot-block rest in unit tests.
    static HOT_DIFF_IN_TEST: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

/// How long a block the title writes again and again is left open
/// (`VICTORY_GUARD_HOT=<milliseconds>`; off unless given, 50 when only
/// `VICTORY_AB` names it, which turns it on and off): a block that a write
/// fault opens within that time after its last rest ended rests that long.
///
/// Nearly every block a frame makes read-only is written again and faults:
/// 321 to 1,017 blocks made read-only and 323 to 331 guard faults a frame
/// in play (logs coolfox-20261126-155824 and -172435), each fault a change
/// of protection on a title thread and each guarding one on ours, with the
/// guards' lock held. A block that rests counts as written at every asking,
/// as for [`rest`], so nothing is missed: it is copied at each refresh that
/// takes it while it rests, with no fault and no change of protection.
fn hot() -> Option<std::time::Duration> {
    #[cfg(test)]
    {
        let keep = HOT_IN_TEST.get();
        (!keep.is_zero()).then_some(keep)
    }
    #[cfg(not(test))]
    {
        static HOT: std::sync::OnceLock<(std::time::Duration, Option<u32>)> = std::sync::OnceLock::new();
        let &(keep, _bit) = HOT.get_or_init(|| {
            let ms = std::env::var("VICTORY_GUARD_HOT").ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|ms| *ms > 0.0);
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            let bit = crate::ab::bit("VICTORY_GUARD_HOT");
            #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
            let bit = None;
            let ms = ms.or(bit.map(|_| 50.0)).unwrap_or(0.0);
            (std::time::Duration::from_secs_f64(ms.min(1e6) / 1000.0), bit)
        });
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        if _bit.is_some_and(|bit| !crate::ab::on(bit)) {
            return None;
        }
        (!keep.is_zero()).then_some(keep)
    }
}

/// How long a repeatedly-faulting **aliased** block rests before being
/// re-protected (`VICTORY_GUARD_HOT_ALIAS=<milliseconds>`, opt-in; default `0`).
///
/// Resting hot aliases skips `VirtualProtect` syscalls in `cover_in_shard_mask`,
/// but currently also keeps overlapping non-carded and `changes_only` shadows
/// unpublished (`a145b`: `nc_mb` `9 -> 27.7 MB`, `card_sync` `1.0 -> 2.0 ms`),
/// so it remains opt-in until scoped strictly to diff-copied carded blocks.
fn hot_alias() -> Option<std::time::Duration> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        static HOT_ALIAS: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
        let keep = *HOT_ALIAS.get_or_init(|| {
            let ms = std::env::var("VICTORY_GUARD_HOT_ALIAS")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|ms| *ms > 0.0)
                .unwrap_or(0.0);
            std::time::Duration::from_secs_f64(ms.min(1e6) / 1000.0)
        });
        (!keep.is_zero()).then_some(keep)
    }
}

/// Scoped hot-block rest duration (`VICTORY_GUARD_HOT_DIFF_MS`, default `0` ms
/// disabled; set > 0 to opt in) applied strictly to blocks (and their write
/// aliases) exclusively owned by `can_diff_guarded()` carded shadows.
///
/// Measured on RTX 4090 D (`PID 8112` vs `21936`, clean `b0506a46`): disabling
/// hot-block rest (`0` ms) cut `refreshes_ms` from `13.52 -> 9.11 ms`
/// (`-4.41 ms`) and `cpu_submit_ms` from `24.59 -> 19.20 ms` (`-5.39 ms`)
/// because leaving hot blocks unprotected forced full-block software diffs on
/// every submission instead of narrow faulted-page tracking.
fn hot_diff() -> Option<std::time::Duration> {
    #[cfg(test)]
    {
        let keep = HOT_DIFF_IN_TEST.get();
        (!keep.is_zero()).then_some(keep)
    }
    #[cfg(not(test))]
    {
        static HOT_DIFF: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
        let keep = *HOT_DIFF.get_or_init(|| {
            let ms = match std::env::var("VICTORY_GUARD_HOT_DIFF_MS") {
                Ok(v) => v.trim().parse::<f64>().ok().filter(|ms| *ms >= 0.0).unwrap_or(0.0),
                Err(_) => 0.0,
            };
            std::time::Duration::from_secs_f64(ms.min(1e6) / 1000.0)
        });
        (!keep.is_zero()).then_some(keep)
    }
}

struct Guards {
    /// Blocks we made read-only.
    protected: Blocks,
    /// Blocks currently undergoing out-of-lock `VirtualProtect(..., PAGE_READONLY)`.
    pending_protect: Blocks,
    /// Exact `(block, token)` ownership table for [`Self::pending_protect`] so
    /// concurrent `open_range`/`settle_shard` cancellation + re-protect on a new
    /// token never confuse Pass 2 commits.
    pending_tokens: Vec<(usize, u64)>,
    pending_seq: u64,
    /// Of those, the ones not written since a copy took them.
    clean: Blocks,
    /// Blocks already copied as zeros. While they remain wholly uncommitted,
    /// the copy can skip hundreds of MB of failing kernel reads per world frame.
    absent: Blocks,
    /// Of those, the ones in placeholders ([`known_holes`]).
    held: Blocks,
    /// Blocks that were absent and turned out to be other memory than views
    /// when something was there again: never guarded, copied every time.
    foreign: BTreeSet<usize>,
    /// Blocks whose page is shown at other addresses too and that were made
    /// read-only together with those (which are in it as well): what opens
    /// one opens them all. (A write's range can be huge, `fread`'s, so only
    /// these are looked up.)
    aliased: Blocks,
    /// Blocks opened by a write fault: `(opened_at, explicit_hot_rest, rapid_fault_streak)`.
    opened: std::collections::HashMap<
        usize,
        (std::time::Instant, std::time::Duration, u8),
        std::hash::BuildHasherDefault<PageHash>,
    >,
}

/// Ranges `(first, past_last)` temporarily left unguarded across shards:
/// `.0` = kernel writes ([`kernel_writing`]), `.1` = runtime unmappings
/// ([`title_memory_unmapping`]). Guarded by a lock-free `HAS_LEFT_ALONE` flag
/// so the 99.9% hot path in `guard_with_publishable` takes zero locks.
static LEFT_ALONE: RwLock<(Vec<(usize, usize)>, Vec<(usize, usize)>)> = RwLock::new((Vec::new(), Vec::new()));
static HAS_LEFT_ALONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[inline]
fn block_left_alone(block: usize) -> bool {
    if !HAS_LEFT_ALONE.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let la = LEFT_ALONE.read().unwrap_or_else(|e| e.into_inner());
    la.0.iter().chain(&la.1).any(|&(first, last)| (first..last).contains(&block))
}

impl Guards {
    const fn new() -> Guards {
        Guards {
            protected: Blocks::new(),
            pending_protect: Blocks::new(),
            pending_tokens: Vec::new(),
            pending_seq: 0,
            clean: Blocks::new(),
            absent: Blocks::new(),
            held: Blocks::new(),
            foreign: BTreeSet::new(),
            aliased: Blocks::new(),
            opened: std::collections::HashMap::with_hasher(std::hash::BuildHasherDefault::new()),
        }
    }

    #[inline]
    fn next_pending_token(&mut self) -> u64 {
        self.pending_seq = self.pending_seq.wrapping_add(1).max(1);
        self.pending_seq
    }

    #[inline]
    fn begin_pending(&mut self, block: usize, token: u64) {
        self.pending_protect.insert(block);
        self.pending_tokens.push((block, token));
        PENDING_PROTECT.set(block);
    }

    #[inline]
    fn begin_pending_stripe(&mut self, word: usize, mask: u64, token: u64) {
        if mask == 0 {
            return;
        }
        self.pending_protect.insert_word_mask(word, mask);
        PENDING_PROTECT.set_word_mask(word, mask);
        let word_base = word << STRIPE_SHIFT;
        self.pending_tokens.reserve(mask.count_ones() as usize);
        for bit in BitsOf(mask) {
            self.pending_tokens.push((word_base + bit, token));
        }
    }

    #[inline]
    fn take_pending(&mut self, block: usize, token: u64) -> bool {
        if let Some(pos) = self.pending_tokens.iter().position(|&(b, t)| b == block && t == token) {
            self.pending_tokens.swap_remove(pos);
            self.pending_protect.remove(block);
            PENDING_PROTECT.clear(block);
            true
        } else {
            false
        }
    }

    /// Takes all pending blocks for `(word, token)` in one O(N) pass and one
    /// word-mask clear on `pending_protect` + `PENDING_PROTECT`.
    #[inline]
    fn take_pending_stripe(&mut self, word: usize, token: u64) -> u64 {
        let mut taken = 0u64;
        let mut i = 0;
        while i < self.pending_tokens.len() {
            let (b, t) = self.pending_tokens[i];
            if t == token && (b >> STRIPE_SHIFT) == word {
                taken |= 1u64 << (b & 63);
                self.pending_tokens.swap_remove(i);
            } else {
                i += 1;
            }
        }
        if taken != 0 {
            self.pending_protect.remove_word_mask(word, taken);
            PENDING_PROTECT.clear_word_mask(word, taken);
        }
        taken
    }

    #[inline]
    fn cancel_pending(&mut self, block: usize) -> bool {
        if self.pending_protect.remove(block) {
            if let Some(pos) = self.pending_tokens.iter().position(|&(b, _)| b == block) {
                self.pending_tokens.swap_remove(pos);
            }
            PENDING_PROTECT.clear(block);
            true
        } else {
            false
        }
    }

    fn left_alone(&self, block: usize) -> bool {
        block_left_alone(block)
    }

    /// Whether `block` is left open (`rest` or `VICTORY_GUARD_HOT`).
    fn rests(&self, block: usize, rest: std::time::Duration) -> bool {
        self.opened.get(&block).is_some_and(|&(at, hot, _)| at.elapsed() < rest.max(hot))
    }

    /// Like [`rests`], also honoring scoped `VICTORY_GUARD_HOT_DIFF_MS` rest
    /// for blocks/aliases that faulted repeatedly (`streak >= 1`) when the
    /// caller has confirmed exclusive `can_diff_guarded()` ownership.
    fn rests_for_diff(&self, block: usize, rest: std::time::Duration) -> bool {
        let Some(&(at, hot, streak)) = self.opened.get(&block) else {
            return false;
        };
        let elapsed = at.elapsed();
        if elapsed < rest.max(hot) {
            return true;
        }
        streak >= 1 && hot_diff().is_some_and(|hd| elapsed < hd)
    }

    /// Records a temporary rest window on `block` (e.g. when `VirtualProtect`
    /// fails on an unmapped/foreign alias) so subsequent submissions skip
    /// repeated failing syscalls while still conservatively treating the
    /// parent block as dirty.
    fn rest_for(&mut self, block: usize, duration: std::time::Duration) {
        const MANY: usize = 1 << 11;
        if self.opened.len() >= MANY {
            let floor = std::time::Duration::from_millis(50);
            self.opened.retain(|_, (at, hot, _)| at.elapsed() < (*hot).max(floor));
            if self.opened.len() >= MANY {
                self.opened.clear();
            }
        }
        self.opened.insert(block, (std::time::Instant::now(), duration, 0));
    }

    /// A write fault opened `block`.
    fn opened(&mut self, block: usize) {
        let is_aliased = (crate::inplace::aliased_word(block >> STRIPE_SHIFT) & (1u64 << (block & 63))) != 0;
        let eff_hot = if is_aliased {
            match (hot(), hot_alias()) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        } else {
            hot()
        };
        self.opened_at(block, std::time::Instant::now(), eff_hot);
    }

    /// A write fault opened `block` at `at`; `hot`, as the faulting thread found [`hot`].
    fn opened_at(
        &mut self,
        block: usize,
        at: std::time::Instant,
        hot: Option<std::time::Duration>,
    ) {
        const MANY: usize = 1 << 11;
        if self.opened.len() >= MANY {
            let floor = std::time::Duration::from_millis(50);
            self.opened.retain(|_, (at, hot, _)| at.elapsed() < (*hot).max(floor));
            if self.opened.len() >= MANY {
                self.opened.clear();
            }
        }
        put_count(block).store(0, std::sync::atomic::Ordering::Relaxed);
        let prev = self.opened.get(&block).copied();
        let rest_now = rest();
        // Opened again within that time after its last rest: it rests that
        // long now.
        let explicit_hot = hot
            .filter(|&keep| {
                prev.is_some_and(|(before, rested, _)| {
                    at.saturating_duration_since(before) < rested.max(rest_now) + keep
                })
            })
            .unwrap_or_default();
        // Track rapid repeat faults (hysteresis >= 2 faults) so scoped
        // `VICTORY_GUARD_HOT_DIFF_MS` rests only genuinely hot per-frame blocks
        // while one-off writes still re-protect immediately.
        let repeat_window = hot_diff().unwrap_or(std::time::Duration::from_millis(50));
        let rapid = prev.is_some_and(|(before, rested, _)| {
            at.saturating_duration_since(before) < rested.max(rest_now).max(repeat_window) + repeat_window
        });
        let streak = if rapid {
            prev.map_or(1, |(_, _, s)| s.saturating_add(1))
        } else {
            0
        };
        self.opened.insert(block, (at, explicit_hot, streak));
    }

    /// `block`'s page is guarded together with its other views ([`ALIASED`]
    /// first).
    fn alias(&mut self, block: usize) {
        if !self.aliased.contains(block) {
            ALIASED.set(block);
            self.aliased.insert(block);
        }
    }

    fn unalias(&mut self, block: usize) {
        if self.aliased.remove(block) {
            ALIASED.clear(block);
        }
    }
}

static GUARDS: [Mutex<Guards>; GUARD_SHARDS] = [const { Mutex::new(Guards::new()) }; GUARD_SHARDS];

/// A page's number, spread.
#[derive(Default)]
struct PageHash(u64);

impl std::hash::Hasher for PageHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(26).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

/// What shaders wrote is about to go into title memory at `[at, at + len)`.
pub(crate) fn landing(at: usize, len: usize) {
    writing(at, len);
}

/// Like [`landing`], opening any guarded blocks in `[at, at + len)` without
/// queuing a texture-remap invalidation yet so batched callers (`crate::land`)
/// can flush all spans under a single `REMAPPED` lock via
/// [`crate::descriptor::host::remapped_ranges`].
/// `VICTORY_COLD_WW_GUARD` (default ON via `toggled!`): promotes persistently
/// clean `MEM_WRITE_WATCH` 64 KiB blocks (`COLD_STREAK = 64` consecutive clean
/// askings) to `PAGE_READONLY` under a dedicated bitmap (`COLD_WW_PROTECTED`)
/// and sharded locks (`COLD_WW_LOCK`), so `ask_once` / `ensure_asked` skip
/// walking dead-cold megabytes (`99.66%` clean in `PID 30636` `ask_walk_prof`).
///
/// Race-free promotion order:
/// 1. `VirtualQuery` ensures the entire sub-run is `MEM_COMMIT && PAGE_READWRITE`.
/// 2. Acquire `GUARD_VP_GATE.read()` + ascending `COLD_WW_LOCK` shards.
/// 3. Set `COLD_WW_PROTECTED` + `SeqCst` fence + re-verify cooldown/ineligibility.
/// 4. `VirtualProtect(..., PAGE_READONLY)` (abort & restore if `old != PAGE_READWRITE`).
/// 5. Immediately drain pre-RO dirty pages via `kernel_written_into` under
///    `KERNEL_WATCH_LOCK` into `scratch.written` before releasing locks.
pub(crate) fn cold_ww_guard_on() -> bool {
    crate::toggled!("VICTORY_COLD_WW_GUARD")
}

/// Dedicated 64 KiB block bitmap for cold `MEM_WRITE_WATCH` blocks currently
/// protected `PAGE_READONLY`. NEVER shares state with `PROTECTED`/`VIEW_BLOCKS`/`GUARDS`.
static COLD_WW_PROTECTED: Bits = Bits::new();
/// Per-shard mutexes (256 shards, 4 MiB stripes) serialising promotion,
/// VEH reopen, and explicit open of cold write-watch blocks.
static COLD_WW_LOCK: [Mutex<()>; GUARD_SHARDS] = [const { Mutex::new(()) }; GUARD_SHARDS];
/// Collision-free 2-level sparse per-block metadata (`256 KiB` per 4 GiB VA
/// chunk, lazily allocated only for watched chunks, never freed) matching
/// [`Bits`]. Replaces the fixed `16 GiB`-wrapped `COLD_WW_STREAK`/`COOLDOWN`
/// arrays whose slots aliased active `MEM_MAPPED` view heaps against `wcdemand`.
///
/// Each `AtomicU32` packs:
/// - `bits 0..23`: `until_frame` (`0` = no cooldown, wrap-safe via half-range compare)
/// - `bits 23..25`: backoff `tier` (`0..=3`)
/// - `bits 25..32`: consecutive-clean `streak` (`0..=127`, `>= COLD_STREAK = 120`)
type ColdWwPiece = [std::sync::atomic::AtomicU32; Bits::PIECE_BLOCKS];

struct ColdWwMeta([std::sync::atomic::AtomicPtr<ColdWwPiece>; Bits::PIECES]);

impl ColdWwMeta {
    const fn new() -> Self {
        Self([const { std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()) }; Bits::PIECES])
    }

    /// Allocation-free, lock-free slot lookup (`Acquire` load only). Safe to
    /// call from VEH (`handle_cold_ww_fault`) and on unwatched/unmapped ranges.
    #[inline]
    fn slot_existing(&self, block: usize) -> Option<&std::sync::atomic::AtomicU32> {
        let piece_ptr = self
            .0
            .get(block / Bits::PIECE_BLOCKS)?
            .load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: null, or a heap-allocated `ColdWwPiece` installed by `slot_or_alloc` and never freed.
        let piece = unsafe { piece_ptr.as_ref() }?;
        Some(&piece[block % Bits::PIECE_BLOCKS])
    }

    /// Returns the slot for `block`, lazily allocating its 256 KiB `ColdWwPiece`
    /// on the heap (zero stack usage) if this 4 GiB VA chunk has not been touched.
    #[inline]
    fn slot_or_alloc(&self, block: usize) -> Option<&std::sync::atomic::AtomicU32> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let place = self.0.get(block / Bits::PIECE_BLOCKS)?;
        let mut piece_ptr = place.load(Acquire);
        if piece_ptr.is_null() {
            let layout = std::alloc::Layout::new::<ColdWwPiece>();
            // SAFETY: `ColdWwPiece` is `[AtomicU32; 65536]` with non-zero layout;
            // all-zero bytes is a valid zero-initialized array of `AtomicU32`.
            let raw = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<ColdWwPiece>();
            if raw.is_null() {
                return None;
            }
            match place.compare_exchange(std::ptr::null_mut(), raw, AcqRel, Acquire) {
                Ok(_) => piece_ptr = raw,
                Err(existing) => {
                    // SAFETY: `raw` was just allocated with `layout` and never published.
                    unsafe { std::alloc::dealloc(raw.cast(), layout) };
                    piece_ptr = existing;
                }
            }
        }
        // SAFETY: `piece_ptr` is non-null and points to a live `ColdWwPiece` that is never freed.
        let piece = unsafe { piece_ptr.as_ref() }?;
        Some(&piece[block % Bits::PIECE_BLOCKS])
    }
}

pub(crate) const COLD_STREAK: u8 = 120;
const COLD_STREAK_RESERVE: u8 = 32; // fast 0-VP promotion for uncommitted wcdemand MEM_RESERVE runs
const COLD_PROMOTE_PER_ASK_BLOCKS: usize = 64; // 4 MiB max VirtualProtect per ask_once
const COLD_PROMOTE_PER_FRAME_BLOCKS: usize = 256; // 16 MiB max VirtualProtect per frame
const COLD_PROMOTE_CHUNK_BLOCKS: usize = 64; // 4 MiB max per chunk (<= 2 shards)
const COLD_WC_RESERVE_MIN_BLOCKS: usize = 4; // >= 256 KiB contiguous MEM_RESERVE (catches < 1 MiB wcdemand holes)
const COLD_COOLDOWN_EXPLICIT: u32 = 30; // flat non-escalating ~1s cooldown for explicit opens / wcdemand alloc-free
const COLD_COOLDOWN_FIRST: u32 = 180;
const COLD_COOLDOWN_REPEAT: u32 = 600;
const COLD_COOLDOWN_FRAME_MASK: u32 = (1 << 23) - 1;
const COLD_COOLDOWN_HALF_RANGE: u32 = 1 << 22;
const COLD_COOLDOWN_TIER_SHIFT: u32 = 23;
const COLD_COOLDOWN_TIER_MASK: u32 = 0b11;
const COLD_COOLDOWN_STREAK_SHIFT: u32 = 25;
const COLD_COOLDOWN_STREAK_MASK: u32 = 0x7F << COLD_COOLDOWN_STREAK_SHIFT;

static COLD_WW_META: ColdWwMeta = ColdWwMeta::new();
/// Per-frame promotion budget packed as `(cur_frame << 16) | blocks_promoted`.
static COLD_WW_FRAME_BUDGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
fn cold_ww_frame_remaining(cur_frame: u32) -> usize {
    let packed = COLD_WW_FRAME_BUDGET.load(std::sync::atomic::Ordering::Relaxed);
    if (packed >> 16) as u32 == cur_frame {
        COLD_PROMOTE_PER_FRAME_BLOCKS.saturating_sub((packed & 0xFFFF) as usize)
    } else {
        COLD_PROMOTE_PER_FRAME_BLOCKS
    }
}

#[inline]
fn cold_ww_frame_consume(cur_frame: u32, blocks: usize) {
    let frame_hi = (cur_frame as u64) << 16;
    let _ = COLD_WW_FRAME_BUDGET.fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |packed| {
            let used = if (packed >> 16) as u32 == cur_frame {
                ((packed & 0xFFFF) as usize).saturating_add(blocks).min(0xFFFF)
            } else {
                blocks.min(0xFFFF)
            };
            Some(frame_hi | (used as u64))
        },
    );
}

static COLD_WW_LIVE_BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COLD_WW_SKIP_BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COLD_WW_PROMOTE_BLOCKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COLD_WW_FAULTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `VICTORY_PROF_REFRESH=1` reject buckets inside `promote_cold_ww`:
/// `[0: res_small, 1: partial_4k, 2: non_rw, 3: left_alone, 4: cooldown, 5: vp_fail]`.
static COLD_WW_REJECTS: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];

#[inline]
fn note_cold_ww_reject(bucket: usize, blocks: usize) {
    if prof_refresh() {
        COLD_WW_REJECTS[bucket].fetch_add(blocks as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

#[inline]
fn cold_ww_cur_frame() -> u32 {
    (crate::frames_begun() as u32) & COLD_COOLDOWN_FRAME_MASK
}

#[inline]
fn cold_ww_until_for(cur_frame: u32, delta: u32) -> u32 {
    let raw = cur_frame.wrapping_add(delta) & COLD_COOLDOWN_FRAME_MASK;
    if raw == 0 { 1 } else { raw }
}

#[inline]
fn cold_ww_until_active(until: u32, cur_frame: u32) -> bool {
    let cur = cur_frame & COLD_COOLDOWN_FRAME_MASK;
    until != 0 && until != cur && (until.wrapping_sub(cur) & COLD_COOLDOWN_FRAME_MASK) < COLD_COOLDOWN_HALF_RANGE
}

#[inline]
fn cold_ww_in_cooldown(block: usize, cur_frame: u32) -> bool {
    let Some(slot) = COLD_WW_META.slot_existing(block) else {
        return false;
    };
    let packed = slot.load(std::sync::atomic::Ordering::Acquire);
    cold_ww_until_active(packed & COLD_COOLDOWN_FRAME_MASK, cur_frame)
}

#[inline]
fn cold_ww_clear_streak(block: usize) {
    let Some(slot) = COLD_WW_META.slot_existing(block) else {
        return;
    };
    let cur = slot.load(std::sync::atomic::Ordering::Relaxed);
    if (cur & COLD_COOLDOWN_STREAK_MASK) == 0 {
        return;
    }
    let _ = slot.fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |prev| Some(prev & !COLD_COOLDOWN_STREAK_MASK),
    );
}

#[inline]
fn cold_ww_bump_streak(block: usize, cur_frame: u32) -> Option<u8> {
    let slot = COLD_WW_META.slot_or_alloc(block)?;
    let mut bumped = None;
    let _ = slot.fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Acquire,
        |prev| {
            if cold_ww_until_active(prev & COLD_COOLDOWN_FRAME_MASK, cur_frame) {
                bumped = None;
                return Some(prev & !COLD_COOLDOWN_STREAK_MASK);
            }
            let prev_streak = (prev >> COLD_COOLDOWN_STREAK_SHIFT) as u8;
            let next = prev_streak.saturating_add(1).min(COLD_STREAK);
            bumped = Some(next);
            Some((prev & !COLD_COOLDOWN_STREAK_MASK) | (u32::from(next) << COLD_COOLDOWN_STREAK_SHIFT))
        },
    );
    bumped
}

#[cfg(test)]
fn cold_ww_set_streak_for_test(block: usize, streak: u8) {
    if let Some(slot) = COLD_WW_META.slot_or_alloc(block) {
        let clamped = streak.min(COLD_STREAK);
        let _ = slot.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |prev| Some((prev & !COLD_COOLDOWN_STREAK_MASK) | (u32::from(clamped) << COLD_COOLDOWN_STREAK_SHIFT)),
        );
    }
}

/// Flat non-escalating cooldown for explicit opens (`wcdemand::allocated`/`freeing`,
/// `open_landing`, `writing`, `kernel_writing`): prevents reused `wcdemand` VAs from
/// escalating `backoff_tier` to 600 frames (~17s) while keeping the `SeqCst` Dekker
/// handshake 100% intact.
#[inline]
fn cold_ww_stamp_explicit_cooldown(block: usize, cur_frame: u32) {
    let Some(slot) = COLD_WW_META.slot_or_alloc(block) else {
        return;
    };
    let until = cold_ww_until_for(cur_frame, COLD_COOLDOWN_EXPLICIT);
    slot.store(until, std::sync::atomic::Ordering::Release);
}

#[inline]
fn cold_ww_stamp_cooldown_slot(slot: &std::sync::atomic::AtomicU32, cur_frame: u32) {
    let _ = slot.fetch_update(
        std::sync::atomic::Ordering::Release,
        std::sync::atomic::Ordering::Acquire,
        |prev| {
            let prev_tier = (prev >> COLD_COOLDOWN_TIER_SHIFT) & COLD_COOLDOWN_TIER_MASK;
            let delta = if prev_tier == 0 { COLD_COOLDOWN_FIRST } else { COLD_COOLDOWN_REPEAT };
            let next_tier = (prev_tier + 1).min(3);
            let until = cold_ww_until_for(cur_frame, delta);
            Some((next_tier << COLD_COOLDOWN_TIER_SHIFT) | until)
        },
    );
}

#[inline]
fn cold_ww_stamp_cooldown(block: usize, cur_frame: u32) {
    if let Some(slot) = COLD_WW_META.slot_or_alloc(block) {
        cold_ww_stamp_cooldown_slot(slot, cur_frame);
    }
}

/// Strictly allocation-free cooldown stamp for VEH (`handle_cold_ww_fault`):
/// any `COLD_WW_PROTECTED` block already had its piece allocated during
/// `promote_cold_ww`, so `slot_existing` never touches the heap allocator.
#[inline]
fn cold_ww_stamp_cooldown_veh(block: usize, cur_frame: u32) {
    if let Some(slot) = COLD_WW_META.slot_existing(block) {
        cold_ww_stamp_cooldown_slot(slot, cur_frame);
    }
}

#[inline]
fn cold_ww_reset_streak_and_cooldown(block: usize) {
    if let Some(slot) = COLD_WW_META.slot_existing(block) {
        slot.store(0, std::sync::atomic::Ordering::Release);
    }
}

#[inline]
fn range_left_alone(first: usize, last: usize) -> bool {
    if !HAS_LEFT_ALONE.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let la = LEFT_ALONE.read().unwrap_or_else(|e| e.into_inner());
    la.0.iter().chain(&la.1).any(|&(a, b)| a < last && first < b)
}

/// Splits `[first, last)` into maximal cold (`COLD_WW_PROTECTED`) sub-runs pushed
/// to `cold_out` and non-cold sub-runs pushed to `hot_out`. Returns the number of
/// cold 64 KiB blocks skipped.
fn split_cold_ww_range(
    first: usize,
    last: usize,
    cold_out: &mut Vec<(usize, usize)>,
    hot_out: &mut Vec<(usize, usize)>,
) -> usize {
    let mut skipped = 0usize;
    let mut cur = first;
    while cur < last {
        let is_cold = COLD_WW_PROTECTED.has_acquire(cur);
        let run_start = cur;
        cur += 1;
        while cur < last && COLD_WW_PROTECTED.has_acquire(cur) == is_cold {
            cur += 1;
        }
        if is_cold {
            cold_out.push((run_start, cur));
            skipped += cur - run_start;
        } else {
            hot_out.push((run_start, cur));
        }
    }
    skipped
}

/// Reopens `[first_block, last_block)` to `PAGE_READWRITE`, falling back to
/// per-4 KiB-page `VirtualProtect` if a concurrent `wcdemand` 4 KiB decommit
/// left holes inside a 64 KiB block. Returns whether `probe_4k_page` (if given)
/// was committed and reopened to `PAGE_READWRITE`.
fn reopen_cold_ww_vp(first_block: usize, last_block: usize, probe_4k_page: Option<usize>) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualProtect, VirtualQuery,
    };
    let mut old = 0u32;
    let base = first_block * BLOCK;
    let len = (last_block - first_block) * BLOCK;
    // SAFETY: valid committed range inside a previously `PAGE_READONLY`-promoted
    // write-watch reservation; failure falls back cleanly to 4 KiB pages.
    if unsafe { VirtualProtect(base as *const _, len, PAGE_READWRITE, &mut old) } != 0 {
        return true;
    }
    // Fast skip when the entire range is a promoted whole-64 KiB `MEM_RESERVE` hole.
    // SAFETY: plain out struct filled by `VirtualQuery`.
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: querying our own write-watch reservation.
    if unsafe { VirtualQuery(base as *const _, &mut mbi, size_of_val(&mbi)) } != 0
        && mbi.State == MEM_RESERVE
        && (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize) >= base + len
    {
        return false;
    }
    let mut probe_ok = false;
    let mut page = base;
    let end = base + len;
    while page < end {
        let mut sub_old = 0u32;
        // SAFETY: per-4 KiB-page fallback when `wcdemand` decommitted part of a 64 KiB block.
        let ok = unsafe { VirtualProtect(page as *const _, KERNEL_PAGE, PAGE_READWRITE, &mut sub_old) } != 0;
        if probe_4k_page == Some(page) {
            probe_ok = ok;
        }
        page += KERNEL_PAGE;
    }
    probe_ok
}

/// VEH write-fault handler for `COLD_WW_PROTECTED` blocks.
///
/// Called on `what == WRITE (1)` at the TOP of BOTH `wcdemand::fault` AND
/// `watch::on_write` (before `wcdemand::fault`), making VEH registration order
/// irrelevant. Never allocates on the heap and never takes `GUARD_VP_GATE` or
/// `GUARDS` locks. Returns `true` if the faulting 4 KiB page is now writable
/// (`EXCEPTION_CONTINUE_EXECUTION`), or `false` if it was uncommitted (so
/// `wcdemand::fault` commits the 4 KiB page cleanly).
pub(crate) fn handle_cold_ww_fault(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };
    let block = at / BLOCK;
    if !COLD_WW_PROTECTED.has_acquire(block) {
        return false;
    }
    let shard = guard_shard(block);
    let _g = COLD_WW_LOCK[shard].lock().unwrap_or_else(|e| e.into_inner());
    let fault_page = at & !(KERNEL_PAGE - 1);
    if !COLD_WW_PROTECTED.has_acquire(block) {
        // Another thread just reopened this block while we were entering VEH.
        // Confirm the faulting 4 KiB page is now committed + writable; if it was
        // uncommitted, return `false` so `wcdemand::fault` commits it.
        // SAFETY: plain out struct filled by `VirtualQuery`.
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: querying the faulting address inside our process.
        let n = unsafe { VirtualQuery(fault_page as *const _, &mut mbi, size_of_val(&mbi)) };
        return n != 0 && mbi.State == MEM_COMMIT && (mbi.Protect & PAGE_READWRITE) != 0;
    }
    let cur_frame = cold_ww_cur_frame();
    let page_committed = reopen_cold_ww_vp(block, block + 1, Some(fault_page));
    COLD_WW_PROTECTED.clear(block);
    COLD_WW_LIVE_BLOCKS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    cold_ww_stamp_cooldown_veh(block, cur_frame);
    COLD_WW_FAULTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    page_committed
}

/// Explicitly reopens any `COLD_WW_PROTECTED` blocks in `[first_block, last_block)`
/// back to `PAGE_READWRITE` before kernel/relay writes or `wcdemand` commit/decommit.
/// Uses a Dekker `SeqCst` handshake with `promote_cold_ww` when `set_cooldown` is
/// true so a concurrent promotion can never protect a block being allocated/freed.
pub(crate) fn open_cold_ww_range(first_block: usize, last_block: usize, set_cooldown: bool) {
    if first_block >= last_block {
        return;
    }
    // Dekker-sound fast-skip: `promote_cold_ww` only promotes blocks where
    // `WATCHED_BLOCKS == 1` and sets `COLD_WW_PROTECTED` before its `SeqCst`
    // fence. Ranges with neither bit set (e.g. `MEM_MAPPED` view heaps) exit
    // in two bitmap probes with zero metadata writes and zero `SeqCst` fence.
    if !WATCHED_BLOCKS.any(first_block, last_block) && !COLD_WW_PROTECTED.any(first_block, last_block) {
        return;
    }
    let cur_frame = if set_cooldown { cold_ww_cur_frame() } else { 0 };
    if set_cooldown && cold_ww_guard_on() {
        let clamped_last = last_block.min(Bits::MAX_BLOCKS);
        let mut b = first_block;
        while b < clamped_last {
            let word = b / 64;
            let until = ((word + 1) * 64).min(clamped_last);
            let lo_bit = b % 64;
            let mask = (u64::MAX >> (64 - (until - b))) << lo_bit;
            let mut bits = (WATCHED_BLOCKS.word(word) | COLD_WW_PROTECTED.word(word)) & mask;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                cold_ww_stamp_explicit_cooldown(word * 64 + tz, cur_frame);
                bits &= bits - 1;
            }
            b = until;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }
    if !COLD_WW_PROTECTED.any(first_block, last_block) {
        return;
    }
    let mut cur = first_block;
    while cur < last_block {
        let stripe_end = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last_block);
        if COLD_WW_PROTECTED.any(cur, stripe_end) {
            let shard = guard_shard(cur);
            let _g = COLD_WW_LOCK[shard].lock().unwrap_or_else(|e| e.into_inner());
            let mut b = cur;
            while b < stripe_end {
                if !COLD_WW_PROTECTED.has_acquire(b) {
                    b += 1;
                    continue;
                }
                let run_lo = b;
                b += 1;
                while b < stripe_end && COLD_WW_PROTECTED.has_acquire(b) {
                    b += 1;
                }
                let _ = reopen_cold_ww_vp(run_lo, b, None);
                COLD_WW_PROTECTED.clear_all(run_lo, b);
                COLD_WW_LIVE_BLOCKS.fetch_sub((b - run_lo) as u64, std::sync::atomic::Ordering::Relaxed);
                for x in run_lo..b {
                    if set_cooldown {
                        cold_ww_stamp_explicit_cooldown(x, cur_frame);
                    } else {
                        cold_ww_reset_streak_and_cooldown(x);
                    }
                }
            }
        }
        cur = stripe_end;
    }
}

/// Clears `COLD_WW_PROTECTED` bits and streak/cooldown state for a range that is
/// being unmapped or released (without `VirtualProtect` when `reopen_vp == false`).
fn forget_cold_ww_range(first_block: usize, last_block: usize, reopen_vp: bool) {
    if first_block >= last_block {
        return;
    }
    if reopen_vp {
        open_cold_ww_range(first_block, last_block, false);
        return;
    }
    if !COLD_WW_PROTECTED.any(first_block, last_block) {
        if last_block - first_block <= 512 {
            for b in first_block..last_block {
                cold_ww_reset_streak_and_cooldown(b);
            }
        }
        return;
    }
    let mut cur = first_block;
    while cur < last_block {
        let stripe_end = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last_block);
        if COLD_WW_PROTECTED.any(cur, stripe_end) {
            let shard = guard_shard(cur);
            let _g = COLD_WW_LOCK[shard].lock().unwrap_or_else(|e| e.into_inner());
            let mut cleared = 0u64;
            for b in cur..stripe_end {
                if COLD_WW_PROTECTED.has_acquire(b) {
                    COLD_WW_PROTECTED.clear(b);
                    cleared += 1;
                }
                cold_ww_reset_streak_and_cooldown(b);
            }
            if cleared > 0 {
                COLD_WW_LIVE_BLOCKS.fetch_sub(cleared, std::sync::atomic::Ordering::Relaxed);
            }
        }
        cur = stripe_end;
    }
}

/// Updates clean streaks for queried `runs` and promotes up to
/// `COLD_PROMOTE_BUDGET_BLOCKS` (16 MiB) of persistently clean `MEM_WRITE_WATCH`
/// blocks to `PAGE_READONLY` with an immediate post-VP `GetWriteWatch(RESET)`
/// drain into `written`. Must be called inside `ask_once` while `_held: Askings`
/// is still held and before `note_global_page` / `advance_journal_committed`.
fn promote_cold_ww(runs: &[(usize, usize, usize, usize)], written: &mut Vec<(usize, u16)>) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualProtect, VirtualQuery,
    };
    let cur_frame = cold_ww_cur_frame();

    // Collect sorted written 64 KiB page indices and reset their streaks immediately.
    let mut dirty_pages: Vec<usize> = written.iter().map(|&(p, _)| p).collect();
    dirty_pages.sort_unstable();
    dirty_pages.dedup();
    for &p in &dirty_pages {
        cold_ww_clear_streak(p);
    }

    // W4-B1: Self-heal any `WATCHED_REGIONS` entry evicted by a partial
    // `MEM_COMMIT`/`MEM_DECOMMIT` (`forget_watched_regions`) while surviving
    // blocks in the same multi-GB `MEM_WRITE_WATCH` reservation keep
    // `WATCHED_BLOCKS == 1`. Lock order: neither `GUARD_VP_GATE` nor
    // `COLD_WW_LOCK` is held here (identical to `kernel_written_into`).
    let mut missing_regions: Vec<(usize, usize)> = Vec::new();
    {
        let regions = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
        for &(.., run_first, run_last) in runs {
            if run_first < run_last
                && WATCHED_BLOCKS.has_acquire(run_first)
                && watched_region_of(&regions, run_first).is_none()
            {
                missing_regions.push((run_first, run_last));
            }
        }
    }
    for (rf, rl) in missing_regions {
        note_watched_region(rf, rl);
    }

    // Pass 1: update streaks on queried blocks inside confirmed `WATCHED_REGIONS`.
    // - `candidates`: committed `PAGE_READWRITE` promotion candidates (`next >= COLD_STREAK`),
    //   strictly capped at `min(4 MiB/ask, remaining 16 MiB/frame)` to avoid VP/TLB churn.
    // - `reserve_candidates`: one-shot probe at `next == COLD_STREAK_RESERVE` inside `wcdemand`,
    //   exempt from the VP budget so whole `>= 1 MiB` uncommitted `MEM_RESERVE` runs promote
    //   immediately with zero `VirtualProtect` syscalls even after `skip_intro=true`.
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    let mut reserve_candidates: Vec<(usize, usize)> = Vec::new();
    let mut budget_left = COLD_PROMOTE_PER_ASK_BLOCKS.min(cold_ww_frame_remaining(cur_frame));
    {
        let regions = WATCHED_REGIONS.read().unwrap_or_else(|e| e.into_inner());
        if regions.is_empty() {
            return;
        }
        for &(.., run_first, run_last) in runs {
            if run_first >= run_last {
                continue;
            }
            let Some(reg) = watched_region_of(&regions, run_first) else {
                continue;
            };
            let hi = run_last.min(reg.1);
            let run_in_wc = crate::wcdemand::is_wc_range(run_first * BLOCK, hi * BLOCK);
            let mut di = dirty_pages.partition_point(|&p| p < run_first);
            let mut b = run_first;
            while b < hi {
                if di < dirty_pages.len() && dirty_pages[di] == b {
                    di += 1;
                    b += 1;
                    continue;
                }
                if !WATCHED_BLOCKS.has_acquire(b)
                    || COLD_WW_PROTECTED.has_acquire(b)
                    || PROTECTED.has_acquire(b)
                    || VIEW_BLOCKS.has_acquire(b)
                    || GPU_RESIDENT_BITS.has_acquire(b)
                    || cold_ww_in_cooldown(b, cur_frame)
                {
                    cold_ww_clear_streak(b);
                    b += 1;
                    continue;
                }
                let Some(next) = cold_ww_bump_streak(b, cur_frame) else {
                    b += 1;
                    continue;
                };
                if run_in_wc && next == COLD_STREAK_RESERVE {
                    if let Some(last_rc) = reserve_candidates.last_mut()
                        && last_rc.1 == b
                        && last_rc.1 - last_rc.0 < COLD_PROMOTE_CHUNK_BLOCKS
                    {
                        last_rc.1 = b + 1;
                    } else {
                        reserve_candidates.push((b, b + 1));
                    }
                } else if next >= COLD_STREAK && budget_left > 0 {
                    if let Some(last_cand) = candidates.last_mut()
                        && last_cand.1 == b
                        && last_cand.1 - last_cand.0 < COLD_PROMOTE_CHUNK_BLOCKS
                    {
                        last_cand.1 = b + 1;
                    } else {
                        candidates.push((b, b + 1));
                    }
                    budget_left -= 1;
                }
                b += 1;
            }
        }
    }

    if candidates.is_empty() && reserve_candidates.is_empty() {
        return;
    }
    install();

    // Pass 1.5: fast 0-VP promotion for `>= 256 KiB` uncommitted `wcdemand` `MEM_RESERVE` runs.
    // Committed `MEM_COMMIT` blocks (and mixed 4 KiB committed/reserved blocks) encountered here
    // are left untouched so their streak continues naturally from `COLD_STREAK_RESERVE` ->
    // `COLD_STREAK` with zero extra `VirtualQuery`.
    for (mut c_lo, c_hi) in reserve_candidates {
        while c_lo < c_hi {
            // SAFETY: plain out struct filled by `VirtualQuery`.
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: querying a block inside a confirmed `wcdemand` reservation.
            let n = unsafe { VirtualQuery((c_lo * BLOCK) as *const _, &mut mbi, size_of_val(&mbi)) };
            if n == 0 {
                break;
            }
            let reg_end_addr = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
            if mbi.State != MEM_RESERVE {
                c_lo = reg_end_addr.div_ceil(BLOCK).max(c_lo + 1).min(c_hi);
                continue;
            }
            let sub_hi = c_hi.min(reg_end_addr / BLOCK);
            if sub_hi <= c_lo {
                // Mixed 4 KiB `MEM_RESERVE`/`MEM_COMMIT` block inside `wcdemand`: do NOT
                // stamp cooldown here so Pass 2's partial-4 KiB promoter handles it once
                // its streak reaches `COLD_STREAK`.
                c_lo += 1;
                continue;
            }
            if sub_hi - c_lo < COLD_WC_RESERVE_MIN_BLOCKS
                || !crate::wcdemand::is_wc_range(c_lo * BLOCK, sub_hi * BLOCK)
            {
                note_cold_ww_reject(0, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }
            if range_left_alone(c_lo, sub_hi) {
                note_cold_ww_reject(3, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }
            let _vp_gate = GUARD_VP_GATE.read().unwrap_or_else(|e| e.into_inner());
            let s0 = guard_shard(c_lo);
            let s1 = guard_shard(sub_hi - 1);
            let (_g0, _g1) = if s0 == s1 {
                (COLD_WW_LOCK[s0].lock().unwrap_or_else(|e| e.into_inner()), None)
            } else if s0 < s1 {
                let g0 = COLD_WW_LOCK[s0].lock().unwrap_or_else(|e| e.into_inner());
                let g1 = COLD_WW_LOCK[s1].lock().unwrap_or_else(|e| e.into_inner());
                (g0, Some(g1))
            } else {
                let g1 = COLD_WW_LOCK[s1].lock().unwrap_or_else(|e| e.into_inner());
                let g0 = COLD_WW_LOCK[s0].lock().unwrap_or_else(|e| e.into_inner());
                (g0, Some(g1))
            };
            let mut eligible = !range_left_alone(c_lo, sub_hi)
                && !PROTECTED.any(c_lo, sub_hi)
                && !VIEW_BLOCKS.any(c_lo, sub_hi)
                && !GPU_RESIDENT_BITS.any(c_lo, sub_hi)
                && !COLD_WW_PROTECTED.any(c_lo, sub_hi);
            if eligible {
                COLD_WW_PROTECTED.set_range(c_lo, sub_hi);
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                for b in c_lo..sub_hi {
                    if cold_ww_in_cooldown(b, cur_frame) {
                        eligible = false;
                        break;
                    }
                }
                if !eligible {
                    COLD_WW_PROTECTED.clear_all(c_lo, sub_hi);
                }
            }
            if !eligible {
                note_cold_ww_reject(4, sub_hi - c_lo);
                c_lo = sub_hi;
                continue;
            }
            // SAFETY: plain out struct filled by `VirtualQuery`.
            let mut mbi2: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: post-set `VirtualQuery` re-check under `COLD_WW_LOCK`.
            let still_reserve = unsafe { VirtualQuery((c_lo * BLOCK) as *const _, &mut mbi2, size_of_val(&mbi2)) } != 0
                && mbi2.State == MEM_RESERVE
                && (mbi2.BaseAddress as usize).saturating_add(mbi2.RegionSize) >= sub_hi * BLOCK;
            if !still_reserve {
                COLD_WW_PROTECTED.clear_all(c_lo, sub_hi);
                note_cold_ww_reject(4, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
            } else {
                let count = (sub_hi - c_lo) as u64;
                COLD_WW_LIVE_BLOCKS.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                COLD_WW_PROMOTE_BLOCKS.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
            }
            c_lo = sub_hi;
        }
    }

    // Pass 2: promote each candidate chunk (`<= 4 MiB`, `<= 2` shards) with
    // `VirtualQuery` commit/RW check -> `COLD_WW_LOCK` -> `VirtualProtect(RO)`
    // -> immediate `GetWriteWatch(RESET)` drain into `written`.
    for (mut c_lo, c_hi) in candidates {
        while c_lo < c_hi {
            // SAFETY: plain out struct filled by `VirtualQuery`.
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: querying a block inside a confirmed `WATCHED_REGIONS` reservation.
            let n = unsafe { VirtualQuery((c_lo * BLOCK) as *const _, &mut mbi, size_of_val(&mbi)) };
            if n == 0 {
                break;
            }
            let reg_end_addr = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
            let is_wc_reserve = mbi.State == MEM_RESERVE;
            if !is_wc_reserve && (mbi.State != MEM_COMMIT || mbi.Protect != PAGE_READWRITE) {
                let next_block = reg_end_addr.div_ceil(BLOCK).max(c_lo + 1).min(c_hi);
                note_cold_ww_reject(2, next_block - c_lo);
                for b in c_lo..next_block {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = next_block;
                continue;
            }
            let sub_hi = c_hi.min(reg_end_addr / BLOCK);
            if sub_hi <= c_lo {
                // Mixed 4 KiB committed/reserved 64 KiB block: inside `wcdemand`,
                // walk its 4 KiB sub-regions and protect only committed `PAGE_READWRITE`
                // sub-pages so 4 KiB `wcdemand` holes no longer trap cold spans in
                // permanent `GetWriteWatch` walks.
                if crate::wcdemand::is_wc_range(c_lo * BLOCK, (c_lo + 1) * BLOCK) {
                    let _ = promote_cold_ww_partial_block(c_lo, cur_frame, written);
                } else {
                    note_cold_ww_reject(1, 1);
                    cold_ww_stamp_cooldown(c_lo, cur_frame);
                }
                c_lo += 1;
                continue;
            }
            if is_wc_reserve
                && (sub_hi - c_lo < COLD_WC_RESERVE_MIN_BLOCKS
                    || !crate::wcdemand::is_wc_range(c_lo * BLOCK, sub_hi * BLOCK))
            {
                note_cold_ww_reject(0, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }
            if range_left_alone(c_lo, sub_hi) {
                note_cold_ww_reject(3, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }
            let _vp_gate = GUARD_VP_GATE.read().unwrap_or_else(|e| e.into_inner());
            let s0 = guard_shard(c_lo);
            let s1 = guard_shard(sub_hi - 1);
            let (_g0, _g1) = if s0 == s1 {
                (COLD_WW_LOCK[s0].lock().unwrap_or_else(|e| e.into_inner()), None)
            } else if s0 < s1 {
                let g0 = COLD_WW_LOCK[s0].lock().unwrap_or_else(|e| e.into_inner());
                let g1 = COLD_WW_LOCK[s1].lock().unwrap_or_else(|e| e.into_inner());
                (g0, Some(g1))
            } else {
                let g1 = COLD_WW_LOCK[s1].lock().unwrap_or_else(|e| e.into_inner());
                let g0 = COLD_WW_LOCK[s0].lock().unwrap_or_else(|e| e.into_inner());
                (g0, Some(g1))
            };

            let mut eligible = !range_left_alone(c_lo, sub_hi)
                && !PROTECTED.any(c_lo, sub_hi)
                && !VIEW_BLOCKS.any(c_lo, sub_hi)
                && !GPU_RESIDENT_BITS.any(c_lo, sub_hi)
                && !COLD_WW_PROTECTED.any(c_lo, sub_hi);
            if eligible {
                COLD_WW_PROTECTED.set_range(c_lo, sub_hi);
                // Dekker handshake with `open_cold_ww_range` (`wcdemand::allocated`/`freeing`/`fault`).
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                for b in c_lo..sub_hi {
                    if cold_ww_in_cooldown(b, cur_frame) {
                        eligible = false;
                        break;
                    }
                }
                if !eligible {
                    COLD_WW_PROTECTED.clear_all(c_lo, sub_hi);
                }
            }
            if !eligible {
                note_cold_ww_reject(4, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }

            if is_wc_reserve {
                // Whole-64 KiB `MEM_RESERVE` run inside `wcdemand`: re-check via
                // `VirtualQuery` AFTER setting `COLD_WW_PROTECTED` to guard against
                // a concurrent `wcdemand::fault` that committed a 4 KiB page before
                // our `set_range`. Zero `VirtualProtect` and zero `GetWriteWatch` drain.
                // SAFETY: plain out struct filled by `VirtualQuery`.
                let mut mbi2: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                // SAFETY: re-verifying our `wcdemand` reservation under `COLD_WW_LOCK`.
                let still_reserve = unsafe { VirtualQuery((c_lo * BLOCK) as *const _, &mut mbi2, size_of_val(&mbi2)) } != 0
                    && mbi2.State == MEM_RESERVE
                    && (mbi2.BaseAddress as usize).saturating_add(mbi2.RegionSize) >= sub_hi * BLOCK;
                if !still_reserve {
                    COLD_WW_PROTECTED.clear_all(c_lo, sub_hi);
                    note_cold_ww_reject(4, sub_hi - c_lo);
                    for b in c_lo..sub_hi {
                        cold_ww_stamp_cooldown(b, cur_frame);
                    }
                    c_lo = sub_hi;
                    continue;
                }
                let count = (sub_hi - c_lo) as u64;
                COLD_WW_LIVE_BLOCKS.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                COLD_WW_PROMOTE_BLOCKS.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                c_lo = sub_hi;
                continue;
            }

            let mut old = 0u32;
            let base = c_lo * BLOCK;
            let len = (sub_hi - c_lo) * BLOCK;
            // SAFETY: `[base, base + len)` was verified `MEM_COMMIT && PAGE_READWRITE`
            // and is covered by `GUARD_VP_GATE.read()` + `COLD_WW_LOCK`.
            let vp_ok = unsafe { VirtualProtect(base as *const _, len, PAGE_READONLY, &mut old) } != 0;
            if !vp_ok || old != PAGE_READWRITE {
                if vp_ok && old != PAGE_READWRITE {
                    let mut restore_old = 0u32;
                    // SAFETY: restoring previous protection immediately after unexpected `old`.
                    unsafe { VirtualProtect(base as *const _, len, old, &mut restore_old) };
                }
                COLD_WW_PROTECTED.clear_all(c_lo, sub_hi);
                note_cold_ww_reject(5, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }

            // Immediately drain any writes that occurred between the initial
            // `GetWriteWatch(RESET)` and `VirtualProtect(PAGE_READONLY)` so no
            // dirty page can ever be lost across the RW -> RO transition.
            if !kernel_written_into(c_lo, sub_hi, written) {
                let _ = reopen_cold_ww_vp(c_lo, sub_hi, None);
                COLD_WW_PROTECTED.clear_all(c_lo, sub_hi);
                note_cold_ww_reject(5, sub_hi - c_lo);
                for b in c_lo..sub_hi {
                    cold_ww_stamp_cooldown(b, cur_frame);
                }
                c_lo = sub_hi;
                continue;
            }

            let count = (sub_hi - c_lo) as u64;
            cold_ww_frame_consume(cur_frame, sub_hi - c_lo);
            COLD_WW_LIVE_BLOCKS.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
            COLD_WW_PROMOTE_BLOCKS.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
            c_lo = sub_hi;
        }
    }
}

/// Promotes a single 64 KiB `wcdemand` block whose 4 KiB sub-pages are a mix of
/// `MEM_COMMIT` (`PAGE_READWRITE`) and `MEM_RESERVE`: walks the 4 KiB sub-regions
/// under `GUARD_VP_GATE.read()` + `COLD_WW_LOCK`, protects ONLY the committed
/// `PAGE_READWRITE` sub-ranges to `PAGE_READONLY` (never touching `MEM_RESERVE`),
/// and drains `GetWriteWatch(RESET)` into `written`.
fn promote_cold_ww_partial_block(
    block: usize,
    cur_frame: u32,
    written: &mut Vec<(usize, u16)>,
) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualProtect, VirtualQuery,
    };
    if range_left_alone(block, block + 1) {
        note_cold_ww_reject(3, 1);
        cold_ww_stamp_cooldown(block, cur_frame);
        return false;
    }
    let _vp_gate = GUARD_VP_GATE.read().unwrap_or_else(|e| e.into_inner());
    let _g = COLD_WW_LOCK[guard_shard(block)].lock().unwrap_or_else(|e| e.into_inner());
    let mut eligible = !range_left_alone(block, block + 1)
        && !PROTECTED.has_acquire(block)
        && !VIEW_BLOCKS.has_acquire(block)
        && !GPU_RESIDENT_BITS.has_acquire(block)
        && !COLD_WW_PROTECTED.has_acquire(block);
    if eligible {
        COLD_WW_PROTECTED.set(block);
        // Dekker handshake with `open_cold_ww_range` (`wcdemand::allocated`/`freeing`/`fault`).
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        if cold_ww_in_cooldown(block, cur_frame) {
            COLD_WW_PROTECTED.clear(block);
            eligible = false;
        }
    }
    if !eligible {
        note_cold_ww_reject(4, 1);
        cold_ww_stamp_cooldown(block, cur_frame);
        return false;
    }

    let block_start = block * BLOCK;
    let block_end = block_start + BLOCK;
    let mut committed: [(usize, usize); 16] = [(0, 0); 16];
    let mut n_comm = 0usize;
    let mut addr = block_start;
    while addr < block_end {
        // SAFETY: plain out struct filled by `VirtualQuery`.
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: querying 4 KiB sub-regions inside a confirmed write-watch reservation.
        let n = unsafe { VirtualQuery(addr as *const _, &mut mbi, size_of_val(&mbi)) };
        if n == 0 {
            COLD_WW_PROTECTED.clear(block);
            note_cold_ww_reject(2, 1);
            cold_ww_stamp_cooldown(block, cur_frame);
            return false;
        }
        let sub_end = (mbi.BaseAddress as usize)
            .saturating_add(mbi.RegionSize)
            .min(block_end);
        if sub_end <= addr {
            COLD_WW_PROTECTED.clear(block);
            note_cold_ww_reject(2, 1);
            cold_ww_stamp_cooldown(block, cur_frame);
            return false;
        }
        if mbi.State == MEM_COMMIT {
            if mbi.Protect != PAGE_READWRITE || n_comm >= committed.len() {
                COLD_WW_PROTECTED.clear(block);
                note_cold_ww_reject(2, 1);
                cold_ww_stamp_cooldown(block, cur_frame);
                return false;
            }
            committed[n_comm] = (addr, sub_end - addr);
            n_comm += 1;
        } else if mbi.State != MEM_RESERVE {
            COLD_WW_PROTECTED.clear(block);
            note_cold_ww_reject(2, 1);
            cold_ww_stamp_cooldown(block, cur_frame);
            return false;
        }
        addr = sub_end;
    }

    for i in 0..n_comm {
        let (sub_addr, sub_len) = committed[i];
        let mut old = 0u32;
        // SAFETY: `[sub_addr, sub_addr + sub_len)` was verified `MEM_COMMIT && PAGE_READWRITE`
        // under `GUARD_VP_GATE.read()` + `COLD_WW_LOCK`.
        let vp_ok = unsafe { VirtualProtect(sub_addr as *const _, sub_len, PAGE_READONLY, &mut old) } != 0;
        if !vp_ok || old != PAGE_READWRITE {
            let mut all_restored = true;
            if vp_ok && old != PAGE_READWRITE {
                let mut restore_old = 0u32;
                // SAFETY: restoring previous protection immediately after unexpected `old`.
                all_restored &= unsafe { VirtualProtect(sub_addr as *const _, sub_len, old, &mut restore_old) } != 0;
            }
            for &(prev_addr, prev_len) in &committed[..i] {
                let mut restore_old = 0u32;
                // SAFETY: rolling back earlier sub-ranges in this block to `PAGE_READWRITE`.
                all_restored &=
                    unsafe { VirtualProtect(prev_addr as *const _, prev_len, PAGE_READWRITE, &mut restore_old) } != 0;
            }
            if all_restored {
                COLD_WW_PROTECTED.clear(block);
            } else {
                COLD_WW_LIVE_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    block,
                    "cold-ww partial rollback VirtualProtect failed; keeping COLD_WW_PROTECTED set for VEH recovery"
                );
            }
            note_cold_ww_reject(5, 1);
            cold_ww_stamp_cooldown(block, cur_frame);
            return false;
        }
    }

    if n_comm > 0 {
        if !kernel_written_into(block, block + 1, written) {
            let mut all_restored = true;
            for &(sub_addr, sub_len) in &committed[..n_comm] {
                let mut restore_old = 0u32;
                // SAFETY: rolling back committed sub-ranges in this block to `PAGE_READWRITE`.
                all_restored &=
                    unsafe { VirtualProtect(sub_addr as *const _, sub_len, PAGE_READWRITE, &mut restore_old) } != 0;
            }
            if all_restored {
                COLD_WW_PROTECTED.clear(block);
            } else {
                COLD_WW_LIVE_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    block,
                    "cold-ww partial drain rollback VirtualProtect failed; keeping COLD_WW_PROTECTED set for VEH recovery"
                );
            }
            note_cold_ww_reject(5, 1);
            cold_ww_stamp_cooldown(block, cur_frame);
            return false;
        }
        cold_ww_frame_consume(cur_frame, 1);
    }

    COLD_WW_LIVE_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    COLD_WW_PROMOTE_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

pub(crate) fn open_landing(at: usize, len: usize) {
    let first = at / BLOCK;
    let last = at.saturating_add(len).div_ceil(BLOCK);
    open_cold_ww_range(first, last, true);
    if PROTECTED.any(first, last) || PENDING_PROTECT.any(first, last) {
        let opened = open_range(at, at.saturating_add(len), true);
        #[cfg(feature = "diagnostics")]
        {
            tally(6, opened as u64);
            crate::faultbook::note(crate::faultbook::What::Ours, first, last, opened as u64);
        }
        let _ = opened;
    }
}


/// What shaders wrote went into title memory through another view of the
/// same pages (`crate::inplace::beside`): `pages` (of 4 KiB, by number)
/// hold some of it, all of them in `spans` (address, bytes).
///
/// Nothing faulted and no guard was opened. A guarded block stays read-only,
/// clean, and known by its bit ([`PUBLISHED`]), all of which say that the
/// title wrote nothing there: our write is an entry of the journal, which
/// every answer about the block comes from, the quick ones and the guards'
/// alike (a block whose guard is off they report anyway). So neither the
/// guards' lock nor a protection is touched here, or by the next refresh.
/// Noted after the bytes are in, never before: a copy that read the block
/// before they were did so with the number of an asking made before that,
/// which is under the one given here, and takes it again; noted before, a
/// copy could read the older bytes with a number above the note's.
///
/// Returns the note's number, and for each 64 KiB block noted the number of
/// the block's last write before (0: none is known).
pub(crate) fn landed_beside(pages: &[usize], spans: &[(usize, usize)]) -> (u64, Vec<(usize, u64)>) {
    // The same pages at other addresses: copies of the memory there have not
    // what was put in either.
    let elsewhere = elsewhere_in(spans.iter().copied());
    // Fold sorted 4 KiB pages into `(64 KiB block, 16-bit part mask)` outside
    // the global `JOURNAL` write lock to minimize hold time.
    let mut blocks: Vec<(usize, u16)> = Vec::with_capacity(spans.len());
    for &page in pages {
        let (block, part) = (page / PARTS, 1u16 << (page % PARTS));
        match blocks.last_mut() {
            Some((last, parts)) if *last == block => *parts |= part,
            _ => blocks.push((block, part)),
        }
    }
    let mut before = Vec::with_capacity(blocks.len());
    let noted = next_asking();
    for (block, parts) in blocks {
        before.push((block, note_global_page(block, parts, noted)));
    }
    for (_, others) in &elsewhere {
        for &other in others {
            note_global_page(other / PAGE, WHOLE, noted);
        }
    }
    advance_journal_committed(noted);
    // A placed texture there changes with no descriptor written.
    let aliases = elsewhere.into_iter().flat_map(|(_, others)| others).map(|other| (other, BLOCK));
    crate::descriptor::host::remapped_ranges(spans.iter().copied().chain(aliases));
    (noted, before)
}

/// Batched counterpart of [`landed_beside`] + [`landed_direct`] that records
/// both beside-guard and direct-title landings under a single `JOURNAL` write
/// lock and a single `remapped_ranges` call.
pub(crate) fn landed_batch(
    beside_pages: &[usize],
    beside_spans: &[(usize, usize)],
    direct_pages: &[usize],
    direct_spans: &[(usize, usize)],
) -> (u64, Vec<(usize, u64)>) {
    let beside_else = if beside_spans.is_empty() {
        Vec::new()
    } else {
        elsewhere_in(beside_spans.iter().copied())
    };
    let direct_else = if direct_spans.is_empty() {
        Vec::new()
    } else {
        elsewhere_in(direct_spans.iter().copied())
    };
    let fold_pages = |pages: &[usize], cap: usize| -> Vec<(usize, u16)> {
        let mut blocks: Vec<(usize, u16)> = Vec::with_capacity(cap);
        for &page in pages {
            let (block, part) = (page / PARTS, 1u16 << (page % PARTS));
            match blocks.last_mut() {
                Some((last, parts)) if *last == block => *parts |= part,
                _ => blocks.push((block, part)),
            }
        }
        blocks
    };
    let b_blocks = fold_pages(beside_pages, beside_spans.len());
    let d_blocks = fold_pages(direct_pages, direct_spans.len());
    let mut before = Vec::with_capacity(b_blocks.len());
    let noted = next_asking();
    for (block, parts) in b_blocks {
        before.push((block, note_global_page(block, parts, noted)));
    }
    for (_, others) in &beside_else {
        for &other in others {
            note_global_page(other / PAGE, WHOLE, noted);
        }
    }
    for (block, parts) in d_blocks {
        note_global_page(block, parts, noted);
    }
    for (_, others) in &direct_else {
        for &other in others {
            note_global_page(other / PAGE, WHOLE, noted);
        }
    }
    advance_journal_committed(noted);
    let b_aliases = beside_else.into_iter().flat_map(|(_, others)| others).map(|other| (other, BLOCK));
    crate::descriptor::host::remapped_ranges(
        beside_spans
            .iter()
            .copied()
            .chain(b_aliases)
            .chain(direct_spans.iter().copied()),
    );
    (noted, before)
}

/// What shaders wrote went directly into title memory on the relay thread
/// (through the title's own address, outside `VICTORY_LAND_BESIDE`).
///
/// With `VICTORY_ASK_FIRST=1`, a submission's `GetWriteWatch(..., RESET)`
/// asking runs on `victory-ask` while `victory-relay` is still landing an
/// earlier flight. If that flight then writes title memory and clears
/// `line.landing` before `cross::plan` runs, `cross::plan` sees no in-flight
/// writer and `refresh_front` reuses the cached `j.ahead` window. Recording
/// the exact written 4 KiB parts in `JOURNAL` / `WRITTEN_EPOCHS` here
/// (strictly *after* the bytes are in title memory, unconditionally without
/// checking `is_kept()`, and without advancing `AHEAD_ASKED`) closes every
/// interleaving with `ask_first` / `ask_once`: any reader shadow with
/// `copied <= AHEAD_ASKED` immediately observes `WRITTEN_EPOCHS[block] > copied`.
pub(crate) fn landed_direct(pages: &[usize], spans: &[(usize, usize)]) {
    if pages.is_empty() {
        return;
    }
    let elsewhere = elsewhere_in(spans.iter().copied());
    let mut blocks: Vec<(usize, u16)> = Vec::with_capacity(spans.len());
    for &page in pages {
        let (block, part) = (page / PARTS, 1u16 << (page % PARTS));
        match blocks.last_mut() {
            Some((last, parts)) if *last == block => *parts |= part,
            _ => blocks.push((block, part)),
        }
    }
    let now = next_asking();
    for (block, parts) in blocks {
        note_global_page(block, parts, now);
    }
    for (_, others) in &elsewhere {
        for &other in others {
            note_global_page(other / PAGE, WHOLE, now);
        }
    }
    advance_journal_committed(now);
}

/// Range counterpart of [`landed_direct`] for non-`land` direct-title
/// landings (`put_changed`, `texback` direct path, `read_backs`, `Late::Write`).
pub(crate) fn landed_direct_range(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let first_4k = at / KERNEL_PAGE;
    let last_4k = end.div_ceil(KERNEL_PAGE);
    let first_block = first_4k / PARTS;
    let last_block = last_4k.div_ceil(PARTS);
    let elsewhere = elsewhere(at, len);
    let now = next_asking();
    for block in first_block..last_block {
        let b_lo = block * PARTS;
        let p_lo = first_4k.saturating_sub(b_lo);
        let p_hi = (last_4k - b_lo).min(PARTS);
        let parts = if p_lo == 0 && p_hi == PARTS {
            WHOLE
        } else {
            let mut m = 0u16;
            for k in p_lo..p_hi {
                m |= 1u16 << k;
            }
            m
        };
        note_global_page(block, parts, now);
    }
    for (_, others) in &elsewhere {
        for &other in others {
            note_global_page(other / PAGE, WHOLE, now);
        }
    }
    advance_journal_committed(now);
}

/// Whether every write of the title's to 64 KiB block `block` so far is in
/// the journal ([`PUBLISHED`]).
pub(crate) fn block_published(block: usize) -> bool {
    published(block * BLOCK, (block + 1) * BLOCK)
}

/// For view memory: the pages of `[start, end)`'s blocks written since
/// they were last guarded (all of a block's pages), guarding them again
/// before the caller copies them. `None` if the memory is not a view.
#[cfg(test)]
fn guard(start: usize, end: usize) -> Option<Vec<usize>> {
    guard_inner(start, end, false).map(|(written, _, _)| written)
}

/// Lock-free-of-`Asking::hold` view guard path: updates `WRITTEN_EPOCHS` and
/// sets `PUBLISHED` while holding each shard's `GUARDS[s]` mutex, guaranteeing
/// linearizability with concurrent view readers without touching the global
/// `ASKING` mutex or doing a second shard-lock pass.
fn guard_and_commit(start: usize, end: usize) -> Option<u64> {
    guard_inner(start, end, true).map(|(_, _, now)| now)
}

/// Parallel coalesced view-memory pre-guard pass for a submission's ranges:
/// filters lock-free to dirty known-view ranges (`!published_after_tell` and
/// `PROTECTED | VIEW_BLOCKS`), merges strictly touching/overlapping block runs
/// (never bridging gaps), and â?only when coalescing actually reduces the
/// guard count â?dispatches the merged runs in parallel via `wide_each_scoped`
/// (`+26.6%` / `1.36x` faster wall time, `-29.1%` p95, and up to 8x fewer
/// `VirtualProtect` TLB shootdowns in `perf_screen_wave6_coalesced_guard_batch`).
/// Returns the number of merged runs guarded (`0` if no coalescing applied).
#[allow(dead_code)]
pub(crate) fn guard_ahead_ranges(ranges: &[(usize, usize)]) -> usize {
    if ranges.len() < 2 {
        return 0;
    }
    crate::heap_hooks::tell_watch();
    let mut raw_count = 0usize;
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut prev = (usize::MAX, 0usize);
    for &(start, end) in ranges {
        if start >= end {
            continue;
        }
        let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
        if (first, last) == prev {
            continue;
        }
        prev = (first, last);
        if published_after_tell(start, end) {
            continue;
        }
        if !(PROTECTED.any(first, last) || VIEW_BLOCKS.any(first, last)) {
            continue;
        }
        raw_count += 1;
        spans.push((first, last));
    }
    if spans.len() < 2 {
        return 0;
    }
    spans.sort_unstable();
    let mut m = 0usize;
    for r in 0..spans.len() {
        let (a, b) = spans[r];
        if m > 0 && a <= spans[m - 1].1 {
            spans[m - 1].1 = spans[m - 1].1.max(b);
        } else {
            spans[m] = (a, b);
            m += 1;
        }
    }
    spans.truncate(m);
    if spans.len() >= raw_count {
        return 0;
    }
    if spans.len() == 1 {
        let (a, b) = spans[0];
        let _ = guard_and_commit(a * BLOCK, b * BLOCK);
    } else {
        crate::shadow::wide_each_scoped(spans.len(), 1, &|lo, hi| {
            for &(a, b) in &spans[lo..hi] {
                let _ = guard_and_commit(a * BLOCK, b * BLOCK);
            }
        });
    }
    spans.len()
}

#[derive(Default)]
struct AliasScratch {
    need_same: Vec<(usize, usize)>,
    need_cross: Vec<(usize, usize)>,
    to_vp: Vec<usize>,
    marked: Vec<usize>,
}

/// Flat zero-allocation store for deferred cross-shard (or multi-stripe) alias
/// entries: each item in `entries` is `(parent_shard, parent_block, start, end)`
/// indexing into `others`.
#[derive(Default)]
struct DeferredAliases {
    entries: Vec<(usize, usize, usize, usize)>,
    others: Vec<usize>,
}

impl DeferredAliases {
    #[inline]
    fn clear(&mut self) {
        self.entries.clear();
        self.others.clear();
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn push(&mut self, shard: usize, block: usize, self_page: usize, all_views: &[usize]) {
        let start = self.others.len();
        for &at in all_views {
            if at != self_page {
                self.others.push(at);
            }
        }
        let end = self.others.len();
        self.entries.push((shard, block, start, end));
    }
}

struct StripePlan {
    w: usize,
    s: usize,
    word_base: usize,
    written_w: u64,
    prot_cover_mask: u64,
    need_mask: u64,
    pending_clean_mask: u64,
    pub_w: u64,
    token: u64,
    vp_start: usize,
    vp_end: usize,
}

#[derive(Default)]
struct GuardScratch {
    need: Vec<usize>,
    stripe_plans: Vec<StripePlan>,
    cross_vp_blocks: Vec<usize>,
    cross_vp_outcomes: Vec<VpOutcome>,
    deferred: DeferredAliases,
    alias_scratch: AliasScratch,
    by_shard: Vec<(usize, usize, bool)>,
    all_vp: Vec<(usize, usize, u64)>,
    blocks_only: Vec<usize>,
    commits: Vec<(usize, usize, u64, AliasVpOutcome)>,
    deferred_clean: Vec<usize>,
    vp_results: Vec<(usize, AliasVpOutcome)>,
    vp_active: Vec<(usize, usize)>,
}

thread_local! {
    static GUARD_TLS: std::cell::RefCell<GuardScratch> = const {
        std::cell::RefCell::new(GuardScratch {
            need: Vec::new(),
            stripe_plans: Vec::new(),
            cross_vp_blocks: Vec::new(),
            cross_vp_outcomes: Vec::new(),
            deferred: DeferredAliases {
                entries: Vec::new(),
                others: Vec::new(),
            },
            alias_scratch: AliasScratch {
                need_same: Vec::new(),
                need_cross: Vec::new(),
                to_vp: Vec::new(),
                marked: Vec::new(),
            },
            by_shard: Vec::new(),
            all_vp: Vec::new(),
            blocks_only: Vec::new(),
            commits: Vec::new(),
            deferred_clean: Vec::new(),
            vp_results: Vec::new(),
            vp_active: Vec::new(),
        })
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VpOutcome {
    None,
    Protected,
    Soft,
    Absent(bool),
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AliasVpOutcome {
    Protected,
    Failed,
    Cancelled,
}

/// Processes one 4 MiB stripe `(w, cur, to)` of a view guard pass.
/// Cross-shard aliases are appended to `deferred_aliases` as `(parent_shard,
/// parent_block, other_pages)` so [`guard_inner`] batches and coalesces them
/// across ALL stripes of `[first, last)` once.
/// Returns `(was_clean, shard_committed_epoch)`.
#[allow(clippy::too_many_arguments)]
fn guard_stripe(
    w: usize,
    cur: usize,
    to: usize,
    rest: std::time::Duration,
    commit_inline: bool,
    need: &mut Vec<usize>,
    deferred: &mut DeferredAliases,
    alias_scratch: &mut AliasScratch,
    vp_results: &mut Vec<(usize, AliasVpOutcome)>,
    vp_active: &mut Vec<(usize, usize)>,
    all_written: &mut Vec<usize>,
    all_publishable: &mut Vec<usize>,
) -> (bool, u64) {
    let word_base = w << STRIPE_SHIFT;
    let stripe_mask = in_word(word_base, cur, to);
    // Lock-free skip for already-published, quiet stripes.
    let beside_w = BESIDE.word(w) & stripe_mask;
    let unsettled_w = (OPENING.word(w) | TOLD.word(w)) & stripe_mask;
    if (PUBLISHED.word(w) & stripe_mask) == stripe_mask
        && beside_w == 0
        && unsettled_w == 0
    {
        return (true, 0);
    }
    let use_unlocked = unlocked_vp();
    let vp_gate = use_unlocked.then(|| GUARD_VP_GATE.read().unwrap_or_else(|e| e.into_inner()));
    let s = guard_shard(cur);
    let mut g = guard_lock_timed(s);
    let mut clean_w = g.clean.word(w) & stripe_mask;
    let beside_w = BESIDE.word(w) & stripe_mask;
    let unsettled_w = (OPENING.word(w) | TOLD.word(w)) & stripe_mask;
    if clean_w == stripe_mask && beside_w == 0 && unsettled_w == 0 {
        let missing = clean_w & !PUBLISHED.word(w);
        if missing != 0 {
            PUBLISHED.set_word_mask(w, missing);
            let raced = missing & (BESIDE.word(w) | OPENING.word(w) | TOLD.word(w));
            if raced != 0 {
                PUBLISHED.clear_word_mask(w, raced);
            }
        }
        return (true, 0);
    }
    let mut absent_w = g.absent.word(w) & stripe_mask;
    let unsure_w = if absent_w != 0 { absent_w & !g.held.word(w) } else { 0 };
    if unsure_w != 0 {
        drop(g);
        let uv_t = prof_refresh().then(std::time::Instant::now);
        let mut came: Vec<(usize, bool)> = Vec::new();
        let mut uncommitted_until = cur;
        for bit in BitsOf(unsure_w) {
            let block = word_base + bit;
            if block >= uncommitted_until {
                uncommitted_until = uncommitted_end(block);
                #[cfg(feature = "diagnostics")]
                tally(9, 1);
            }
            if block >= uncommitted_until {
                came.push((block, is_view(block * BLOCK, (block + 1) * BLOCK)));
            }
        }
        if let Some(t) = uv_t {
            WPROF[9].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            WPROF[12].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        g = guard_lock_timed(s);
        for &(block, view) in &came {
            if g.absent.remove(block) && !view {
                g.foreign.insert(block);
                VIEW_BLOCKS.clear(block);
            }
        }
        clean_w = g.clean.word(w) & stripe_mask;
        absent_w = g.absent.word(w) & stripe_mask;
    }
    let beside_w = BESIDE.word(w) & stripe_mask;
    let unsettled_w = (OPENING.word(w) | TOLD.word(w)) & stripe_mask;
    let known_w = ((clean_w & !beside_w) | absent_w) & !unsettled_w;
    let written_w = stripe_mask & !known_w;
    let mut pub_w = ((clean_w & !beside_w) | (absent_w & g.held.word(w))) & !unsettled_w & !PUBLISHED.word(w);
    if written_w == 0 {
        if pub_w != 0 {
            PUBLISHED.set_word_mask(w, pub_w);
            let raced = pub_w & (BESIDE.word(w) | OPENING.word(w) | TOLD.word(w));
            if raced != 0 {
                PUBLISHED.clear_word_mask(w, raced);
            }
        }
        return (false, 0);
    }
    let prot_w = g.protected.word(w);
    let pend_w = g.pending_protect.word(w);
    need.clear();
    let mut need_mask = 0u64;
    let mut prot_cover_mask = 0u64;
    let mut pending_clean_mask = 0u64;
    for bit in BitsOf(written_w) {
        let block = word_base + bit;
        if (unsettled_w >> bit) & 1 != 0 || unsettled(block, block + 1) {
            continue;
        }
        if !use_unlocked && BESIDE.take(block) {
            put_count(block).store(0, std::sync::atomic::Ordering::Relaxed);
        }
        if (prot_w >> bit) & 1 != 0 {
            if (clean_w >> bit) & 1 != 0 {
                pub_w |= 1u64 << bit;
                continue;
            }
            if use_unlocked {
                pending_clean_mask |= 1u64 << bit;
            } else {
                g.clean.insert(block);
            }
            prot_cover_mask |= 1u64 << bit;
        } else if (pend_w >> bit) & 1 == 0
            && !g.foreign.contains(&block)
            && !g.left_alone(block)
            && !if block_hot_diff_eligible(block) {
                g.rests_for_diff(block, rest)
            } else {
                g.rests(block, rest)
            }
        {
            need.push(block);
            need_mask |= 1u64 << bit;
        }
    }
    if !need.is_empty() {
        if let Some(vp_gate) = vp_gate.as_ref() {
            let token = g.next_pending_token();
            g.begin_pending_stripe(w, need_mask, token);
            drop(g);
            let outcomes = protect_runs_unlocked(word_base, cur, to, need, vp_gate);
            g = guard_lock_timed(s);
            let taken_mask = g.take_pending_stripe(w, token);
            let opening_now = OPENING.word(w);
            let mut prot_add_mask = 0u64;
            let mut absent_add_mask = 0u64;
            let mut held_add_mask = 0u64;
            let mut clear_prot_mask = 0u64;
            for bit in BitsOf(taken_mask) {
                match outcomes[bit] {
                    VpOutcome::Protected | VpOutcome::Soft => {
                        prot_add_mask |= 1u64 << bit;
                        if (opening_now >> bit) & 1 == 0 {
                            pending_clean_mask |= 1u64 << bit;
                        }
                    }
                    VpOutcome::Absent(is_held) => {
                        clear_prot_mask |= 1u64 << bit;
                        absent_add_mask |= 1u64 << bit;
                        if is_held {
                            held_add_mask |= 1u64 << bit;
                        }
                    }
                    VpOutcome::Cancelled | VpOutcome::None => {
                        clear_prot_mask |= 1u64 << bit;
                    }
                }
            }
            if prot_add_mask != 0 {
                g.protected.insert_word_mask(w, prot_add_mask);
                VIEW_BLOCKS.set_word_mask(w, prot_add_mask);
                WATCHED_BLOCKS.clear_word_mask(w, prot_add_mask);
            }
            if absent_add_mask != 0 {
                g.absent.insert_word_mask(w, absent_add_mask);
            }
            if held_add_mask != 0 {
                g.held.insert_word_mask(w, held_add_mask);
            }
            let clear_unprot = clear_prot_mask & !g.protected.word(w);
            if clear_unprot != 0 {
                PROTECTED.clear_word_mask(w, clear_unprot);
            }
        } else {
            let soft = soft_runs(cur * BLOCK, (to - cur) * BLOCK);
            protect_needed_in_shard(&mut g, need, &soft);
        }
    }
    let cover_mask = (prot_cover_mask | need_mask) & g.protected.word(w);
    if cover_mask != 0 {
        let aliased_mask = cover_mask & crate::inplace::aliased_word(w);
        if aliased_mask != 0 {
            let prof = prof_refresh();
            let pc_t = prof.then(std::time::Instant::now);
            if let Some(vp_gate) = vp_gate.as_ref() {
                cover_in_shard_plan(
                    &mut g,
                    s,
                    word_base,
                    aliased_mask,
                    &mut pending_clean_mask,
                    deferred,
                    alias_scratch,
                );
                if !alias_scratch.to_vp.is_empty() {
                    alias_scratch.to_vp.sort_unstable();
                    alias_scratch.to_vp.dedup();
                    alias_scratch.marked.clear();
                    let token = g.next_pending_token();
                    for &ob in &alias_scratch.to_vp {
                        if !g.protected.contains(ob) && !g.pending_protect.contains(ob) {
                            g.begin_pending(ob, token);
                            alias_scratch.marked.push(ob);
                        }
                    }
                    if !alias_scratch.marked.is_empty() {
                        drop(g);
                        protect_alias_runs_unlocked(&alias_scratch.marked, prof, vp_gate, vp_results, vp_active);
                        g = guard_lock_timed(s);
                        for &(ob, outcome) in vp_results.iter() {
                            if !g.take_pending(ob, token) {
                                continue;
                            }
                            match outcome {
                                AliasVpOutcome::Protected => {
                                    g.protected.insert(ob);
                                }
                                AliasVpOutcome::Failed => {
                                    if !g.protected.contains(ob) {
                                        PROTECTED.clear(ob);
                                    }
                                    g.rest_for(ob, std::time::Duration::from_millis(50));
                                }
                                AliasVpOutcome::Cancelled => {
                                    if !g.protected.contains(ob) {
                                        PROTECTED.clear(ob);
                                    }
                                }
                            }
                        }
                    }
                    let mut failed_blocks = 0u64;
                    for &(parent, ob) in &alias_scratch.need_same {
                        if !g.protected.contains(ob)
                            || OPENING.has(ob)
                            || unsettled(parent, parent + 1)
                        {
                            failed_blocks += 1;
                            pending_clean_mask &= !(1u64 << (parent - word_base));
                            g.clean.remove(parent);
                        }
                    }
                    for &(parent, ob) in &alias_scratch.need_cross {
                        if !PROTECTED.has(ob)
                            || PENDING_PROTECT.has(ob)
                            || !ALIASED.has(ob)
                            || OPENING.has(ob)
                            || unsettled(parent, parent + 1)
                        {
                            failed_blocks += 1;
                            pending_clean_mask &= !(1u64 << (parent - word_base));
                            g.clean.remove(parent);
                        }
                    }
                    if prof && failed_blocks != 0 {
                        PCOV_PROF[4].fetch_add(failed_blocks, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } else {
                cover_in_shard_mask(&mut g, s, word_base, aliased_mask, deferred, alias_scratch);
            }
            if let Some(t) = pc_t {
                WPROF[10].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    if use_unlocked {
        // Consume `BESIDE` bits for settled dirty blocks in one word-mask RMW
        // right before committing their epoch in `WRITTEN_EPOCHS`.
        let unsettled_now = OPENING.word(w) | TOLD.word(w);
        pending_clean_mask &= !unsettled_now;
        let settled_written = written_w & !unsettled_now;
        let took_beside = BESIDE.take_word_mask(w, settled_written);
        if took_beside != 0 {
            for bit in BitsOf(took_beside) {
                put_count(word_base + bit).store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        pending_clean_mask &= g.protected.word(w);
    }
    let mut committed = 0u64;
    if commit_inline {
        let jw_t = prof_refresh().then(std::time::Instant::now);
        let shard_now = next_asking();
        if HAS_PARTIAL.word(w) == 0 {
            WRITTEN_EPOCHS.swap_max_word_mask(w, written_w, shard_now);
        } else {
            for bit in BitsOf(written_w) {
                note_global_page(word_base + bit, WHOLE, shard_now);
            }
        }
        advance_journal_committed(shard_now);
        committed = shard_now;
        if let Some(t) = jw_t {
            WPROF[8].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let busy_now = OPENING.word(w) | BESIDE.word(w) | TOLD.word(w);
        if use_unlocked && pending_clean_mask != 0 {
            let cleanable = pending_clean_mask & g.protected.word(w) & !busy_now;
            if cleanable != 0 {
                g.clean.insert_word_mask(w, cleanable);
            }
        }
        let clean_now = g.clean.word(w);
        if prot_cover_mask != 0 {
            pub_w |= clean_now & prot_cover_mask;
        }
        if need_mask != 0 {
            pub_w |= (clean_now | g.held.word(w)) & need_mask;
        }
        if pub_w != 0 {
            let ok_pub = pub_w & (clean_now | (g.absent.word(w) & g.held.word(w))) & !busy_now;
            if ok_pub != 0 {
                PUBLISHED.set_word_mask(w, ok_pub);
                let raced = ok_pub & (BESIDE.word(w) | OPENING.word(w) | TOLD.word(w));
                if raced != 0 {
                    PUBLISHED.clear_word_mask(w, raced);
                }
            }
        }
    } else {
        if use_unlocked && pending_clean_mask != 0 {
            let busy_now = OPENING.word(w) | BESIDE.word(w) | TOLD.word(w);
            let cleanable = pending_clean_mask & g.protected.word(w) & !busy_now;
            if cleanable != 0 {
                g.clean.insert_word_mask(w, cleanable);
            }
        }
        let clean_now = g.clean.word(w);
        if prot_cover_mask != 0 {
            pub_w |= clean_now & prot_cover_mask;
        }
        if need_mask != 0 {
            pub_w |= (clean_now | g.held.word(w)) & need_mask;
        }
        if pub_w != 0 {
            all_publishable.extend(BitsOf(pub_w).map(|bit| word_base + bit));
        }
    }
    drop(g);
    if !commit_inline {
        all_written.extend(BitsOf(written_w).map(|bit| word_base + bit));
    }
    (false, committed)
}

/// Protects all cross-shard `deferred` aliases collected across every stripe
/// of [`guard_inner`] in one sorted/coalesced pass per alias shard (executing
/// `VirtualProtect` outside `GUARDS[shard]` when `VICTORY_GUARD_UNLOCKED_VP=1`),
/// then re-locks each distinct parent shard only when at least one parent's
/// aliases are actually protected. Reuses `scratch` buffers (zero allocations).
fn finish_deferred_aliases(
    scratch: &mut GuardScratch,
    rest_dur: std::time::Duration,
    commit_inline: bool,
    all_publishable: &mut Vec<usize>,
) -> u64 {
    let prof = prof_refresh();
    let use_unlocked = unlocked_vp();
    scratch.by_shard.clear();
    for &(_, parent_block, o_start, o_end) in &scratch.deferred.entries {
        let others = &scratch.deferred.others[o_start..o_end];
        let parent_diff_ok = block_hot_diff_eligible(parent_block) && alias_views_non_diff_free(others);
        for &other in others {
            let ob = other / BLOCK;
            scratch.by_shard.push((guard_shard(ob), ob, parent_diff_ok));
        }
    }
    scratch.by_shard.sort_unstable_by_key(|&(sh, ob, _)| (sh, ob));
    // In-place dedup combining `diff_ok` flags with bitwise AND.
    let mut write_idx = 0usize;
    for read_idx in 0..scratch.by_shard.len() {
        let (sh, ob, diff_ok) = scratch.by_shard[read_idx];
        if write_idx > 0
            && scratch.by_shard[write_idx - 1].0 == sh
            && scratch.by_shard[write_idx - 1].1 == ob
        {
            scratch.by_shard[write_idx - 1].2 &= diff_ok;
        } else {
            scratch.by_shard[write_idx] = (sh, ob, diff_ok);
            write_idx += 1;
        }
    }
    scratch.by_shard.truncate(write_idx);
    if use_unlocked {
        // Hold `GUARD_VP_GATE.read()` across Phase 1A -> 1B -> 1C so `open_range`/
        // `views_mapped`/`title_memory_unmapping` cannot cancel and recycle a
        // pending token between Phase 1A and `VirtualProtect` in Phase 1B.
        let vp_gate = GUARD_VP_GATE.read().unwrap_or_else(|e| e.into_inner());
        // Phase 1A: plan & mark `pending_protect` shard-by-shard (zero syscalls under lock).
        scratch.all_vp.clear();
        let mut i = 0;
        while i < scratch.by_shard.len() {
            let sh = scratch.by_shard[i].0;
            let chunk_start = i;
            while i < scratch.by_shard.len() && scratch.by_shard[i].0 == sh {
                i += 1;
            }
            let mut gs = guard_lock_timed(sh);
            let mut token = 0u64;
            for &(_, ob, diff_ok) in &scratch.by_shard[chunk_start..i] {
                gs.alias(ob);
                let resting = if diff_ok {
                    gs.rests_for_diff(ob, rest_dur)
                } else {
                    gs.rests(ob, rest_dur)
                };
                if !OPENING.has(ob)
                    && !gs.protected.contains(ob)
                    && !gs.pending_protect.contains(ob)
                    && !gs.left_alone(ob)
                    && !resting
                {
                    if soft_block(ob) {
                        PROTECTED.set(ob);
                        gs.protected.insert(ob);
                        SOFT_GUARDS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        if prof
                            && gs
                                .opened
                                .get(&ob)
                                .is_some_and(|&(at, _, _)| at.elapsed() < std::time::Duration::from_millis(100))
                        {
                            PCOV_PROF[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        if token == 0 {
                            token = gs.next_pending_token();
                        }
                        gs.begin_pending(ob, token);
                        scratch.all_vp.push((ob, sh, token));
                    }
                }
            }
        }
        // Phase 1B: execute coalesced `VirtualProtect` across ALL shards outside `GUARDS`.
        if !scratch.all_vp.is_empty() {
            scratch.all_vp.sort_unstable_by_key(|&(ob, _, _)| ob);
            scratch.blocks_only.clear();
            scratch.blocks_only.extend(scratch.all_vp.iter().map(|&(ob, _, _)| ob));
            protect_alias_runs_unlocked(
                &scratch.blocks_only,
                prof,
                &vp_gate,
                &mut scratch.vp_results,
                &mut scratch.vp_active,
            );
            // Phase 1C: commit per shard in ascending shard order (zero syscalls under lock).
            scratch.commits.clear();
            for (&(ob, sh, tok), &(_, out)) in scratch.all_vp.iter().zip(scratch.vp_results.iter()) {
                scratch.commits.push((sh, ob, tok, out));
            }
            scratch.commits.sort_unstable_by_key(|&(sh, ob, _, _)| (sh, ob));
            let mut c = 0;
            while c < scratch.commits.len() {
                let sh = scratch.commits[c].0;
                let start = c;
                while c < scratch.commits.len() && scratch.commits[c].0 == sh {
                    c += 1;
                }
                let mut gs = guard_lock_timed(sh);
                for &(_, ob, tok, out) in &scratch.commits[start..c] {
                    if !gs.take_pending(ob, tok) {
                        continue;
                    }
                    match out {
                        AliasVpOutcome::Protected => {
                            gs.protected.insert(ob);
                        }
                        AliasVpOutcome::Failed => {
                            if !gs.protected.contains(ob) {
                                PROTECTED.clear(ob);
                            }
                            gs.rest_for(ob, std::time::Duration::from_millis(50));
                        }
                        AliasVpOutcome::Cancelled => {
                            if !gs.protected.contains(ob) {
                                PROTECTED.clear(ob);
                            }
                        }
                    }
                }
            }
        }
    } else {
        scratch.blocks_only.clear();
        let mut i = 0;
        while i < scratch.by_shard.len() {
            let sh = scratch.by_shard[i].0;
            let chunk_start = i;
            while i < scratch.by_shard.len() && scratch.by_shard[i].0 == sh {
                i += 1;
            }
            scratch.blocks_only.clear();
            let mut gs = guard_lock_timed(sh);
            for &(_, ob, diff_ok) in &scratch.by_shard[chunk_start..i] {
                gs.alias(ob);
                let resting = if diff_ok {
                    gs.rests_for_diff(ob, rest_dur)
                } else {
                    gs.rests(ob, rest_dur)
                };
                if !OPENING.has(ob)
                    && !gs.protected.contains(ob)
                    && !gs.left_alone(ob)
                    && !resting
                {
                    if soft_block(ob) {
                        PROTECTED.set(ob);
                        gs.protected.insert(ob);
                        SOFT_GUARDS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        if prof
                            && gs
                                .opened
                                .get(&ob)
                                .is_some_and(|&(at, _, _)| at.elapsed() < std::time::Duration::from_millis(100))
                        {
                            PCOV_PROF[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        scratch.blocks_only.push(ob);
                    }
                }
            }
            let mut j = 0;
            while j < scratch.blocks_only.len() {
                let run_lo = scratch.blocks_only[j];
                let mut run_hi = run_lo + 1;
                j += 1;
                while j < scratch.blocks_only.len() && scratch.blocks_only[j] == run_hi {
                    run_hi += 1;
                    j += 1;
                }
                protect_alias_run(&mut gs, run_lo, run_hi, prof);
            }
        }
    }
    scratch.deferred.entries.sort_unstable_by_key(|a| a.0);
    let mut committed = 0u64;
    let mut p = 0;
    while p < scratch.deferred.entries.len() {
        let s = scratch.deferred.entries[p].0;
        let group_start = p;
        while p < scratch.deferred.entries.len() && scratch.deferred.entries[p].0 == s {
            p += 1;
        }
        // Lock-free pre-check: if NO parent in this shard group has all its aliases
        // currently protected (e.g. aliases resting), skip locking shard `s`.
        let any_potentially_covered = scratch.deferred.entries[group_start..p].iter().any(|&(_, block, o_start, o_end)| {
            PROTECTED.has(block)
                && !PENDING_PROTECT.has(block)
                && !unsettled(block, block + 1)
                && !BESIDE.has(block)
                && scratch.deferred.others[o_start..o_end].iter().all(|&other| {
                    let ob = other / BLOCK;
                    !OPENING.has(ob)
                        && !PENDING_PROTECT.has(ob)
                        && PROTECTED.has(ob)
                        && ALIASED.has(ob)
                })
        });
        if !any_potentially_covered {
            continue;
        }
        scratch.deferred_clean.clear();
        let mut g = guard_lock_timed(s);
        for &(_, block, o_start, o_end) in &scratch.deferred.entries[group_start..p] {
            if !g.protected.contains(block)
                || unsettled(block, block + 1)
                || BESIDE.has(block)
            {
                continue;
            }
            let covered = scratch.deferred.others[o_start..o_end].iter().all(|&other| {
                let ob = other / BLOCK;
                if guard_shard(ob) == s {
                    !OPENING.has(ob)
                        && g.protected.contains(ob)
                        && g.aliased.contains(ob)
                } else {
                    !OPENING.has(ob)
                        && !PENDING_PROTECT.has(ob)
                        && PROTECTED.has(ob)
                        && ALIASED.has(ob)
                }
            }) && !unsettled(block, block + 1)
                && !BESIDE.has(block);
            if covered {
                scratch.deferred_clean.push(block);
            }
        }
        if !scratch.deferred_clean.is_empty() {
            if commit_inline {
                let deferred_now = next_asking();
                for &block in &scratch.deferred_clean {
                    note_global_page(block, WHOLE, deferred_now);
                }
                advance_journal_committed(deferred_now);
                committed = committed.max(deferred_now);
                for &block in &scratch.deferred_clean {
                    g.clean.insert(block);
                    if !BESIDE.has(block) && !unsettled(block, block + 1) {
                        PUBLISHED.set(block);
                        if BESIDE.has(block) || unsettled(block, block + 1) {
                            PUBLISHED.clear(block);
                        }
                    }
                }
            } else {
                for &block in &scratch.deferred_clean {
                    g.clean.insert(block);
                    all_publishable.push(block);
                }
            }
        }
    }
    scratch.deferred.clear();
    committed
}

/// Executes coalesced `VirtualProtect(..., PAGE_READONLY)` calls across
/// multiple 4 MiB stripes strictly outside all `GUARDS` mutexes, merging
/// contiguous 64 KiB dirty blocks across stripe boundaries into single syscalls
/// (cutting Windows VAD lock acquisitions & cross-CCD TLB shootdown IPIs).
/// Leaf `VirtualProtect(PAGE_READONLY)` concurrency limiter (`W4-B2`,
/// `VICTORY_VP_CONCURRENCY`, default `2`; `0` = unlimited, `1` = Win32
/// `SRWLOCK`/`Mutex`, `>= 2` = counting semaphore). Strict sink node in the
/// lock graph (`GUARD_VP_GATE.read() -> VpPermit (leaf)`): never acquired
/// under `GUARDS[s]` and never held across `soft_runs` or `VirtualQuery`.
fn vp_concurrency_limit() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_VP_CONCURRENCY")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(2)
    })
}

static VP_SERIAL: Mutex<()> = Mutex::new(());
static VP_SEM_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static VP_SEM_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static VP_SEM_WAIT: (Mutex<()>, std::sync::Condvar) = (Mutex::new(()), std::sync::Condvar::new());

struct VpWaiterGuard;

impl Drop for VpWaiterGuard {
    fn drop(&mut self) {
        VP_SEM_WAITERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

enum VpPermit {
    None,
    Serial(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>),
    Sem,
}

impl Drop for VpPermit {
    fn drop(&mut self) {
        if matches!(self, VpPermit::Sem) {
            // Dekker `SeqCst` handshake with `acquire_vp_permit_with`: zero
            // mutex locks or `notify_one` calls on the common uncontended path.
            VP_SEM_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if VP_SEM_WAITERS.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                let _g = VP_SEM_WAIT.0.lock().unwrap_or_else(|e| e.into_inner());
                VP_SEM_WAIT.1.notify_one();
            }
        }
    }
}

#[inline]
fn try_claim_vp_sem(n: usize) -> bool {
    let cur = VP_SEM_ACTIVE.load(std::sync::atomic::Ordering::Acquire);
    cur < n
        && VP_SEM_ACTIVE
            .compare_exchange_weak(
                cur,
                cur + 1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
}

#[inline]
fn acquire_vp_permit_with(limit: usize) -> VpPermit {
    match limit {
        0 => VpPermit::None,
        1 => VpPermit::Serial(VP_SERIAL.lock().unwrap_or_else(|e| e.into_inner())),
        n => loop {
            if try_claim_vp_sem(n) {
                return VpPermit::Sem;
            }
            // Brief spin covers a typical 4-10 us `VirtualProtect` without
            // paying a 50-100 us `Condvar` sleep/wakeup.
            crate::shadow::spin_for(15, || VP_SEM_ACTIVE.load(std::sync::atomic::Ordering::Acquire) < n);
            if try_claim_vp_sem(n) {
                return VpPermit::Sem;
            }
            VP_SEM_WAITERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _waiter = VpWaiterGuard;
            let g = VP_SEM_WAIT.0.lock().unwrap_or_else(|e| e.into_inner());
            if VP_SEM_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) < n {
                drop(g);
                continue;
            }
            let _g = VP_SEM_WAIT.1.wait(g).unwrap_or_else(|e| e.into_inner());
        },
    }
}

#[inline]
fn acquire_vp_permit() -> VpPermit {
    acquire_vp_permit_with(vp_concurrency_limit())
}

fn protect_cross_stripe_runs_unlocked(
    blocks: &[usize],
    outcomes: &mut Vec<VpOutcome>,
    _vp_gate: &std::sync::RwLockReadGuard<'_, ()>,
) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    outcomes.clear();
    outcomes.resize(blocks.len(), VpOutcome::None);
    let has_soft = soft().is_some();

    let set_ro = |from: usize, to: usize| {
        let mut old = 0;
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _vp = acquire_vp_permit();
        // SAFETY: title view memory; only its protection changes.
        let mut done = unsafe {
            VirtualProtect(
                (from * BLOCK) as *const _,
                (to - from) * BLOCK,
                PAGE_READONLY,
                &mut old,
            ) != 0
        };
        if done && !matches!(old, PAGE_READWRITE | PAGE_READONLY) {
            // SAFETY: restore unexpected non-view protection.
            unsafe { VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old) };
            done = false;
        }
        drop(_vp);
        #[cfg(feature = "diagnostics")]
        {
            tally(5, (to - from) as u64);
            tally(8, started.elapsed().as_nanos() as u64);
        }
        done
    };

    let t = prof_refresh().then(std::time::Instant::now);
    let mut i = 0usize;
    while i < blocks.len() {
        let b0 = blocks[i];
        if !PENDING_PROTECT.has(b0) || block_left_alone(b0) || OPENING.has(b0) || GPU_RESIDENT_BITS.has(b0) {
            outcomes[i] = VpOutcome::Cancelled;
            i += 1;
            continue;
        }
        let run_idx_start = i;
        let run_lo = b0;
        let mut run_hi = b0 + 1;
        i += 1;
        while i < blocks.len() && blocks[i] == run_hi {
            let b = blocks[i];
            if !PENDING_PROTECT.has(b) || block_left_alone(b) || OPENING.has(b) || GPU_RESIDENT_BITS.has(b) {
                break;
            }
            run_hi += 1;
            i += 1;
        }
        #[cfg(feature = "diagnostics")]
        crate::faultbook::note(crate::faultbook::What::Taken, run_lo, run_hi, 0);
        PROTECTED.set_range(run_lo, run_hi);
        let soft_list = if has_soft {
            soft_runs(run_lo * BLOCK, (run_hi - run_lo) * BLOCK)
        } else {
            Vec::new()
        };
        if soft_list.is_empty() && set_ro(run_lo, run_hi) {
            for out in &mut outcomes[run_idx_start..i] {
                *out = VpOutcome::Protected;
            }
            continue;
        }
        let in_books = |block: usize| soft_list.iter().any(|&(at, n)| at <= block * BLOCK && (block + 1) * BLOCK <= at + n);
        let mut uncommitted_until = run_lo;
        let mut block = run_lo;
        while block < run_hi {
            if in_books(block) {
                let sub_start = block;
                while block < run_hi && in_books(block) {
                    outcomes[run_idx_start + (block - run_lo)] = VpOutcome::Soft;
                    block += 1;
                }
                SOFT_GUARDS[0].fetch_add((block - sub_start) as u64, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            let sub_start = block;
            while block < run_hi && !in_books(block) {
                block += 1;
            }
            if block - sub_start > 1 && sub_start >= uncommitted_until && set_ro(sub_start, block) {
                for b in sub_start..block {
                    outcomes[run_idx_start + (b - run_lo)] = VpOutcome::Protected;
                }
                continue;
            }
            for b in sub_start..block {
                if b >= uncommitted_until && set_ro(b, b + 1) {
                    outcomes[run_idx_start + (b - run_lo)] = VpOutcome::Protected;
                    continue;
                }
                PROTECTED.clear(b);
                if b >= uncommitted_until {
                    uncommitted_until = uncommitted_end(b);
                    #[cfg(feature = "diagnostics")]
                    tally(9, 1);
                }
                if b < uncommitted_until {
                    outcomes[run_idx_start + (b - run_lo)] = VpOutcome::Absent(placeholder(b));
                } else {
                    outcomes[run_idx_start + (b - run_lo)] = VpOutcome::Cancelled;
                }
            }
        }
    }
    if let Some(t) = t {
        WPROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Multi-stripe unlocked view-guard path: plans all dirty stripes in Pass 1
/// (marking `pending_protect` per shard with zero syscalls under lock),
/// executes ONE cross-stripe coalesced `VirtualProtect` pass outside all
/// `GUARDS` locks, and commits + plans aliases in Pass 2.
fn guard_multistripe_unlocked(
    first: usize,
    last: usize,
    rest: std::time::Duration,
    commit_inline: bool,
    scratch: &mut GuardScratch,
    all_written: &mut Vec<usize>,
    all_publishable: &mut Vec<usize>,
) -> (bool, u64) {
    let vp_gate = GUARD_VP_GATE.read().unwrap_or_else(|e| e.into_inner());
    scratch.stripe_plans.clear();
    scratch.cross_vp_blocks.clear();
    let mut all_clean = true;
    let mut cur = first;
    // Pass 1: inspect each non-published stripe, mark `pending_protect` in bulk.
    while cur < last {
        let w = cur >> STRIPE_SHIFT;
        let word_base = w << STRIPE_SHIFT;
        let to = (word_base + 64).min(last);
        let stripe_mask = in_word(word_base, cur, to);
        let beside_w = BESIDE.word(w) & stripe_mask;
        let unsettled_w = (OPENING.word(w) | TOLD.word(w)) & stripe_mask;
        if (PUBLISHED.word(w) & stripe_mask) == stripe_mask
            && beside_w == 0
            && unsettled_w == 0
        {
            cur = to;
            continue;
        }
        let s = guard_shard(cur);
        let mut g = guard_lock_timed(s);
        let mut clean_w = g.clean.word(w) & stripe_mask;
        let beside_w = BESIDE.word(w) & stripe_mask;
        let unsettled_w = (OPENING.word(w) | TOLD.word(w)) & stripe_mask;
        if clean_w == stripe_mask && beside_w == 0 && unsettled_w == 0 {
            let missing = clean_w & !PUBLISHED.word(w);
            if missing != 0 {
                PUBLISHED.set_word_mask(w, missing);
                let raced = missing & (BESIDE.word(w) | OPENING.word(w) | TOLD.word(w));
                if raced != 0 {
                    PUBLISHED.clear_word_mask(w, raced);
                }
            }
            cur = to;
            continue;
        }
        all_clean = false;
        let mut absent_w = g.absent.word(w) & stripe_mask;
        let unsure_w = if absent_w != 0 { absent_w & !g.held.word(w) } else { 0 };
        if unsure_w != 0 {
            drop(g);
            let uv_t = prof_refresh().then(std::time::Instant::now);
            let mut came: Vec<(usize, bool)> = Vec::new();
            let mut uncommitted_until = cur;
            for bit in BitsOf(unsure_w) {
                let block = word_base + bit;
                if block >= uncommitted_until {
                    uncommitted_until = uncommitted_end(block);
                    #[cfg(feature = "diagnostics")]
                    tally(9, 1);
                }
                if block >= uncommitted_until {
                    came.push((block, is_view(block * BLOCK, (block + 1) * BLOCK)));
                }
            }
            if let Some(t) = uv_t {
                WPROF[9].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                WPROF[12].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            g = guard_lock_timed(s);
            for &(block, view) in &came {
                if g.absent.remove(block) && !view {
                    g.foreign.insert(block);
                    VIEW_BLOCKS.clear(block);
                }
            }
            clean_w = g.clean.word(w) & stripe_mask;
            absent_w = g.absent.word(w) & stripe_mask;
        }
        let beside_w = BESIDE.word(w) & stripe_mask;
        let unsettled_w = (OPENING.word(w) | TOLD.word(w)) & stripe_mask;
        let known_w = ((clean_w & !beside_w) | absent_w) & !unsettled_w;
        let written_w = stripe_mask & !known_w;
        let mut pub_w = ((clean_w & !beside_w) | (absent_w & g.held.word(w))) & !unsettled_w & !PUBLISHED.word(w);
        if written_w == 0 {
            if pub_w != 0 {
                PUBLISHED.set_word_mask(w, pub_w);
                let raced = pub_w & (BESIDE.word(w) | OPENING.word(w) | TOLD.word(w));
                if raced != 0 {
                    PUBLISHED.clear_word_mask(w, raced);
                }
            }
            cur = to;
            continue;
        }
        let prot_w = g.protected.word(w);
        let pend_w = g.pending_protect.word(w);
        let mut need_mask = 0u64;
        let mut prot_cover_mask = 0u64;
        let mut pending_clean_mask = 0u64;
        for bit in BitsOf(written_w) {
            let block = word_base + bit;
            if (unsettled_w >> bit) & 1 != 0 || unsettled(block, block + 1) {
                continue;
            }
            if (prot_w >> bit) & 1 != 0 {
                if (clean_w >> bit) & 1 != 0 {
                    pub_w |= 1u64 << bit;
                    continue;
                }
                pending_clean_mask |= 1u64 << bit;
                prot_cover_mask |= 1u64 << bit;
            } else if (pend_w >> bit) & 1 == 0
                && !g.foreign.contains(&block)
                && !g.left_alone(block)
                && !if block_hot_diff_eligible(block) {
                    g.rests_for_diff(block, rest)
                } else {
                    g.rests(block, rest)
                }
            {
                need_mask |= 1u64 << bit;
            }
        }
        let vp_start = scratch.cross_vp_blocks.len();
        let token = if need_mask != 0 {
            let tok = g.next_pending_token();
            g.begin_pending_stripe(w, need_mask, tok);
            for bit in BitsOf(need_mask) {
                scratch.cross_vp_blocks.push(word_base + bit);
            }
            tok
        } else {
            0
        };
        let vp_end = scratch.cross_vp_blocks.len();
        scratch.stripe_plans.push(StripePlan {
            w,
            s,
            word_base,
            written_w,
            prot_cover_mask,
            need_mask,
            pending_clean_mask,
            pub_w,
            token,
            vp_start,
            vp_end,
        });
        cur = to;
    }

    // Coalesced cross-stripe VirtualProtect outside all `GUARDS` locks!
    if !scratch.cross_vp_blocks.is_empty() {
        protect_cross_stripe_runs_unlocked(&scratch.cross_vp_blocks, &mut scratch.cross_vp_outcomes, &vp_gate);
    }

    // Pass 2: commit outcomes + plan aliases + update `WRITTEN_EPOCHS` / `PUBLISHED`.
    let mut max_committed = 0u64;
    let prof = prof_refresh();
    for pi in 0..scratch.stripe_plans.len() {
        let plan = &scratch.stripe_plans[pi];
        let w = plan.w;
        let s = plan.s;
        let word_base = plan.word_base;
        let written_w = plan.written_w;
        let prot_cover_mask = plan.prot_cover_mask;
        let need_mask = plan.need_mask;
        let mut pending_clean_mask = plan.pending_clean_mask;
        let mut pub_w = plan.pub_w;
        let token = plan.token;
        let vp_start = plan.vp_start;
        let vp_end = plan.vp_end;

        let mut g = guard_lock_timed(s);
        if need_mask != 0 {
            let taken_mask = g.take_pending_stripe(w, token);
            let opening_now = OPENING.word(w);
            let mut prot_add_mask = 0u64;
            let mut absent_add_mask = 0u64;
            let mut held_add_mask = 0u64;
            let mut clear_prot_mask = 0u64;
            for idx in vp_start..vp_end {
                let bit = scratch.cross_vp_blocks[idx] - word_base;
                if (taken_mask >> bit) & 1 == 0 {
                    continue;
                }
                match scratch.cross_vp_outcomes[idx] {
                    VpOutcome::Protected | VpOutcome::Soft => {
                        prot_add_mask |= 1u64 << bit;
                        if (opening_now >> bit) & 1 == 0 {
                            pending_clean_mask |= 1u64 << bit;
                        }
                    }
                    VpOutcome::Absent(is_held) => {
                        clear_prot_mask |= 1u64 << bit;
                        absent_add_mask |= 1u64 << bit;
                        if is_held {
                            held_add_mask |= 1u64 << bit;
                        }
                    }
                    VpOutcome::Cancelled | VpOutcome::None => {
                        clear_prot_mask |= 1u64 << bit;
                    }
                }
            }
            if prot_add_mask != 0 {
                g.protected.insert_word_mask(w, prot_add_mask);
                VIEW_BLOCKS.set_word_mask(w, prot_add_mask);
                WATCHED_BLOCKS.clear_word_mask(w, prot_add_mask);
            }
            if absent_add_mask != 0 {
                g.absent.insert_word_mask(w, absent_add_mask);
            }
            if held_add_mask != 0 {
                g.held.insert_word_mask(w, held_add_mask);
            }
            let clear_unprot = clear_prot_mask & !g.protected.word(w);
            if clear_unprot != 0 {
                PROTECTED.clear_word_mask(w, clear_unprot);
            }
        }
        let cover_mask = (prot_cover_mask | need_mask) & g.protected.word(w);
        if cover_mask != 0 {
            let aliased_mask = cover_mask & crate::inplace::aliased_word(w);
            if aliased_mask != 0 {
                let pc_t = prof.then(std::time::Instant::now);
                cover_in_shard_plan(
                    &mut g,
                    s,
                    word_base,
                    aliased_mask,
                    &mut pending_clean_mask,
                    &mut scratch.deferred,
                    &mut scratch.alias_scratch,
                );
                if !scratch.alias_scratch.to_vp.is_empty() {
                    scratch.alias_scratch.to_vp.sort_unstable();
                    scratch.alias_scratch.to_vp.dedup();
                    scratch.alias_scratch.marked.clear();
                    let atok = g.next_pending_token();
                    for &ob in &scratch.alias_scratch.to_vp {
                        if !g.protected.contains(ob) && !g.pending_protect.contains(ob) {
                            g.begin_pending(ob, atok);
                            scratch.alias_scratch.marked.push(ob);
                        }
                    }
                    if !scratch.alias_scratch.marked.is_empty() {
                        drop(g);
                        protect_alias_runs_unlocked(
                            &scratch.alias_scratch.marked,
                            prof,
                            &vp_gate,
                            &mut scratch.vp_results,
                            &mut scratch.vp_active,
                        );
                        g = guard_lock_timed(s);
                        for &(ob, outcome) in scratch.vp_results.iter() {
                            if !g.take_pending(ob, atok) {
                                continue;
                            }
                            match outcome {
                                AliasVpOutcome::Protected => {
                                    g.protected.insert(ob);
                                }
                                AliasVpOutcome::Failed => {
                                    if !g.protected.contains(ob) {
                                        PROTECTED.clear(ob);
                                    }
                                    g.rest_for(ob, std::time::Duration::from_millis(50));
                                }
                                AliasVpOutcome::Cancelled => {
                                    if !g.protected.contains(ob) {
                                        PROTECTED.clear(ob);
                                    }
                                }
                            }
                        }
                    }
                    let mut failed_blocks = 0u64;
                    for &(parent, ob) in &scratch.alias_scratch.need_same {
                        if !g.protected.contains(ob)
                            || OPENING.has(ob)
                            || unsettled(parent, parent + 1)
                        {
                            failed_blocks += 1;
                            pending_clean_mask &= !(1u64 << (parent - word_base));
                            g.clean.remove(parent);
                        }
                    }
                    for &(parent, ob) in &scratch.alias_scratch.need_cross {
                        if !PROTECTED.has(ob)
                            || PENDING_PROTECT.has(ob)
                            || !ALIASED.has(ob)
                            || OPENING.has(ob)
                            || unsettled(parent, parent + 1)
                        {
                            failed_blocks += 1;
                            pending_clean_mask &= !(1u64 << (parent - word_base));
                            g.clean.remove(parent);
                        }
                    }
                    if prof && failed_blocks != 0 {
                        PCOV_PROF[4].fetch_add(failed_blocks, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                if let Some(t) = pc_t {
                    WPROF[10].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        let unsettled_now = OPENING.word(w) | TOLD.word(w);
        pending_clean_mask &= !unsettled_now;
        let settled_written = written_w & !unsettled_now;
        let took_beside = BESIDE.take_word_mask(w, settled_written);
        if took_beside != 0 {
            for bit in BitsOf(took_beside) {
                put_count(word_base + bit).store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        pending_clean_mask &= g.protected.word(w);
        if commit_inline {
            let jw_t = prof.then(std::time::Instant::now);
            let shard_now = next_asking();
            if HAS_PARTIAL.word(w) == 0 {
                WRITTEN_EPOCHS.swap_max_word_mask(w, written_w, shard_now);
            } else {
                for bit in BitsOf(written_w) {
                    note_global_page(word_base + bit, WHOLE, shard_now);
                }
            }
            advance_journal_committed(shard_now);
            max_committed = max_committed.max(shard_now);
            if let Some(t) = jw_t {
                WPROF[8].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            let busy_now = OPENING.word(w) | BESIDE.word(w) | TOLD.word(w);
            if pending_clean_mask != 0 {
                let cleanable = pending_clean_mask & g.protected.word(w) & !busy_now;
                if cleanable != 0 {
                    g.clean.insert_word_mask(w, cleanable);
                }
            }
            let clean_now = g.clean.word(w);
            if prot_cover_mask != 0 {
                pub_w |= clean_now & prot_cover_mask;
            }
            if need_mask != 0 {
                pub_w |= (clean_now | g.held.word(w)) & need_mask;
            }
            if pub_w != 0 {
                let ok_pub = pub_w & (clean_now | (g.absent.word(w) & g.held.word(w))) & !busy_now;
                if ok_pub != 0 {
                    PUBLISHED.set_word_mask(w, ok_pub);
                    let raced = ok_pub & (BESIDE.word(w) | OPENING.word(w) | TOLD.word(w));
                    if raced != 0 {
                        PUBLISHED.clear_word_mask(w, raced);
                    }
                }
            }
        } else {
            if pending_clean_mask != 0 {
                let busy_now = OPENING.word(w) | BESIDE.word(w) | TOLD.word(w);
                let cleanable = pending_clean_mask & g.protected.word(w) & !busy_now;
                if cleanable != 0 {
                    g.clean.insert_word_mask(w, cleanable);
                }
            }
            let clean_now = g.clean.word(w);
            if prot_cover_mask != 0 {
                pub_w |= clean_now & prot_cover_mask;
            }
            if need_mask != 0 {
                pub_w |= (clean_now | g.held.word(w)) & need_mask;
            }
            if pub_w != 0 {
                all_publishable.extend(BitsOf(pub_w).map(|bit| word_base + bit));
            }
        }
        drop(g);
        if !commit_inline {
            all_written.extend(BitsOf(written_w).map(|bit| word_base + bit));
        }
    }
    drop(vp_gate);
    (all_clean, max_committed)
}

fn guard_inner(start: usize, end: usize, commit_inline: bool) -> Option<(Vec<usize>, Vec<usize>, u64)> {
    if prof_refresh() {
        WPROF[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // (Blocks written through our view by the heap hooks are told first.)
    crate::heap_hooks::tell_watch();
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    let known = PROTECTED.has(first)
        || VIEW_BLOCKS.has(first)
        || {
            let g = guard_lock_timed(guard_shard(first));
            let hit = g.protected.contains(first) || g.absent.contains(first);
            if hit {
                VIEW_BLOCKS.set(first);
            }
            hit
        };
    if !known {
        if !is_view(start, end) {
            return None;
        }
        VIEW_BLOCKS.set(first);
    }
    install();
    let rest = rest();
    let mut all_written = Vec::new();
    let mut all_publishable = Vec::new();
    let mut scratch = GUARD_TLS.with_borrow_mut(std::mem::take);
    scratch.deferred.clear();
    let (all_clean, mut max_committed) = if unlocked_vp() && last > first && ((last - 1) >> STRIPE_SHIFT) > (first >> STRIPE_SHIFT) {
        guard_multistripe_unlocked(
            first,
            last,
            rest,
            commit_inline,
            &mut scratch,
            &mut all_written,
            &mut all_publishable,
        )
    } else {
        let mut max_c = 0u64;
        let mut clean_all = true;
        let mut cur = first;
        while cur < last {
            let w = cur >> STRIPE_SHIFT;
            let word_base = w << STRIPE_SHIFT;
            let to = (word_base + 64).min(last);
            let (clean, committed) = guard_stripe(
                w,
                cur,
                to,
                rest,
                commit_inline,
                &mut scratch.need,
                &mut scratch.deferred,
                &mut scratch.alias_scratch,
                &mut scratch.vp_results,
                &mut scratch.vp_active,
                &mut all_written,
                &mut all_publishable,
            );
            clean_all &= clean;
            max_c = max_c.max(committed);
            cur = to;
        }
        (clean_all, max_c)
    };
    if !scratch.deferred.is_empty() {
        let deferred_committed = finish_deferred_aliases(
            &mut scratch,
            rest,
            commit_inline,
            &mut all_publishable,
        );
        max_committed = max_committed.max(deferred_committed);
    }
    GUARD_TLS.with_borrow_mut(|slot| *slot = scratch);
    #[cfg(feature = "diagnostics")]
    {
        tally(if all_clean { 3 } else { 4 }, 1);
        crate::faultbook::note(crate::faultbook::What::Asked, first, last, all_written.len() as u64);
    }
    let _ = all_clean;
    let ret_now = if commit_inline {
        if max_committed != 0 {
            max_committed
        } else {
            next_asking()
        }
    } else {
        0
    };
    Some((all_written, all_publishable, ret_now))
}

/// Whether `[start, end)` is view memory. The title's views lie in
/// placeholders, mapped and unmapped block by block as it streams, so a
/// range can begin in a block that is not mapped right now: the first
/// pages of the range that are there decide. A range with nothing there
/// counts as a view (its blocks are noted absent, and looked at again when
/// the runtime maps them).
///
/// Looking at the first address only took such a range for "not a view":
/// its copy was marked not watched for good and copied whole at every
/// refresh, around its unmapped pages (run 54: 300 such ranges, 570 MB
/// copied a frame for them, 255 copies a frame reading around holes).
/// `VICTORY_GUARD_HOLES=0` looks at the first address only, as before.
fn is_view(start: usize, end: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    let mut at = start;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
        if n == 0 {
            return false;
        }
        if info.Type == MEM_MAPPED {
            return true;
        }
        // Committed memory that is no view (the title's heaps, ours).
        if info.State == MEM_COMMIT {
            return false;
        }
        // A hole (a placeholder, or free): on to what follows it.
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize);
        if next <= at || next >= end {
            return true;
        }
        at = next;
    }
}

/// Protects sorted `need` blocks inside one 64-block shard stripe, coalescing
/// each maximal contiguous dirty run into a single `VirtualProtect` call.
/// Same-shard and cross-shard alias coverage is handled in one unified
/// [`cover_in_shard_mask`] pass immediately after in [`guard_stripe`].
fn protect_needed_in_shard(
    g: &mut Guards,
    need: &[usize],
    soft: &[(usize, usize)],
) {
    let mut runs_buf = [(0usize, 0usize); 32];
    let mut run_count = 0usize;
    for &b in need {
        if run_count > 0 && runs_buf[run_count - 1].1 == b {
            runs_buf[run_count - 1].1 = b + 1;
        } else {
            runs_buf[run_count] = (b, b + 1);
            run_count += 1;
        }
    }
    let runs = &runs_buf[..run_count];
    // When lockless VEH faults (`unlocked()`) are enabled, an already-`g.protected`
    // block between two dirty runs may be concurrently opened by `open_unlocked`
    // without holding this shard lock; bridging `VirtualProtect(..., PAGE_READONLY)`
    // across it would re-protect a block whose fault just made it writable.
    // Protect each maximal contiguous `need` run directly (still coalescing all
    // adjacent dirty blocks into a single `VirtualProtect` call per run).
    let t = prof_refresh().then(std::time::Instant::now);
    for &(from, to) in runs {
        #[cfg(feature = "diagnostics")]
        crate::faultbook::note(crate::faultbook::What::Taken, from, to, 0);
        protect_here(g, from, to, soft);
    }
    if let Some(t) = t {
        WPROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Views of one page past which its views are not guarded together.
pub(crate) const MANY_VIEWS: usize = 64;

/// Diagnostics: blocks guarded together with their other views, blocks
/// opened because another view of theirs was written, and blocks opened
/// because a view of theirs was mapped; since the start.
#[cfg(feature = "diagnostics")]
pub(crate) static ALIASES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Executes `VirtualProtect(..., PAGE_READONLY)` for `need` blocks inside one
/// 4 MiB stripe strictly outside `GUARDS[shard]`, while caller holds
/// `GUARD_VP_GATE.read()` across Pass 1 -> VP -> Pass 2.
fn protect_runs_unlocked(
    word_base: usize,
    cur: usize,
    to: usize,
    need: &[usize],
    _vp_gate: &std::sync::RwLockReadGuard<'_, ()>,
) -> [VpOutcome; 64] {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    let mut outcomes = [VpOutcome::None; 64];
    let soft = soft_runs(cur * BLOCK, (to - cur) * BLOCK);
    let mut runs_buf = [(0usize, 0usize); 32];
    let mut run_count = 0usize;
    for &b in need {
        if !PENDING_PROTECT.any(b, b + 1) || block_left_alone(b) || OPENING.any(b, b + 1) || GPU_RESIDENT_BITS.has(b) {
            outcomes[b - word_base] = VpOutcome::Cancelled;
            continue;
        }
        if run_count > 0 && runs_buf[run_count - 1].1 == b {
            runs_buf[run_count - 1].1 = b + 1;
        } else {
            runs_buf[run_count] = (b, b + 1);
            run_count += 1;
        }
    }
    let set_ro = |from: usize, to: usize| {
        let mut old = 0;
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _vp = acquire_vp_permit();
        // SAFETY: title view memory; only its protection changes.
        let mut done = unsafe {
            VirtualProtect(
                (from * BLOCK) as *const _,
                (to - from) * BLOCK,
                PAGE_READONLY,
                &mut old,
            ) != 0
        };
        if done && !matches!(old, PAGE_READWRITE | PAGE_READONLY) {
            // SAFETY: restore unexpected non-view protection.
            unsafe { VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old) };
            done = false;
        }
        drop(_vp);
        #[cfg(feature = "diagnostics")]
        {
            tally(5, (to - from) as u64);
            tally(8, started.elapsed().as_nanos() as u64);
        }
        done
    };
    let in_books = |block: usize| soft.iter().any(|&(at, n)| at <= block * BLOCK && (block + 1) * BLOCK <= at + n);
    let t = prof_refresh().then(std::time::Instant::now);
    for &(from, to) in &runs_buf[..run_count] {
        #[cfg(feature = "diagnostics")]
        crate::faultbook::note(crate::faultbook::What::Taken, from, to, 0);
        PROTECTED.set_range(from, to);
        let any_soft = soft.iter().any(|&(at, n)| at < to * BLOCK && at + n > from * BLOCK);
        if !any_soft && set_ro(from, to) {
            for b in from..to {
                outcomes[b - word_base] = VpOutcome::Protected;
            }
            continue;
        }
        let mut uncommitted_until = from;
        let mut block = from;
        while block < to {
            if in_books(block) {
                let run_start = block;
                while block < to && in_books(block) {
                    outcomes[block - word_base] = VpOutcome::Soft;
                    block += 1;
                }
                SOFT_GUARDS[0].fetch_add((block - run_start) as u64, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            let run_start = block;
            while block < to && !in_books(block) {
                block += 1;
            }
            if block - run_start > 1 && run_start >= uncommitted_until && set_ro(run_start, block) {
                for b in run_start..block {
                    outcomes[b - word_base] = VpOutcome::Protected;
                }
                continue;
            }
            for b in run_start..block {
                if b >= uncommitted_until && set_ro(b, b + 1) {
                    outcomes[b - word_base] = VpOutcome::Protected;
                    continue;
                }
                PROTECTED.clear(b);
                if b >= uncommitted_until {
                    uncommitted_until = uncommitted_end(b);
                    #[cfg(feature = "diagnostics")]
                    tally(9, 1);
                }
                if b < uncommitted_until {
                    outcomes[b - word_base] = VpOutcome::Absent(placeholder(b));
                } else {
                    outcomes[b - word_base] = VpOutcome::Cancelled;
                }
            }
        }
    }
    if let Some(t) = t {
        WPROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    outcomes
}

/// Executes coalesced `VirtualProtect(..., PAGE_READONLY)` calls for sorted
/// alias blocks strictly outside `GUARDS[shard]`, while caller holds
/// `GUARD_VP_GATE.read()` across planning -> VP -> commit. Reuses `results`
/// and `active` scratch buffers (zero allocations).
fn protect_alias_runs_unlocked(
    blocks: &[usize],
    prof: bool,
    _vp_gate: &std::sync::RwLockReadGuard<'_, ()>,
    results: &mut Vec<(usize, AliasVpOutcome)>,
    active: &mut Vec<(usize, usize)>,
) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    results.clear();
    results.extend(blocks.iter().map(|&b| (b, AliasVpOutcome::Cancelled)));
    active.clear();
    for (idx, &b) in blocks.iter().enumerate() {
        if PENDING_PROTECT.has(b) && !block_left_alone(b) && !OPENING.has(b) && !GPU_RESIDENT_BITS.has(b) {
            active.push((b, idx));
        }
    }
    let protect_one = |b: usize| -> AliasVpOutcome {
        PROTECTED.set(b);
        let mut old = 0;
        let vp_t = prof.then(std::time::Instant::now);
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _vp = acquire_vp_permit();
        // SAFETY: title view memory; only its protection changes.
        let done = unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, PAGE_READONLY, &mut old) } != 0;
        if done && !matches!(old, PAGE_READWRITE | PAGE_READONLY) {
            // SAFETY: restore unexpected non-view protection.
            unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, old, &mut old) };
            drop(_vp);
            if let Some(t) = vp_t {
                PCOV_PROF[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                PCOV_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            {
                tally(5, 1);
                tally(8, started.elapsed().as_nanos() as u64);
            }
            PROTECTED.clear(b);
            return AliasVpOutcome::Failed;
        }
        drop(_vp);
        if let Some(t) = vp_t {
            PCOV_PROF[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PCOV_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(5, 1);
            tally(8, started.elapsed().as_nanos() as u64);
        }
        if done {
            #[cfg(feature = "diagnostics")]
            crate::faultbook::note(crate::faultbook::What::Alias, b, 0, 0);
            return AliasVpOutcome::Protected;
        }
        PROTECTED.clear(b);
        AliasVpOutcome::Failed
    };
    let mut i = 0;
    while i < active.len() {
        let run_start = i;
        let run_lo = active[i].0;
        let mut run_hi = run_lo + 1;
        i += 1;
        while i < active.len() && active[i].0 == run_hi {
            run_hi += 1;
            i += 1;
        }
        if run_hi == run_lo + 1 {
            results[active[run_start].1].1 = protect_one(run_lo);
            continue;
        }
        PROTECTED.set_range(run_lo, run_hi);
        let mut old = 0;
        let vp_t = prof.then(std::time::Instant::now);
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _vp = acquire_vp_permit();
        // SAFETY: contiguous title view memory; only its protection changes.
        let mut done = unsafe {
            VirtualProtect(
                (run_lo * BLOCK) as *const _,
                (run_hi - run_lo) * BLOCK,
                PAGE_READONLY,
                &mut old,
            ) != 0
        };
        if done && !matches!(old, PAGE_READWRITE | PAGE_READONLY) {
            // SAFETY: restore unexpected protection before per-block fallback.
            unsafe { VirtualProtect((run_lo * BLOCK) as *const _, (run_hi - run_lo) * BLOCK, old, &mut old) };
            done = false;
        }
        drop(_vp);
        if let Some(t) = vp_t {
            PCOV_PROF[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            PCOV_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(5, (run_hi - run_lo) as u64);
            tally(8, started.elapsed().as_nanos() as u64);
        }
        if done {
            for &(b, idx) in &active[run_start..i] {
                #[cfg(feature = "diagnostics")]
                crate::faultbook::note(crate::faultbook::What::Alias, b, 0, 0);
                let _ = b;
                results[idx].1 = AliasVpOutcome::Protected;
            }
            continue;
        }
        PROTECTED.clear_all(run_lo, run_hi);
        for &(b, idx) in &active[run_start..i] {
            results[idx].1 = protect_one(b);
        }
    }
}

/// Plans same-shard and cross-shard alias protection for one 4 MiB stripe
/// without executing any `VirtualProtect` syscalls while `g` is held.
fn cover_in_shard_plan(
    g: &mut Guards,
    shard: usize,
    word_base: usize,
    aliased_mask: u64,
    pending_clean_mask: &mut u64,
    deferred_aliases: &mut DeferredAliases,
    scratch: &mut AliasScratch,
) {
    let prof = prof_refresh();
    let mut visited = 0u64;
    let mut deferred = 0u64;
    let mut failed_blocks = 0u64;
    scratch.need_same.clear();
    scratch.need_cross.clear();
    scratch.to_vp.clear();
    let rest_dur = rest();
    let mut rem = aliased_mask;
    while rem != 0 {
        let lo = rem.trailing_zeros() as usize;
        let run_len = (rem >> lo).trailing_ones() as usize;
        let clear_mask = if run_len == 64 { u64::MAX } else { ((1u64 << run_len) - 1) << lo };
        rem &= !clear_mask;
        crate::inplace::for_each_alias_in(word_base + lo, word_base + lo + run_len, |block, all_views| {
            if !g.protected.contains(block) {
                return;
            }
            let self_page = block * BLOCK;
            let mut has_other = false;
            let mut has_cross = false;
            let mut need_cross_lock = false;
            for &other in all_views {
                if other == self_page {
                    continue;
                }
                has_other = true;
                let ob = other / BLOCK;
                if guard_shard(ob) != shard {
                    has_cross = true;
                    if !(PROTECTED.any(ob, ob + 1)
                        && !PENDING_PROTECT.any(ob, ob + 1)
                        && ALIASED.any(ob, ob + 1)
                        && !OPENING.any(ob, ob + 1))
                    {
                        need_cross_lock = true;
                    }
                }
            }
            if !has_other {
                return;
            }
            visited += 1;
            #[cfg(feature = "diagnostics")]
            ALIASES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            g.alias(block);
            if has_cross && (need_cross_lock || TOLD.has(block) || BESIDE.has(block)) {
                deferred += 1;
                *pending_clean_mask &= !(1u64 << (block - word_base));
                g.clean.remove(block);
                deferred_aliases.push(shard, block, self_page, all_views);
                return;
            }
            let mut covered = true;
            let parent_diff_ok = block_hot_diff_eligible(block) && alias_views_non_diff_free(all_views);
            for &other in all_views {
                if other == self_page {
                    continue;
                }
                let ob = other / BLOCK;
                if guard_shard(ob) == shard {
                    g.alias(ob);
                    if OPENING.any(ob, ob + 1) || g.pending_protect.contains(ob) {
                        covered = false;
                    } else if g.protected.contains(ob) {
                        // Track already-protected same-shard aliases too so we
                        // re-verify they didn't fault open while `g` is dropped
                        // for another alias in `to_vp`.
                        scratch.need_same.push((block, ob));
                    } else if g.left_alone(ob) {
                        covered = false;
                    } else if soft_block(ob) {
                        PROTECTED.set(ob);
                        g.protected.insert(ob);
                        SOFT_GUARDS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        scratch.need_same.push((block, ob));
                    } else if if parent_diff_ok { g.rests_for_diff(ob, rest_dur) } else { g.rests(ob, rest_dur) } {
                        covered = false;
                    } else {
                        if prof
                            && g.opened
                                .get(&ob)
                                .is_some_and(|&(at, _, _)| at.elapsed() < std::time::Duration::from_millis(100))
                        {
                            PCOV_PROF[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        scratch.need_same.push((block, ob));
                        scratch.to_vp.push(ob);
                    }
                } else {
                    scratch.need_cross.push((block, ob));
                }
            }
            if !covered {
                failed_blocks += 1;
                *pending_clean_mask &= !(1u64 << (block - word_base));
                g.clean.remove(block);
            }
        });
    }
    if prof {
        if visited != 0 {
            PCOV_PROF[0].fetch_add(visited, std::sync::atomic::Ordering::Relaxed);
        }
        if deferred != 0 {
            PCOV_PROF[3].fetch_add(deferred, std::sync::atomic::Ordering::Relaxed);
        }
        if failed_blocks != 0 {
            PCOV_PROF[4].fetch_add(failed_blocks, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Coalesced stripe-wide counterpart of [`cover_in_shard`]: collects all
/// unprotected same-shard aliases across every set bit in `aliased_mask` into
/// reusable `scratch` buffers, then issues sorted/coalesced `VirtualProtect`
/// calls once for the entire 4 MiB stripe.
fn cover_in_shard_mask(
    g: &mut Guards,
    shard: usize,
    word_base: usize,
    aliased_mask: u64,
    deferred_aliases: &mut DeferredAliases,
    scratch: &mut AliasScratch,
) -> bool {
    let mut all = true;
    let prof = prof_refresh();
    let mut visited = 0u64;
    let mut deferred = 0u64;
    let mut failed_blocks = 0u64;
    scratch.need_same.clear();
    scratch.need_cross.clear();
    scratch.to_vp.clear();
    let rest_dur = rest();
    let mut rem = aliased_mask;
    while rem != 0 {
        let lo = rem.trailing_zeros() as usize;
        let run_len = (rem >> lo).trailing_ones() as usize;
        let clear_mask = if run_len == 64 { u64::MAX } else { ((1u64 << run_len) - 1) << lo };
        rem &= !clear_mask;
        crate::inplace::for_each_alias_in(word_base + lo, word_base + lo + run_len, |block, all_views| {
            if !g.protected.contains(block) {
                return;
            }
            let self_page = block * BLOCK;
            let mut has_other = false;
            let mut has_cross = false;
            let mut need_cross_lock = false;
            for &other in all_views {
                if other == self_page {
                    continue;
                }
                has_other = true;
                let ob = other / BLOCK;
                if guard_shard(ob) != shard {
                    has_cross = true;
                    if !(PROTECTED.any(ob, ob + 1)
                        && !PENDING_PROTECT.any(ob, ob + 1)
                        && ALIASED.any(ob, ob + 1)
                        && !OPENING.any(ob, ob + 1))
                    {
                        need_cross_lock = true;
                    }
                }
            }
            if !has_other {
                return;
            }
            visited += 1;
            #[cfg(feature = "diagnostics")]
            ALIASES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            g.alias(block);
            if has_cross && (need_cross_lock || TOLD.has(block) || BESIDE.has(block)) {
                all = false;
                deferred += 1;
                g.clean.remove(block);
                deferred_aliases.push(shard, block, self_page, all_views);
                return;
            }
            let mut covered = true;
            let parent_diff_ok = block_hot_diff_eligible(block) && alias_views_non_diff_free(all_views);
            for &other in all_views {
                if other == self_page {
                    continue;
                }
                let ob = other / BLOCK;
                if guard_shard(ob) == shard {
                    g.alias(ob);
                    if OPENING.any(ob, ob + 1) {
                        covered = false;
                    } else if g.protected.contains(ob) {
                        // Already guarded in this shard.
                    } else if g.left_alone(ob) {
                        covered = false;
                    } else if soft_block(ob) {
                        PROTECTED.set(ob);
                        g.protected.insert(ob);
                        SOFT_GUARDS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else if if parent_diff_ok { g.rests_for_diff(ob, rest_dur) } else { g.rests(ob, rest_dur) } {
                        covered = false;
                    } else {
                        if prof
                            && g.opened
                                .get(&ob)
                                .is_some_and(|&(at, _, _)| at.elapsed() < std::time::Duration::from_millis(100))
                        {
                            PCOV_PROF[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        scratch.need_same.push((block, ob));
                        scratch.to_vp.push(ob);
                    }
                } else {
                    scratch.need_cross.push((block, ob));
                }
            }
            if !covered {
                all = false;
                failed_blocks += 1;
                g.clean.remove(block);
            }
        });
    }
    if !scratch.to_vp.is_empty() {
        scratch.to_vp.sort_unstable();
        scratch.to_vp.dedup();
        let mut i = 0;
        while i < scratch.to_vp.len() {
            let run_lo = scratch.to_vp[i];
            let mut run_hi = run_lo + 1;
            i += 1;
            while i < scratch.to_vp.len() && scratch.to_vp[i] == run_hi {
                run_hi += 1;
                i += 1;
            }
            protect_alias_run(g, run_lo, run_hi, prof);
        }
        for &(parent, ob) in &scratch.need_same {
            if !g.protected.contains(ob) {
                all = false;
                failed_blocks += 1;
                g.clean.remove(parent);
            }
        }
    }
    if prof {
        if visited != 0 {
            PCOV_PROF[0].fetch_add(visited, std::sync::atomic::Ordering::Relaxed);
        }
        if deferred != 0 {
            PCOV_PROF[3].fetch_add(deferred, std::sync::atomic::Ordering::Relaxed);
        }
        if failed_blocks != 0 {
            PCOV_PROF[4].fetch_add(failed_blocks, std::sync::atomic::Ordering::Relaxed);
        }
    }
    all
}

/// Coalesces a contiguous run `[from, to)` of unprotected same-shard aliases
/// into a single `VirtualProtect(PAGE_READONLY)` syscall, falling back per-block
/// via [`protect_alias`] if the batch call fails or hits non-RW/RO memory.
fn protect_alias_run(g: &mut Guards, from: usize, to: usize, prof: bool) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    if to <= from + 1 {
        if from < to {
            let vp_t = prof.then(std::time::Instant::now);
            let _ = protect_alias(g, from);
            if let Some(t) = vp_t {
                PCOV_PROF[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                PCOV_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        return;
    }
    (from..to).for_each(|b| PROTECTED.set(b));
    let mut old = 0;
    let vp_t = prof.then(std::time::Instant::now);
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: title view memory; only its protection changes.
    let done = unsafe {
        VirtualProtect(
            (from * BLOCK) as *const _,
            (to - from) * BLOCK,
            PAGE_READONLY,
            &mut old,
        ) != 0
    };
    if let Some(t) = vp_t {
        PCOV_PROF[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        PCOV_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(feature = "diagnostics")]
    {
        tally(5, (to - from) as u64);
        tally(8, started.elapsed().as_nanos() as u64);
    }
    if done && matches!(old, PAGE_READWRITE | PAGE_READONLY) {
        g.protected.insert_all(from..to);
        #[cfg(feature = "diagnostics")]
        for b in from..to {
            crate::faultbook::note(crate::faultbook::What::Alias, b, 0, 0);
        }
        return;
    }
    if done {
        // SAFETY: as above; restore unexpected protection before per-block fallback.
        unsafe { VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old) };
    }
    (from..to).for_each(|b| PROTECTED.clear(b));
    for b in from..to {
        let _ = protect_alias(g, b);
    }
}

/// Makes `block` read-only: another view of a page a copy is about to take
/// through its own, so that a write through this one faults too. It is not
/// noted clean: the copies of title memory at this view have not taken the
/// page ([`guard`] tells such a block as written, then notes it clean).
/// One that is clean stays so: had the page been written since its copies
/// took it, [`open`] would have opened it. Whether it is read-only now.
fn protect_alias(g: &mut Guards, block: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    g.alias(block);
    // (After its `ALIASED` bit: a fault that did not see that one is seen
    // here.) Being opened: writable, whatever the notes say.
    if OPENING.any(block, block + 1) {
        return false;
    }
    if g.protected.contains(block) {
        return true;
    }
    if g.left_alone(block) {
        return false;
    }
    // A view in the runtime's books alone ([`use_soft_views`]): nothing
    // writes through it before a fault makes it a mapping of the host's,
    // which opens it and every other view of its page
    // ([`title_memory_made_real`]). Guarded in the books, with no call to
    // the host, which has a placeholder there and would refuse: then the
    // view guarded with it was never clean and copied again at every asking
    // (run xw-lazy, `VICTORY_LAZY_VIEWS=1`: 2.4 to 3.4 GB of copies a frame,
    // 2 fps).
    if soft_block(block) {
        PROTECTED.set(block);
        g.protected.insert(block);
        SOFT_GUARDS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return true;
    }
    if g.rests(block, rest()) {
        return false;
    }
    // Ahead of the protection.
    PROTECTED.set(block);
    let mut old = 0;
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: title view memory; only its protection changes.
    let done = unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READONLY, &mut old) } != 0;
    #[cfg(feature = "diagnostics")]
    {
        tally(5, 1);
        tally(8, started.elapsed().as_nanos() as u64);
    }
    if done && matches!(old, PAGE_READWRITE | PAGE_READONLY) {
        g.protected.insert(block);
        #[cfg(feature = "diagnostics")]
        crate::faultbook::note(crate::faultbook::What::Alias, block, 0, 0);
        return true;
    }
    if done {
        // Not for us to guard: as it was.
        // SAFETY: as above.
        unsafe { VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old) };
    }
    PROTECTED.clear(block);
    // Back off 50 ms on failed `VirtualProtect` so unmapped/non-RW aliases do not
    // hammer the kernel VAD lock 38 times/frame (`a110b-diag`: fail=90/frame);
    // caller still leaves the parent block conservatively non-clean.
    g.rest_for(block, std::time::Duration::from_millis(50));
    false
}

/// [`protect`] for one range, without the other views of its pages.
fn protect_here(g: &mut Guards, from: usize, to: usize, soft: &[(usize, usize)]) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    let set = |from: usize, to: usize| {
        let mut old = 0;
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        // SAFETY: title view memory; only its protection changes.
        let mut done = unsafe {
            VirtualProtect(
                (from * BLOCK) as *const _,
                (to - from) * BLOCK,
                PAGE_READONLY,
                &mut old,
            ) != 0
        };
        if done && !matches!(old, PAGE_READWRITE | PAGE_READONLY) {
            // What is there is not for us to guard (code, or memory the
            // title protects itself): as it was.
            // SAFETY: as above.
            unsafe { VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old) };
            done = false;
        }
        #[cfg(feature = "diagnostics")]
        {
            tally(5, (to - from) as u64);
            tally(8, started.elapsed().as_nanos() as u64);
        }
        done
    };
    let note = |g: &mut Guards, from: usize, to: usize| {
        g.protected.insert_all(from..to);
        g.clean.insert_all(from..to);
        VIEW_BLOCKS.set_range(from, to);
        WATCHED_BLOCKS.clear_all(from, to);
    };
    // Ahead of the protection (`PROTECTED`).
    (from..to).for_each(|block| PROTECTED.set(block));
    // Views in the runtime's books alone ([`use_soft_views`]) are guarded
    // there: the host has a placeholder at their addresses, would refuse,
    // and the block would count as not there. Nothing writes through one
    // before a fault makes it real, which opens it
    // ([`title_memory_made_real`]).
    let any_soft = soft.iter().any(|&(at, n)| at < to * BLOCK && at + n > from * BLOCK);
    let in_books = |block: usize| soft.iter().any(|&(at, n)| at <= block * BLOCK && (block + 1) * BLOCK <= at + n);
    if !any_soft && set(from, to) {
        note(g, from, to);
        return;
    }
    let mut uncommitted_until = from;
    let mut block = from;
    while block < to {
        if in_books(block) {
            let run_start = block;
            while block < to && in_books(block) {
                block += 1;
            }
            note(g, run_start, block);
            SOFT_GUARDS[0].fetch_add((block - run_start) as u64, std::sync::atomic::Ordering::Relaxed);
            continue;
        }
        let run_start = block;
        while block < to && !in_books(block) {
            block += 1;
        }
        // Coalesce contiguous host-mapped blocks between soft views into one
        // `VirtualProtect` call; fall back per-block only when an uncommitted
        // hole lies inside the run.
        if block - run_start > 1 && run_start >= uncommitted_until && set(run_start, block) {
            note(g, run_start, block);
            continue;
        }
        for b in run_start..block {
            // (Not one question a block of a region that is not there.)
            if b >= uncommitted_until && set(b, b + 1) {
                note(g, b, b + 1);
                continue;
            }
            PROTECTED.clear(b);
            if b >= uncommitted_until {
                uncommitted_until = uncommitted_end(b);
                #[cfg(feature = "diagnostics")]
                tally(9, 1);
            }
            if b < uncommitted_until {
                g.absent.insert(b);
                if placeholder(b) {
                    g.held.insert(b);
                }
            }
        }
    }
}

/// The end (exclusive) of the whole uncommitted blocks starting at `block`.
fn uncommitted_end(block: usize) -> usize {
    use windows_sys::Win32::System::Memory::{
        MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery((block * BLOCK) as *const _, &mut info, size_of_val(&info)) };
    if n != 0 && matches!(info.State, MEM_RESERVE | MEM_FREE) {
        (info.BaseAddress as usize).saturating_add(info.RegionSize) / BLOCK
    } else {
        block
    }
}

/// Gives write access back to the guarded blocks of `[start, end)` across all
/// touched shards (plus any aliases) and notes them written; how many there were.
fn open_range(start: usize, end: usize, timed: bool) -> usize {
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    if first >= last {
        return 0;
    }
    if GPU_RESIDENT_BITS.any(first, last) {
        materialize_gpu_resident_range(start, end);
    }
    let _vp_gate = GUARD_VP_GATE.write().unwrap_or_else(|e| e.into_inner());
    let mut mask = shard_mask(first, last);
    if ALIASED.any(first, last) {
        for block in first..last {
            if ALIASED.any(block, block + 1) {
                for other in crate::inplace::pages_of(block * BLOCK) {
                    mask.set(guard_shard(other / BLOCK));
                }
            }
        }
    }
    loop {
        let mut set = GuardSet::lock(mask, timed);
        let mut missing = ShardMask::EMPTY;
        let mut cur = first;
        let mut blocks: Vec<usize> = Vec::new();
        let mut aliased: Vec<usize> = Vec::new();
        while cur < last {
            let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
            let g = set.shard(guard_shard(cur));
            blocks.extend(g.protected.range(cur..to));
            blocks.extend(g.pending_protect.range(cur..to));
            aliased.extend(g.aliased.range(cur..to));
            cur = to;
        }
        let mut alias_targets: Vec<(usize, Vec<usize>)> = Vec::new();
        for &block in &aliased {
            let others: Vec<usize> = crate::inplace::pages_of(block * BLOCK).into_iter().map(|p| p / BLOCK).collect();
            for &other in &others {
                let os = guard_shard(other);
                if !set.has(os) {
                    missing.set(os);
                }
            }
            alias_targets.push((block, others));
        }
        if !missing.is_empty() {
            drop(set);
            mask.union_with(missing);
            continue;
        }
        return open_in_set(&mut set, &blocks, alias_targets);
    }
}

/// Core of [`open_range`] once `set` holds every shard in `[first, last)` and
/// all of their alias targets.
fn open_in_set(
    set: &mut GuardSet,
    blocks: &[usize],
    alias_targets: Vec<(usize, Vec<usize>)>,
) -> usize {
    let here = blocks.len();
    for (block, others) in alias_targets {
        set.for_block_mut(block).unalias(block);
        for other in others {
            set.for_block_mut(other).clean.remove(other);
            PUBLISHED.clear(other);
        }
    }
    unguard_set(set, blocks);
    here
}

/// Gives write access back to `blocks`, guarded ones across shards held in `set`.
fn unguard_set(set: &mut GuardSet, blocks: &[usize]) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    if blocks.is_empty() {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // All of them before the first can be written: a write through one is a
    // write of the others' bytes.
    for &block in blocks {
        let g = set.for_block_mut(block);
        g.cancel_pending(block);
        g.protected.remove(block);
        g.clean.remove(block);
        PUBLISHED.clear(block);
    }
    let unguard_one = |block: usize| {
        let mut old = 0;
        // SAFETY: a block we made read-only.
        unsafe {
            if VirtualProtect((block * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old) != 0
                && !matches!(old, PAGE_READONLY | PAGE_READWRITE)
            {
                VirtualProtect((block * BLOCK) as *const _, BLOCK, old, &mut old);
            }
        }
        PROTECTED.clear(block);
    };
    // Coalesce contiguous guarded blocks into a single `VirtualProtect` per run
    // (mirroring `protect_here`), falling back to per-block calls when a run
    // crosses VirtualAlloc/view boundaries or encounters an unexpected protection.
    if blocks.len() == 1 {
        unguard_one(blocks[0]);
    } else {
        let mut sorted: Vec<usize> = blocks.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut i = 0;
        while i < sorted.len() {
            let from = sorted[i];
            let mut to = from + 1;
            i += 1;
            while i < sorted.len() && sorted[i] == to {
                to += 1;
                i += 1;
            }
            if to - from == 1 {
                unguard_one(from);
                continue;
            }
            let mut old = 0;
            // SAFETY: contiguous blocks we previously made read-only.
            let ok = unsafe {
                VirtualProtect(
                    (from * BLOCK) as *const _,
                    (to - from) * BLOCK,
                    PAGE_READWRITE,
                    &mut old,
                ) != 0
            };
            if ok && matches!(old, PAGE_READONLY | PAGE_READWRITE) {
                for block in from..to {
                    PROTECTED.clear(block);
                }
            } else {
                if ok {
                    // Restore unexpected protection on the range, then unguard block by block.
                    // SAFETY: as above.
                    unsafe {
                        VirtualProtect((from * BLOCK) as *const _, (to - from) * BLOCK, old, &mut old);
                    }
                }
                for block in from..to {
                    unguard_one(block);
                }
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    tally(8, started.elapsed().as_nanos() as u64);
}

/// Before our own write into title memory `[at, at + len)` through the
/// kernel (which does not fault into our handler): opens its guarded blocks.
/// The runtime calls it (as `kernel_will_write`) before the title's kernel
/// reads into its own memory.
pub fn writing(at: usize, len: usize) {
    // The length is the title's (`fread`'s size times count, saturated).
    let first = at / BLOCK;
    let last = at.saturating_add(len).div_ceil(BLOCK);
    open_cold_ww_range(first, last, true);
    if PROTECTED.any(first, last) || PENDING_PROTECT.any(first, last) {
        let opened = open_range(at, at.saturating_add(len), true);
        #[cfg(feature = "diagnostics")]
        {
            tally(6, opened as u64);
            crate::faultbook::note(crate::faultbook::What::Ours, first, last, opened as u64);
        }
        let _ = opened;
    }
    // A placed texture there changes with no descriptor written.
    crate::descriptor::host::remapped(at, len);
}

/// The kernel writes title memory `[at, at + len)` until what this returns
/// is dropped ([`kernel_writing`]).
pub struct KernelWrite(usize, usize);

/// The runtime is about to have the kernel write title memory
/// `[at, at + len)` (a file read): its guarded blocks are opened, as by
/// [`writing`], and no refresh guards them again before what this returns is
/// dropped, at the end of that call. One that did would make the kernel's
/// write fail (the kernel does not fault into our handler): a read cut
/// short, which the title takes for what the file holds.
pub fn kernel_writing(at: usize, len: usize) -> KernelWrite {
    // The kernel's write does not fault into the handler.
    materialize(at, len);
    let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    if len != 0 {
        // Publish `LEFT_ALONE` BEFORE opening so no concurrent refresh re-guards
        // blocks between `open_range` and returning.
        let mut la = LEFT_ALONE.write().unwrap_or_else(|e| e.into_inner());
        la.0.push((first, last));
        HAS_LEFT_ALONE.store(true, std::sync::atomic::Ordering::Release);
        drop(la);
        open_cold_ww_range(first, last, true);
    }
    open_range(at, at.saturating_add(len), true);
    if len != 0 {
        let mut cur = first;
        while cur < last {
            let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
            let mut g = guard_lock_timed(guard_shard(cur));
            let absent: Vec<usize> = g.absent.range(cur..to).collect();
            for block in absent {
                g.absent.remove(block);
                if g.held.remove(block) {
                    PUBLISHED.clear(block);
                }
            }
            cur = to;
        }
    }
    crate::descriptor::host::remapped(at, len);
    KernelWrite(first, if len == 0 { first } else { last })
}

impl Drop for KernelWrite {
    fn drop(&mut self) {
        if self.0 == self.1 {
            return;
        }
        let mut la = LEFT_ALONE.write().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = la.0.iter().position(|&r| r == (self.0, self.1)) {
            la.0.swap_remove(i);
        }
        if la.0.is_empty() && la.1.is_empty() {
            HAS_LEFT_ALONE.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

/// What `VICTORY_PAGE_WRITES` asks to be done with a write the guards do
/// not see once its bytes are there ([`title_memory_written`]), as bits:
/// 1, the guarded blocks under it are opened and count as written (host
/// copies of buffers and textures read through tables take them again);
/// 2, the placed textures picked by index that lie under it are due again;
/// 4, both also for reads to plain addresses when they have finished.
/// Unset or `guards`: bit 1 alone. `0`: nothing, counted only (the default
/// until run 199). `1`: bits 1 and 2. `slots`: bit 2 alone. `all`:
/// everything.
/// (Bit 1 by default: in every run 10,000 to 50,000 guarded blocks of host
/// copies lay under such writes and kept the bytes from before; runs 197
/// and 198 opened them, 9,766 and 10,796 blocks, with nothing worse for
/// it. Bit 2 makes texture slots due and is the one that flooded the
/// queue in an earlier form: still asked for by name.)
pub(crate) fn page_writes() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_PAGE_WRITES").as_deref().map(str::trim) {
        Ok("0") => 0,
        Ok("1") => 3,
        Ok("slots") => 2,
        Ok("all") => 7,
        _ => 1,
    })
}

/// Since the start: writes into physical pages through the runtime's own
/// views that landed at addresses the title has mapped (one for each run
/// of addresses); their bytes; guarded blocks that lay under them (host
/// copies that would otherwise keep the bytes from before); reads to
/// plain addresses that finished.
pub(crate) static WRITTEN: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The bytes of a write the guards do not see are there: title memory
/// `[at, at + len)`. `pages`: DirectStorage wrote them into physical pages
/// through a view of the runtime's own, and this is an address where the
/// title has those pages mapped (no title address faulted, nothing was
/// mapped or unmapped; the shortcut this file's header names). Otherwise a
/// read to a plain address has finished, of which [`writing`] was told
/// before it began.
///
/// Upstream's c75fdba does the same for its trackers (its `Writing` marks
/// the pages once more when dropped; page destinations are reported at
/// each address showing them). Here it is counted always and acted on as
/// [`page_writes`] says. Called without the runtime's page-table lock;
/// takes the guards' lock, then, alone, the lock of the ranges kept for
/// the texture pass.
pub fn title_memory_written(at: usize, len: usize, pages: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    if len == 0 {
        return;
    }
    let mode = page_writes();
    let end = at.saturating_add(len);
    if pages {
        WRITTEN[0].fetch_add(1, Relaxed);
        WRITTEN[1].fetch_add(len as u64, Relaxed);
    } else {
        WRITTEN[3].fetch_add(1, Relaxed);
        if mode & 4 == 0 {
            return;
        }
    }
    {
        let (first, last) = (at / BLOCK, end.div_ceil(BLOCK));
        let mut guarded = 0u64;
        if PROTECTED.any(first, last) || PENDING_PROTECT.any(first, last) {
            let mut cur = first;
            while cur < last {
                let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
                let g = guard_lock(guard_shard(cur));
                guarded += (g.protected.range(cur..to).count() + g.pending_protect.range(cur..to).count()) as u64;
                cur = to;
            }
        }
        if pages {
            WRITTEN[2].fetch_add(guarded, Relaxed);
        }
        if mode & 1 != 0 && guarded != 0 {
            open_range(at, end, false);
        }
    }
    // A placed texture there changed with no descriptor written.
    crate::descriptor::host::page_written(at, len);
}

/// The runtime mapped a view of the physical bytes `[offset, offset + len)`
/// of `section` (`crate::inplace::title_memory_view`): the view is
/// writable, so the same bytes guarded at another view must be checked
/// again - and are, the pages noted written, which also has the next check
/// guard the new view ([`cover`]).
pub(crate) fn views_mapped(section: usize, offset: u64, len: usize) {
    let ranges = crate::inplace::views_of_section(section, offset, len);
    if !ranges.iter().any(|&(at, n)| {
        let (first, last) = (at / BLOCK, (at + n).div_ceil(BLOCK));
        PROTECTED.any(first, last) || PENDING_PROTECT.any(first, last)
    }) {
        return;
    }
    let _vp_gate = GUARD_VP_GATE.write().unwrap_or_else(|e| e.into_inner());
    let mut mask = ShardMask::EMPTY;
    for &(at, n) in &ranges {
        mask.union_with(shard_mask(at / BLOCK, (at + n).div_ceil(BLOCK)));
    }
    let mut set = GuardSet::lock(mask, false);
    let mut blocks = Vec::new();
    for &(at, n) in &ranges {
        let (mut cur, last) = (at / BLOCK, (at + n).div_ceil(BLOCK));
        while cur < last {
            let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
            let g = set.shard(guard_shard(cur));
            blocks.extend(g.protected.range(cur..to));
            blocks.extend(g.pending_protect.range(cur..to));
            cur = to;
        }
    }
    #[cfg(feature = "diagnostics")]
    ALIASES[2].fetch_add(blocks.len() as u64, std::sync::atomic::Ordering::Relaxed);
    unguard_set(&mut set, &blocks);
}

/// The runtime is about to unmap a view of which it maps a part again at
/// once ([`title_memory_unmapping`] of all of it comes next): the title's
/// threads may write through that part before we are told of it
/// ([`views_mapped`]). What is guarded of its pages at other views is opened,
/// and not guarded again before the change is done ([`Remapping`]).
pub fn title_memory_splitting(at: usize, len: usize) {
    let others: Vec<usize> = elsewhere(at, len).into_iter().flat_map(|(_, others)| others).collect();
    if others.is_empty() {
        return;
    }
    if CHANGING.get().0 {
        CHANGING.set((true, true));
        let mut la = LEFT_ALONE.write().unwrap_or_else(|e| e.into_inner());
        for &other in &others {
            la.1.push((other / BLOCK, other / BLOCK + 1));
        }
        HAS_LEFT_ALONE.store(true, std::sync::atomic::Ordering::Release);
    }
    let mut mask = shard_mask(at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    for &other in &others {
        mask.set(guard_shard(other / BLOCK));
    }
    {
        let mut set = GuardSet::lock(mask, false);
        for &other in &others {
            set.for_block_mut(other / BLOCK).clean.remove(other / BLOCK);
            PUBLISHED.clear(other / BLOCK);
        }
    }
    open_range(at, at.saturating_add(len), false);
    for other in others {
        open_range(other, other + BLOCK, false);
    }
}

/// Held shared by a read of title memory in place, and alone by the runtime
/// while it changes what title memory shows.
///
/// The runtime does not change a mapping in one step. To unmap one page of
/// a view it unmaps the whole view and maps what stays again
/// (`xmem.rs` `unmap`), and a view it maps is a reservation until the next
/// call commits it (`map`, then `commit`). For that moment pages the title
/// never gave up are "reserved, never committed", and a thread reading
/// them in place takes an access violation: run 71 in `Layout::detile`,
/// run 74 in the hash before it, both under `Staging::refresh_now`, which
/// had asked whether the texture was all mapped and been told yes. Asking
/// cannot help; not changing the mapping while such a read is under way
/// does.
static MAPPING: std::sync::RwLock<()> = std::sync::RwLock::new(());

// (A module of this file's: `rangelock.rs` beside it.)
#[path = "rangelock.rs"]
pub(crate) mod rangelock;

/// The same, by range (`VICTORY_RANGE_LOCK=1`): a read waits only for a
/// change of mapping whose pages meet its own, and a change only for reads
/// that meet it. While a place streams in the runtime remaps title memory
/// most of the time, and with [`MAPPING`] every texture refresh waited
/// behind every remap and every remap behind the longest refresh (measured
/// in ScarlettPort, `docs/perf-transitions.md` there: up to 550 ms a frame
/// summed over threads at scene changes). Changes still come one at a time.
///
/// A change takes both [`MAPPING`] and this, so a read of either kind is
/// kept out whatever the switch says; a read takes the one the switch says.
static RANGES: rangelock::RangeLock = rangelock::RangeLock::new();

/// `VICTORY_RANGE_LOCK` (on by default; `=0` falls back to global [`MAPPING`]):
/// reads of title memory in place hold only their range ([`RANGES`]), preventing
/// streaming `xmem` remaps from starving `texback::land` and texture refreshes
/// (`p04-texback-xray` measured 45.8 thread-ms / 14.5 ms wall stalls under global
/// `MAPPING`; enabling range locking dropped `relay_gap` peak 13.6 -> 2.8 ms).
pub(crate) fn range_lock() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    // 0 not asked yet, 1 off, 2 on.
    match RANGE_LOCK.load(Relaxed) {
        0 => {
            let on = std::env::var_os("VICTORY_RANGE_LOCK").is_none_or(|v| v != "0");
            RANGE_LOCK.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        v => v == 2,
    }
}

static RANGE_LOCK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// [`range_lock`], for the runtime: whether a change of mapping may name
/// the ranges it changes ([`title_memory_remapping_of`]) to some use.
pub fn title_memory_by_range() -> bool {
    range_lock()
}

/// Turns [`range_lock`] on or off from here on (tests of other crates). Safe
/// at any time: a change keeps reads of both kinds out.
#[doc(hidden)]
pub fn set_range_lock(on: bool) {
    RANGE_LOCK.store(if on { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
}

/// What the runtime holds while it changes what title memory shows
/// ([`title_memory_remapping`]). (Fields drop after `drop`, in order: the
/// count of changes is even again before any read begins.)
pub struct Remapping(
    #[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>,
    #[allow(dead_code)] rangelock::RangeWrite<'static>,
);

impl Drop for Remapping {
    fn drop(&mut self) {
        // The change is done: what is there now may be guarded.
        if CHANGING.replace((false, false)).1 {
            let mut la = LEFT_ALONE.write().unwrap_or_else(|e| e.into_inner());
            la.1.clear();
            if la.0.is_empty() && la.1.is_empty() {
                HAS_LEFT_ALONE.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        CHANGES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// How often the runtime began or ended a change of what title memory
/// shows: odd while one is under way.
static CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// This thread holds [`Remapping`]; and put blocks in
    /// [`Guards::changing`].
    static CHANGING: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
}

/// For [`again_after_change`]: to be asked before what may fail.
pub(crate) fn changes() -> u64 {
    CHANGES.load(std::sync::atomic::Ordering::SeqCst)
}

/// `f` failed to read or write title memory, at some time since [`changes`]
/// said `since`. If the runtime changed a mapping in that time, the pages
/// may have been away for that moment only ([`MAPPING`]): again, when the
/// change is done. Whether `f` did it.
pub(crate) fn again_after_change(since: u64, mut f: impl FnMut() -> bool) -> bool {
    let mut since = since;
    for _ in 0..4 {
        let now = change_done();
        if now == since {
            return false;
        }
        since = now;
        if f() {
            return true;
        }
    }
    false
}

/// Returns when the change of a mapping that is under way, if one is, is
/// over (or has been going on for 2 ms): pages it took away for its moment
/// are back. Another may have begun.
pub(crate) fn change_over() {
    let now = changes();
    if now.is_multiple_of(2) {
        return;
    }
    let started = std::time::Instant::now();
    while changes() == now && started.elapsed().as_millis() < 2 {
        for _ in 0..50 {
            std::hint::spin_loop();
        }
    }
}

/// [`changes`], when no change is under way (or one has been for a second).
fn change_done() -> u64 {
    let mut tries = 0;
    let mut started = None;
    loop {
        let now = changes();
        if now.is_multiple_of(2) {
            return now;
        }
        tries += 1;
        if tries < 100 {
            std::hint::spin_loop();
            continue;
        }
        if started.get_or_insert_with(std::time::Instant::now).elapsed().as_secs() >= 1 {
            return now;
        }
        // SAFETY: gives the processor to another thread.
        unsafe { windows_sys::Win32::System::Threading::Sleep(u32::from(tries > 200)) };
    }
}

/// Faults of title threads that met a change of mapping and went on after
/// it ([`came_back`]).
static MET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A title thread's access to `at` (`write`: a write) faulted. Whether it
/// can be made now: if a change of mapping is under way, after it.
///
/// The console changes one page's mapping and no other's. Here the rest of
/// a view is unmapped and mapped again ([`MAPPING`]), and a title thread that
/// uses a page of it just then, which the title never gave up, faulted
/// ("reserved, never committed", or read-only for the moment between our
/// forgetting a guarded block and its unmapping). It waits here instead.
/// Memory that is not there with no change under way is not waited for.
fn came_back(at: usize, write: bool) -> bool {
    let there = || {
        if !write {
            return readable_view(at);
        }
        // (A refresh may have guarded the page that came back.)
        open_range(at, at + 1, false) != 0 || writable(at)
    };
    let before = changes();
    if there() || again_after_change(before, there) {
        MET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return true;
    }
    false
}

/// Whether `at` is in a committed page of a view that can be read.
fn readable_view(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0
        && info.State == MEM_COMMIT
        && info.Type == MEM_MAPPED
        && matches!(info.Protect, PAGE_READONLY | PAGE_READWRITE)
}

/// Title memory that could not be written with what was to go there (what a
/// shader wrote, a title's copy): counted, and said at the 1st, 2nd, 4th, 8th
/// and so on. A page the title unmapped loses nothing by it; a page that is
/// there does.
pub(crate) fn lost(what: &'static str, at: usize, len: usize) {
    static LOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = LOST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        let there = writable(at);
        tracing::warn!(n, what, at = format_args!("{at:#x}"), len, there, "title memory not written");
    }
}


/// The runtime is about to map, unmap or move physical pages of title
/// memory: until what it returns is dropped, no read of title memory in
/// place is under way and none begins ([`title_memory_reading`]). Taken
/// around the whole change, the unmapping and the mapping again.
pub fn title_memory_remapping() -> Remapping {
    title_memory_remapping_of(&[rangelock::ALL])
}

/// [`title_memory_remapping`] of the runtime's change of `ranges` (`(at,
/// len)`) alone: every page the change takes away for its moment, views it
/// unmaps and maps again in part included. With `VICTORY_RANGE_LOCK=1` only
/// reads that meet them wait.
pub fn title_memory_remapping_of(ranges: &[(usize, usize)]) -> Remapping {
    // For the title's own threads ([`came_back`]).
    install();
    let met = MET.load(std::sync::atomic::Ordering::Relaxed);
    if met != 0 {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if met >= 2 * SAID.load(std::sync::atomic::Ordering::Relaxed) {
            SAID.store(met, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(met, "accesses of title threads that waited for a change of mapping");
        }
    }
    let changing = MAPPING.write().unwrap_or_else(|e| e.into_inner());
    let ranges: Vec<rangelock::Range> = ranges.iter().map(|&(at, len)| rangelock::range(at, len)).collect();
    let alone = RANGES.write(&ranges);
    CHANGES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    CHANGING.set((true, false));
    Remapping(changing, alone)
}

/// What a read of title memory in place holds ([`title_memory_reading`]).
pub struct Reading(#[allow(dead_code)] Held);

enum Held {
    All(#[allow(dead_code)] std::sync::RwLockReadGuard<'static, ()>),
    Range(#[allow(dead_code)] rangelock::RangeRead<'static>),
}

/// For reading title memory in place: until what it returns is dropped,
/// the runtime changes no mapping, so memory found mapped stays mapped.
/// Not to be taken twice by one thread, nor held across anything that
/// maps title memory.
pub fn title_memory_reading() -> Reading {
    if range_lock() {
        return Reading(Held::Range(RANGES.read(rangelock::ALL)));
    }
    Reading(Held::All(MAPPING.read().unwrap_or_else(|e| e.into_inner())))
}

/// [`title_memory_reading`] for a read of `[at, at + len)` alone: with
/// `VICTORY_RANGE_LOCK=1` the runtime may change mappings elsewhere
/// meanwhile, so nothing outside the range may be read in place under it.
pub fn title_memory_reading_of(at: usize, len: usize) -> Reading {
    if range_lock() {
        return Reading(Held::Range(RANGES.read(rangelock::range(at, len))));
    }
    title_memory_reading()
}

/// [`title_memory_reading`] if it can be had at once: `None` while the
/// runtime changes a mapping (or waits to), for a caller that has another
/// way to read and would rather not wait.
pub fn title_memory_reading_now() -> Option<Reading> {
    if range_lock() {
        return RANGES.try_read(rangelock::ALL).map(|r| Reading(Held::Range(r)));
    }
    match MAPPING.try_read() {
        Ok(guard) => Some(Reading(Held::All(guard))),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(Reading(Held::All(e.into_inner()))),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// [`title_memory_reading_now`] of `[at, at + len)` alone, as
/// [`title_memory_reading_of`].
pub fn title_memory_reading_of_now(at: usize, len: usize) -> Option<Reading> {
    if range_lock() {
        return RANGES.try_read(rangelock::range(at, len)).map(|r| Reading(Held::Range(r)));
    }
    title_memory_reading_now()
}

/// The runtime mapped title memory `[at, at + len)`: what it shows is new,
/// so it is no longer guarded (nor known unmapped), and read-write.
///
/// The view is there before we are told of it, and a copy's refresh on
/// another thread may have guarded its blocks in between (it finds blocks
/// it knew absent committed, and holds [`GUARDS`], which we wait for).
/// Forgetting such a block and leaving it read-only would make the title's
/// next write to it an access violation nobody takes (`on_write` finds it
/// neither guarded nor writable) and a kernel read into it fail, so the
/// write access is given back.
pub fn title_memory_remapped(at: usize, len: usize) {
    // New view mappings do not revoke readability of already-cached ranges
    // (`title_memory_unmapping` and `title_memory_freed` invalidate `READABLE_CACHE`
    // before any unmap/free). Skipping redundant invalidation here prevents
    // open-world streaming from thrashing `hwrt`'s `readable_len` cache.
    crate::texback::remapped(at, len);
    clear_gpu_resident_range(at, at.saturating_add(len));
    title_memory_changed(at, len);
    open_range(at, at.saturating_add(len), false);
}

/// Monotonic generation bumped before any view unmap or title memory free
/// (`title_memory_unmapping`, `title_memory_freed`), letting caches such as
/// `card_steps::MappedPages` stay warm across submissions while immediately
/// invalidating whenever any address may become unreadable.
static UNMAP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
pub(crate) fn unmap_gen() -> u64 {
    UNMAP_GEN.load(std::sync::atomic::Ordering::Acquire)
}

/// The runtime is about to unmap title memory `[at, at + len)`: it is
/// nothing of ours any more. Its protection goes with it. Until the change
/// is done ([`Remapping`]) no refresh guards what is there: one that did
/// before the unmapping would leave the address guarded, clean and known by
/// its bits ([`PUBLISHED`]) with no view behind it.
pub fn title_memory_unmapping(at: usize, len: usize) {
    UNMAP_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    crate::host::note_title_memory_remapped(at, len);
    crate::hwrt::invalidate_readable_cache();
    crate::texback::remapped(at, len);
    if CHANGING.get().0 && len != 0 {
        CHANGING.set((true, true));
        let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
        let mut la = LEFT_ALONE.write().unwrap_or_else(|e| e.into_inner());
        match la.1.last_mut() {
            Some(before) if before.1 == first => before.1 = last,
            _ => la.1.push((first, last)),
        }
        HAS_LEFT_ALONE.store(true, std::sync::atomic::Ordering::Release);
    }
    title_memory_changed(at, len);
    let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    VIEW_BLOCKS.clear_all(first, last);
    WATCHED_BLOCKS.clear_all(first, last);
    clear_diff_blocks(first, last);
    forget_watched_regions(first, last);
    forget_gpu_resident_range(first, last);
    let _vp_gate = GUARD_VP_GATE.write().unwrap_or_else(|e| e.into_inner());
    forget_cold_ww_range(first, last, false);
    let mut cur = first;
    while cur < last {
        let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
        let mut g = guard_lock(guard_shard(cur));
        let blocks: Vec<usize> = g
            .protected
            .range(cur..to)
            .chain(g.pending_protect.range(cur..to))
            .collect();
        for block in blocks {
            g.cancel_pending(block);
            g.protected.remove(block);
            g.clean.remove(block);
            PUBLISHED.clear(block);
            PROTECTED.clear(block);
        }
        cur = to;
    }
}

/// The title is about to free or decommit memory of its own,
/// `[at, at + len)`, or with no length the whole allocation at `at`: what
/// was noted of its blocks (guarded, clean, absent) would be taken for true
/// of the next memory at the address.
pub fn title_memory_freed(at: usize, len: usize) {
    // MEM_RELEASE names the base but passes zero bytes. Resolve the live
    // reservation once, before VirtualFree. Testing only the first block
    // misses interior commits, and looking for a guard in all 256 shards
    // misses unguarded write-watch and diff state entirely.
    // https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualfree
    let limit = if len == 0 { allocation_end(at, at) } else { at.saturating_add(len) };
    let bytes = limit.saturating_sub(at);
    if bytes != 0 {
        crate::host::note_title_memory_remapped(at, bytes);
        crate::shadow::write_combined_freed(at, bytes);
        crate::shadow::gpu_readonly_freed(at, bytes);
        crate::shadow::gpu_resident_invalidate_range(at, limit);
        if crate::inplace::holds_any() {
            crate::inplace::title_memory_freeing(at, bytes);
        }
    }
    placeholders_freed(at, len);
    UNMAP_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    crate::hwrt::invalidate_readable_cache();
    if bytes != 0 {
        crate::hwrt::title_memory_freed(at, bytes);
    }
    if bytes == 0 {
        return;
    }
    let (first, end) = (at / BLOCK, limit.div_ceil(BLOCK).min(Bits::MAX_BLOCKS));
    if first >= end {
        return;
    }
    VIEW_BLOCKS.clear_all(first, end);
    WATCHED_BLOCKS.clear_all(first, end);
    forget_watched_regions(first, end);
    forget_gpu_resident_range(first, end);
    forget_cold_ww_range(first, end, true);
    // A partial decommit must not clear another live user's veto in a
    // shared block. Whole releases cover all blocks of this reservation.
    if len == 0 {
        clear_diff_blocks(first, end);
    } else {
        clear_diff_blocks(at.div_ceil(BLOCK), limit / BLOCK);
    }
    let mut cur = first;
    let mut must_open = false;
    while cur < end {
        let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(end);
        let mut g = guard_lock(guard_shard(cur));
        must_open |= g.protected.range(cur..to).next().is_some()
            || g.pending_protect.range(cur..to).next().is_some()
            || g.aliased.range(cur..to).next().is_some();
        let absent: Vec<usize> = g.absent.range(cur..to).collect();
        for block in absent {
            g.absent.remove(block);
            if g.held.remove(block) {
                PUBLISHED.clear(block);
            }
        }
        let foreign: Vec<usize> = g.foreign.range(cur..to).copied().collect();
        for block in foreign {
            g.foreign.remove(&block);
        }
        cur = to;
    }
    // Never take the protection gate while holding a shard lock. Publishers
    // already in Pass 1 (`VirtualProtect`) are recorded in `pending_protect`
    // and caught by `must_open`; unguarded releases skip `GUARD_VP_GATE.write()`.
    if must_open {
        open_range(at, end * BLOCK, false);
    }
}

/// The end of the allocation at `at`, if `inside` lies in it; else `at`.
fn allocation_end(at: usize, inside: usize) -> usize {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    let ask = |address: usize| {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(address as *const _, &mut info, size_of_val(&info)) };
        (n != 0 && info.AllocationBase as usize == at)
            .then(|| (info.BaseAddress as usize).saturating_add(info.RegionSize))
    };
    let mut end = at;
    let mut next = ask(inside.max(at));
    while let Some(to) = next {
        end = to;
        next = ask(to);
    }
    end
}

/// Tells what keeps track of what title memory shows; clears absent, foreign,
/// aliased, and hot-opened guard state across touched shards.
fn title_memory_changed(at: usize, len: usize) {
    // A placed texture there arrives, goes or changes with no descriptor written.
    crate::descriptor::host::remapped(at, len);
    // The views the runtime told us of there are no longer what it shows.
    crate::inplace::views_gone(at, len);
    // And nothing stays in place over it.
    crate::inplace::title_memory_freeing(at, len);
    let (first, last) = (at / BLOCK, at.saturating_add(len).div_ceil(BLOCK));
    VIEW_BLOCKS.clear_all(first, last);
    WATCHED_BLOCKS.clear_all(first, last);
    clear_diff_blocks(first, last);
    BESIDE.clear_all(first, last);
    let clear_hot = hot().is_some() || hot_diff().is_some() || cfg!(test);
    let mut cur = first;
    while cur < last {
        let to = (((cur >> STRIPE_SHIFT) + 1) << STRIPE_SHIFT).min(last);
        let mut g = guard_lock(guard_shard(cur));
        let absent: Vec<usize> = g.absent.range(cur..to).collect();
        for block in absent {
            g.absent.remove(block);
            if g.held.remove(block) {
                PUBLISHED.clear(block);
            }
        }
        let foreign: Vec<usize> = g.foreign.range(cur..to).copied().collect();
        for block in foreign {
            g.foreign.remove(&block);
        }
        let aliased: Vec<usize> = g.aliased.range(cur..to).collect();
        for block in aliased {
            g.unalias(block);
        }
        if clear_hot {
            g.opened.retain(|block, _| !(cur..to).contains(block));
        }
        cur = to;
    }
}

/// The runtime's way to make title memory it mapped only in its books
/// real (`xmem`, `VICTORY_LAZY_VIEWS=1`): `(address, bytes)` makes every
/// such view that overlaps the range a mapping of the host's, and says
/// whether there was one (and all of them could be made).
static LAZY_VIEWS: std::sync::OnceLock<fn(usize, usize) -> bool> = std::sync::OnceLock::new();

/// The runtime maps title memory lazily: views it tells of (as mapped, by
/// [`title_memory_remapped`] and `title_memory_view`) may be no mapping of
/// the host's until something touches them. `materialize` makes them one.
pub fn use_lazy_views(materialize: fn(usize, usize) -> bool) {
    let _ = LAZY_VIEWS.set(materialize);
}

/// Makes title memory `[at, at + len)` that the runtime mapped lazily a
/// mapping of the host's ([`use_lazy_views`]); whether any of it was lazy.
/// Called before every touch of title memory the fault handler below does
/// not see: reads and writes through the kernel, protection changes, and
/// questions to Windows about the pages. (A fault in title memory, the
/// title's or ours, comes to [`install`]'s handler, which asks first.)
pub(crate) fn materialize(at: usize, len: usize) -> bool {
    match soft() {
        Some(soft) => (soft.materialize)(at, len.max(1)),
        None => LAZY_VIEWS.get().is_some_and(|f| f(at, len.max(1))),
    }
}

/// What the runtime gives for the views it keeps in its books alone
/// (`xmem`, `VICTORY_SOFT_VIEWS`): title memory it tells of as mapped
/// ([`title_memory_remapped`], `title_memory_view`) where the host has a
/// placeholder and no view, until the title's CPU touches it.
///
/// With these the GPU side leaves such a view as it is where it can: it
/// reads its bytes from the pages ([`SoftViews::read`], `crate::host`'s
/// reads; a texture all or partly in such views is read through a copy),
/// takes it for committed (`crate::texture::committed`) and guards it in
/// the books ([`protect_here`], [`protect_alias`]: no protection change, no
/// question to the host). Whatever else touches one makes it a mapping of
/// the host's first: a fault, the title's or ours (the handler below), and
/// what that handler does not see ([`materialize`]: our writes through the
/// kernel, the kernel's writes the runtime announces).
pub struct SoftViews {
    /// `(address, bytes)`: makes every such view that overlaps the range a
    /// mapping of the host's; whether there was one and all could be made.
    pub materialize: fn(usize, usize) -> bool,
    /// The same for an access that faulted: `(address, the code's address)`.
    pub fault: fn(usize, usize) -> bool,
    /// `(address, to, bytes)`: if such a view holds `address`, copies its
    /// bytes from there on to `to`, to the view's end at most, and says
    /// `(true, bytes copied)`; else `(false, n)`: the next `n` bytes (up to
    /// `bytes`) are in no such view, and are read as other memory is.
    pub read: fn(usize, *mut u8, usize) -> (bool, usize),
    /// Like [`SoftViews::read`] when `to` lies in write-combined BAR memory:
    /// streams bytes using AVX2 non-temporal stores (`vmovntdq` + `sfence`).
    pub read_wc: fn(usize, *mut u8, usize) -> (bool, usize),
    /// `(address, bytes)`: the parts of the range such views show, in
    /// order, those that touch as one: `(address, bytes)`.
    pub runs: fn(usize, usize) -> Vec<(usize, usize)>,
}

static SOFT_VIEWS: std::sync::OnceLock<SoftViews> = std::sync::OnceLock::new();

/// The runtime keeps views in its books alone ([`SoftViews`]).
pub fn use_soft_views(hooks: SoftViews) {
    let _ = SOFT_VIEWS.set(hooks);
}

pub(crate) fn soft() -> Option<&'static SoftViews> {
    SOFT_VIEWS.get()
}

/// The parts of `[at, at + len)` that views in the runtime's books alone
/// show ([`SoftViews::runs`]); none without such views.
pub(crate) fn soft_runs(at: usize, len: usize) -> Vec<(usize, usize)> {
    match soft() {
        Some(soft) if len != 0 => (soft.runs)(at, len),
        _ => Vec::new(),
    }
}

/// Whether a view in the runtime's books alone shows all of `block`.
fn soft_block(block: usize) -> bool {
    soft_runs(block * BLOCK, BLOCK) == [(block * BLOCK, BLOCK)]
}

/// Since the start: blocks of views in the runtime's books alone guarded
/// there ([`protect_here`]), and such blocks guarded there as another view
/// of a page that is guarded ([`protect_alias`]).
static SOFT_GUARDS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// [`SOFT_GUARDS`], for the runtime's line about its views.
pub fn soft_view_guards() -> [u64; 2] {
    [0, 1].map(|i| SOFT_GUARDS[i].load(std::sync::atomic::Ordering::Relaxed))
}

/// The runtime made a view it had in its books alone a mapping of the
/// host's, read-write, at `[at, at + len)` ([`SoftViews`]): from now on the
/// title writes through it without a fault. What was guarded of it in the
/// books is opened, and with it every other view of its pages
/// ([`open`]): all of them count as written at the next asking. Called when
/// the view is there (as [`title_memory_remapped`] is), with the runtime's
/// lock on its views held.
pub fn title_memory_made_real(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    open_range(at, at.saturating_add(len), false);
}

/// Blocks currently kept GPU-resident (`PAGE_NOACCESS` on `BESIDE` section
/// views, `VICTORY_LAZY_BACK`): any CPU read or write faults into VEH
/// (`handle_gpu_resident_fault`), which serialises on `LAZY_LOCK[shard]`,
/// materialises the 64 KiB GPU piece through `inplace::beside_page` while the
/// title view(s) remain `PAGE_NOACCESS`, promotes the piece to `CPU_EAGER_SET`,
/// and restores `PAGE_READONLY` / `PAGE_READWRITE`.
static GPU_RESIDENT_BITS: Bits = Bits::new();

/// Per-shard mutexes serialising `PAGE_NOACCESS` marking, VEH materialisation,
/// and cleanup without ever contending with `GUARDS` or allocating on the heap.
static LAZY_LOCK: [std::sync::Mutex<()>; GUARD_SHARDS] =
    [const { std::sync::Mutex::new(()) }; GUARD_SHARDS];

static GPU_RESIDENT_EVER_MARKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

static GPU_RESIDENT_MATERIALIZER: std::sync::OnceLock<fn(usize)> = std::sync::OnceLock::new();

#[cfg(test)]
static TEST_GPU_RESIDENT_MATERIALIZER: std::sync::Mutex<Option<fn(usize)>> = std::sync::Mutex::new(None);

#[inline]
fn lazy_back_enabled() -> bool {
    crate::toggled!("VICTORY_LAZY_BACK")
}

/// Registers the host callback that DMA-fetches a GPU-resident 64 KiB block and
/// merges it through `crate::inplace::beside_page(block_va)` while all title
/// views of that physical page remain `PAGE_NOACCESS`.
pub(crate) fn set_gpu_resident_materializer(cb: fn(usize)) {
    let _ = GPU_RESIDENT_MATERIALIZER.set(cb);
}

#[inline]
fn run_gpu_resident_materializer(block_va: usize) {
    #[cfg(test)]
    {
        if let Some(cb) = *TEST_GPU_RESIDENT_MATERIALIZER.lock().unwrap_or_else(|e| e.into_inner()) {
            cb(block_va);
            return;
        }
    }
    if let Some(&cb) = GPU_RESIDENT_MATERIALIZER.get() {
        cb(block_va);
    }
}

/// Lock-free check whether `block_va`'s 64 KiB block is currently marked
/// GPU-resident (`PAGE_NOACCESS`).
#[inline]
pub(crate) fn is_gpu_resident(block_va: usize) -> bool {
    GPU_RESIDENT_BITS.has_acquire(block_va / BLOCK)
}

/// Stack-only collection of `aligned_va / BLOCK` plus any alias views of the
/// same physical page from `shown` (zero heap allocations, safe inside VEH).
#[inline]
fn collect_lazy_blocks(aligned_va: usize, shown: &[usize; 8]) -> ([usize; 9], usize) {
    let mut blocks = [0usize; 9];
    let mut count = 1usize;
    blocks[0] = aligned_va / BLOCK;
    for &va in shown {
        if va != 0 {
            let b = va / BLOCK;
            if !blocks[..count].contains(&b) {
                blocks[count] = b;
                count += 1;
            }
        }
    }
    (blocks, count)
}

/// Acquires unique `LAZY_LOCK` shards for `blocks` in ascending shard order
/// without heap allocation (deadlock-free and VEH-safe).
#[inline]
fn lock_lazy_shards(blocks: &[usize]) -> [Option<std::sync::MutexGuard<'static, ()>>; 9] {
    let mut shards = [usize::MAX; 9];
    let mut count = 0usize;
    for &b in blocks {
        let s = guard_shard(b);
        if !shards[..count].contains(&s) {
            shards[count] = s;
            count += 1;
        }
    }
    shards[..count].sort_unstable();
    let mut guards: [Option<std::sync::MutexGuard<'static, ()>>; 9] = [const { None }; 9];
    for i in 0..count {
        guards[i] = Some(LAZY_LOCK[shards[i]].lock().unwrap_or_else(|e| e.into_inner()));
    }
    guards
}

/// Marks the 64 KiB `BESIDE` section block at `block_va` (and all its alias
/// views) as GPU-resident (`PAGE_NOACCESS`). Returns `true` iff `block_va` is
/// now GPU-resident; performs 0 syscalls when already resident, and refuses
/// non-`BESIDE` pages (`inplace::beside_page(aligned).is_none()`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn mark_gpu_resident(block_va: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    if !lazy_back_enabled() {
        return false;
    }
    let block = block_va / BLOCK;
    let aligned = block * BLOCK;
    if GPU_RESIDENT_BITS.has_acquire(block) {
        return true;
    }
    let Some((_, shown)) = crate::inplace::beside_page(aligned) else {
        return false;
    };
    let (blocks, count) = collect_lazy_blocks(aligned, &shown);
    let _guards = lock_lazy_shards(&blocks[..count]);
    if GPU_RESIDENT_BITS.has(block) {
        return true;
    }
    install();
    GPU_RESIDENT_EVER_MARKED.store(true, std::sync::atomic::Ordering::Release);
    let mut prev_prots = [0u32; 9];
    for (applied, &b) in blocks[..count].iter().enumerate() {
        // Set the bit before `VirtualProtect` while holding `LAZY_LOCK`: any
        // concurrent CPU fault on `b` blocks on `LAZY_LOCK` and materialises
        // cleanly once we finish.
        GPU_RESIDENT_BITS.set(b);
        let mut old = 0u32;
        // SAFETY: verified `BESIDE` title section view; VEH handles any access.
        let ok = unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, PAGE_NOACCESS, &mut old) } != 0;
        if !ok || !matches!(old, PAGE_READWRITE | PAGE_READONLY | PAGE_NOACCESS) {
            if ok {
                // SAFETY: restore unexpected non-view protection.
                unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, old, &mut old) };
            }
            GPU_RESIDENT_BITS.clear(b);
            for j in 0..applied {
                let rb = blocks[j];
                let mut tmp = 0u32;
                // SAFETY: rolling back our own `PAGE_NOACCESS` on `rb`.
                unsafe { VirtualProtect((rb * BLOCK) as *const _, BLOCK, prev_prots[j], &mut tmp) };
                GPU_RESIDENT_BITS.clear(rb);
            }
            return false;
        }
        prev_prots[applied] = old;
    }
    true
}

/// Batch variant of [`mark_gpu_resident`]: filters `block_vas` to newly-resident
/// `BESIDE` section blocks (plus all their alias views), sorts and deduplicates
/// them, and coalesces contiguous 64 KiB runs into a single
/// `VirtualProtect(run_lo, run_len, PAGE_NOACCESS)` per run to prevent Windows
/// NT VAD-tree fragmentation. Returns the number of newly-protected blocks.
pub(crate) fn mark_gpu_resident_blocks(block_vas: &[usize]) -> usize {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    if !lazy_back_enabled() || block_vas.is_empty() {
        return 0;
    }
    let mut targets: Vec<usize> = Vec::new();
    for &va in block_vas {
        let block = va / BLOCK;
        if GPU_RESIDENT_BITS.has_acquire(block) {
            continue;
        }
        let aligned = block * BLOCK;
        let Some((_, shown)) = crate::inplace::beside_page(aligned) else {
            continue;
        };
        let (blocks, count) = collect_lazy_blocks(aligned, &shown);
        targets.extend_from_slice(&blocks[..count]);
    }
    if targets.is_empty() {
        return 0;
    }
    targets.sort_unstable();
    targets.dedup();
    install();
    GPU_RESIDENT_EVER_MARKED.store(true, std::sync::atomic::Ordering::Release);

    let mut newly_protected = 0usize;
    let mut i = 0usize;
    while i < targets.len() {
        let run_lo = targets[i];
        let mut run_hi = run_lo + 1;
        i += 1;
        // Coalesce contiguous 64 KiB blocks (cap at 64 blocks = 4 MiB per run so
        // each run locks at most 2 shards in ascending order).
        while i < targets.len() && targets[i] == run_hi && (run_hi - run_lo) < 64 {
            run_hi += 1;
            i += 1;
        }
        // Acquire unique `LAZY_LOCK` shards for `[run_lo, run_hi)` in ascending order.
        let s_lo = guard_shard(run_lo);
        let s_hi = guard_shard(run_hi - 1);
        let (_g0, _g1) = if s_lo == s_hi {
            (Some(LAZY_LOCK[s_lo].lock().unwrap_or_else(|e| e.into_inner())), None)
        } else if s_lo < s_hi {
            (
                Some(LAZY_LOCK[s_lo].lock().unwrap_or_else(|e| e.into_inner())),
                Some(LAZY_LOCK[s_hi].lock().unwrap_or_else(|e| e.into_inner())),
            )
        } else {
            (
                Some(LAZY_LOCK[s_hi].lock().unwrap_or_else(|e| e.into_inner())),
                Some(LAZY_LOCK[s_lo].lock().unwrap_or_else(|e| e.into_inner())),
            )
        };
        // Partition `[run_lo, run_hi)` into sub-runs of blocks not yet marked.
        let mut cur = run_lo;
        while cur < run_hi {
            while cur < run_hi && GPU_RESIDENT_BITS.has(cur) {
                cur += 1;
            }
            if cur >= run_hi {
                break;
            }
            let sub_lo = cur;
            while cur < run_hi && !GPU_RESIDENT_BITS.has(cur) {
                cur += 1;
            }
            let sub_hi = cur;
            for b in sub_lo..sub_hi {
                GPU_RESIDENT_BITS.set(b);
            }
            let mut old = 0u32;
            // SAFETY: verified contiguous `BESIDE` title section views; VEH handles any access.
            let ok = unsafe {
                VirtualProtect(
                    (sub_lo * BLOCK) as *const _,
                    (sub_hi - sub_lo) * BLOCK,
                    PAGE_NOACCESS,
                    &mut old,
                ) != 0
            };
            if ok && matches!(old, PAGE_READWRITE | PAGE_READONLY | PAGE_NOACCESS) {
                newly_protected += sub_hi - sub_lo;
            } else {
                if ok {
                    // SAFETY: restore unexpected non-view protection before per-block fallback.
                    unsafe {
                        VirtualProtect(
                            (sub_lo * BLOCK) as *const _,
                            (sub_hi - sub_lo) * BLOCK,
                            old,
                            &mut old,
                        );
                    }
                }
                for b in sub_lo..sub_hi {
                    let mut b_old = 0u32;
                    // SAFETY: verified `BESIDE` block; fallback per-block protection.
                    let b_ok = unsafe {
                        VirtualProtect((b * BLOCK) as *const _, BLOCK, PAGE_NOACCESS, &mut b_old) != 0
                    };
                    if b_ok && matches!(b_old, PAGE_READWRITE | PAGE_READONLY | PAGE_NOACCESS) {
                        newly_protected += 1;
                    } else {
                        if b_ok {
                            // SAFETY: restore unexpected non-view protection.
                            unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, b_old, &mut b_old) };
                        }
                        GPU_RESIDENT_BITS.clear(b);
                    }
                }
            }
        }
    }
    newly_protected
}

/// Restores protection on `blocks` (`PAGE_READONLY` if guarded/pending, else
/// `PAGE_READWRITE`) and clears `GPU_RESIDENT_BITS`. Caller holds `LAZY_LOCK`
/// for every shard in `blocks`.
#[inline]
fn unmask_lazy_blocks_locked(blocks: &[usize]) {
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};
    for &b in blocks {
        if GPU_RESIDENT_BITS.has(b) {
            let prot = if PROTECTED.has(b) || PENDING_PROTECT.has(b) {
                PAGE_READONLY
            } else {
                PAGE_READWRITE
            };
            let mut old = 0u32;
            // SAFETY: mapped `BESIDE` view previously marked `PAGE_NOACCESS` by us.
            unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, prot, &mut old) };
            GPU_RESIDENT_BITS.clear(b);
        }
    }
}

/// VEH handler for CPU read or write faults on GPU-resident `PAGE_NOACCESS`
/// blocks (including `safecopy` RIPs). Zero heap allocations.
fn handle_gpu_resident_fault(fault_addr: usize) -> bool {
    let block = fault_addr / BLOCK;
    if !GPU_RESIDENT_BITS.has_acquire(block) {
        return false;
    }
    let aligned = block * BLOCK;
    let shown = crate::inplace::beside_page(aligned).map_or([0usize; 8], |(_, s)| s);
    let (blocks, count) = collect_lazy_blocks(aligned, &shown);
    let _guards = lock_lazy_shards(&blocks[..count]);
    if !GPU_RESIDENT_BITS.has(block) {
        // Another thread already materialised and unmasked this block while we
        // waited on `LAZY_LOCK`; retry immediately with zero double-fault.
        return true;
    }
    // All alias views remain `PAGE_NOACCESS` throughout materialisation so no
    // concurrent thread can observe torn bytes.
    run_gpu_resident_materializer(aligned);
    unmask_lazy_blocks_locked(&blocks[..count]);
    true
}

/// Explicitly materialises any GPU-resident blocks in `[start, end)` before
/// direct host/kernel access (e.g. `ReadFile` / `open_range`).
pub(crate) fn materialize_gpu_resident_range(start: usize, end: usize) {
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    if first >= last || !GPU_RESIDENT_BITS.any(first, last) {
        return;
    }
    for b in first..last {
        if GPU_RESIDENT_BITS.has_acquire(b) {
            let _ = handle_gpu_resident_fault(b * BLOCK);
        }
    }
}

/// Clears GPU-resident state in `[start, end)` and restores normal protection
/// (`PAGE_READONLY` / `PAGE_READWRITE`) without invoking GPU readback (used
/// when memory is remapped or overwritten wholesale).
pub(crate) fn clear_gpu_resident_range(start: usize, end: usize) {
    let (first, last) = (start / BLOCK, end.div_ceil(BLOCK));
    if first >= last || !GPU_RESIDENT_BITS.any(first, last) {
        return;
    }
    for b in first..last {
        if GPU_RESIDENT_BITS.has_acquire(b) {
            let aligned = b * BLOCK;
            let shown = crate::inplace::beside_page(aligned).map_or([0usize; 8], |(_, s)| s);
            let (blocks, count) = collect_lazy_blocks(aligned, &shown);
            let _guards = lock_lazy_shards(&blocks[..count]);
            unmask_lazy_blocks_locked(&blocks[..count]);
        }
    }
}

/// Single-block convenience wrapper around [`clear_gpu_resident_range`].
#[allow(dead_code)]
pub(crate) fn clear_gpu_resident(block_va: usize) {
    let aligned = block_va / BLOCK * BLOCK;
    clear_gpu_resident_range(aligned, aligned.saturating_add(BLOCK));
}

/// Clears `GPU_RESIDENT_BITS` for `[first, last)` without touching page
/// protections (memory is about to be unmapped or freed).
fn forget_gpu_resident_range(first: usize, last: usize) {
    if first >= last || !GPU_RESIDENT_BITS.any(first, last) {
        return;
    }
    for b in first..last {
        if GPU_RESIDENT_BITS.has_acquire(b) {
            let _g = LAZY_LOCK[guard_shard(b)].lock().unwrap_or_else(|e| e.into_inner());
            GPU_RESIDENT_BITS.clear(b);
        }
    }
}

/// Registers the handler that takes writes to guarded blocks, once, ahead
/// of the crash reporter's.
pub(crate) fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_write(info: *mut EXCEPTION_POINTERS) -> i32 {
        let _fault = crate::timeline::span("a fault looked at");
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        const READ: usize = 0;
        const WRITE: usize = 1;
        // A fault of our own copies (`crate::safecopy`): whatever it is, if
        // it is not a block we guard, the copy fails and goes on from there.
        let is_write = r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 1
            && r.ExceptionInformation[0] == WRITE;
        let ours = crate::safecopy::failing_exit(r.ExceptionAddress as usize, is_write);
        // SAFETY: as above.
        let context = unsafe { (*info).ContextRecord };
        let fail = move |exit: usize| {
            // SAFETY: the context the system passes, to go on from.
            unsafe { (*context).Rip = exit as u64 };
            EXCEPTION_CONTINUE_EXECUTION
        };
        // Memory the runtime mapped lazily: mapped now, and the access is
        // made again (any access, the title's or ours).
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && match soft() {
                // (Counted by whose code it was: the title's own touch of a
                // view is what the books cannot spare it.)
                Some(soft) => (soft.fault)(r.ExceptionInformation[1], r.ExceptionAddress as usize),
                None => materialize(r.ExceptionInformation[1], 1),
            }
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Cold `MEM_WRITE_WATCH` block (`VICTORY_COLD_WW_GUARD`): reopen
        // `PAGE_READONLY` BEFORE `wcdemand::fault` so VEH registration order
        // never lets `wcdemand::fault` commit over a cold-guarded block without
        // clearing `COLD_WW_PROTECTED`.
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && r.ExceptionInformation[0] == WRITE
            && handle_cold_ww_fault(r.ExceptionInformation[1])
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Demand-committed write-combined heap: commit any read or write fault
        // inside the WC reservation BEFORE `safecopy`'s failing-exit redirect so
        // VEH registration order can never abort a copy of a just-freed buffer.
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && crate::wcdemand::fault(
                r.ExceptionInformation[0],
                r.ExceptionInformation[1],
                r.ExceptionAddress as usize,
            )
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        // Lazy GPU-resident `BESIDE` block (`VICTORY_LAZY_BACK`): materialise on
        // first CPU read OR write (including `safecopy` RIPs) BEFORE `safecopy`'s
        // failing-exit redirect.
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && (r.ExceptionInformation[0] == READ || r.ExceptionInformation[0] == WRITE)
            && handle_gpu_resident_fault(r.ExceptionInformation[1])
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || r.NumberParameters < 2
            || r.ExceptionInformation[0] != WRITE
        {
            return match ours {
                Some(_)
                    if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
                        && r.NumberParameters >= 2
                        && r.ExceptionInformation[0] == READ
                        && GPU_RESIDENT_EVER_MARKED.load(std::sync::atomic::Ordering::Acquire)
                        && came_back(r.ExceptionInformation[1], false) =>
                {
                    EXCEPTION_CONTINUE_EXECUTION
                }
                Some(exit) => fail(exit),
                None if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
                    && r.NumberParameters >= 2
                    && r.ExceptionInformation[0] == READ
                    && came_back(r.ExceptionInformation[1], false) =>
                {
                    EXCEPTION_CONTINUE_EXECUTION
                }
                None => EXCEPTION_CONTINUE_SEARCH,
            };
        }
        let at = r.ExceptionInformation[1];
        let block = at / BLOCK;
        // Descriptor heap hooks: the hooked view heap is written through its hooks
        // only; a write that faults on its guard is one they miss, and is traced
        // (`crate::heap_hooks`; its STRICT switch stops the process there).
        if PROTECTED.any(block, block + 1) {
            crate::heap_hooks::guard_fault(at, r.ExceptionAddress as usize, context);
        }
        if ours.is_none()
            && PROTECTED.any(block, block + 1)
            // SAFETY: the context the system passes, to go on from.
            && crate::titlewrite::store(unsafe { &mut *context }, at)
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        if PROTECTED.any(block, block + 1) {
            if open_unlocked(block) {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GuardFaults, 1);
                    crate::faultbook::note(crate::faultbook::What::Site, r.ExceptionAddress as usize, block, 0);
                }
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            // Another thread is opening it so: writable once that one's
            // change of protection is done, which its bit says (`OPEN_DONE`);
            // bounded fast spin without QPC/Instant syscalls, then yield up to
            // 2 ms while `VirtualProtect` completes.
            #[cfg(feature = "diagnostics")]
            let began = std::time::Instant::now();
            const MOST: u32 = 8;
            if matches!(
                wait_open_done(
                    || OPENING.any(block, block + 1),
                    || OPEN_DONE.any(block, block + 1),
                ),
                OpenWait::Done
            ) && ours.is_none()
                && again(at, MOST)
            {
                #[cfg(feature = "diagnostics")]
                crate::faultbook::note(
                    crate::faultbook::What::Open,
                    block,
                    began.elapsed().as_nanos() as usize,
                    0,
                );
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            #[cfg(feature = "diagnostics")]
            FAULTS[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // Another thread may have opened the block since this one faulted
        // (then nothing waits for the lock), and a copy may have guarded it
        // again since that (then it is ours again, not read-only for some
        // other reason).
        for n in 0..8 {
            // Guarded no more: opened, and settled, since this thread
            // faulted. The write is made again, once, before Windows is
            // asked.
            if !PROTECTED.any(block, block + 1)
                && ((n == 0 && ours.is_none() && again(at, 1)) || writable(at))
            {
                #[cfg(feature = "diagnostics")]
                crate::faultbook::note(crate::faultbook::What::Open, block, 0, 0);
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            #[cfg(feature = "diagnostics")]
            let began = std::time::Instant::now();
            // (Let go again before the next look: the runtime wants the
            // guards to end a change.)
            let opened = open_range(at, at + 1, false);
            if opened != 0 {
                guard_lock(guard_shard(block)).opened(block);
                #[cfg(feature = "diagnostics")]
                {
                    let waited = began.elapsed();
                    crate::copystat::add(crate::copystat::C::GuardFaults, 1);
                    let ns = waited.as_nanos().min(u128::from(u32::MAX)) as usize;
                    let held = (began.elapsed() - waited).as_nanos() as u64;
                    FAULTS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    FAULTS[1].fetch_add(ns as u64, std::sync::atomic::Ordering::Relaxed);
                    FAULTS[2].fetch_add(held, std::sync::atomic::Ordering::Relaxed);
                    crate::faultbook::note(crate::faultbook::What::Fault, block, opened << 32 | ns, held);
                    crate::faultbook::note(crate::faultbook::What::Site, r.ExceptionAddress as usize, block, 0);
                }
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            if !PROTECTED.any(block, block + 1) {
                if writable(at) {
                    return EXCEPTION_CONTINUE_EXECUTION;
                }
                if !PROTECTED.any(block, block + 1) {
                    break;
                }
            }
        }
        if writable(at) {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        match ours {
            Some(exit) => fail(exit),
            None if came_back(at, true) => EXCEPTION_CONTINUE_EXECUTION,
            None => EXCEPTION_CONTINUE_SEARCH,
        }
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler only touches our guard state and protections.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(on_write));
    });
}

/// The protection of the one page `at` lies in, where the system has that
/// page in memory (`None`: it has not, or would not say). (Ported from
/// `Leslie-d-a/VIctory-NVIDIA-HWRT` `be761f7c`, originally KyleS98/VIctory-Neo.)
/// `VICTORY_PAGE_ASK=0`: fall back to `VirtualQuery` over the whole region.
fn page_protection(at: usize) -> Option<u32> {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data, the address asked about in it.
    let mut info: PSAPI_WORKING_SET_EX_INFORMATION = unsafe { std::mem::zeroed() };
    info.VirtualAddress = at as *mut _;
    // SAFETY: our own process; an array of one record of that size.
    let ok = unsafe {
        K32QueryWorkingSetEx(GetCurrentProcess(), std::ptr::from_mut(&mut info).cast(), size_of_val(&info) as u32)
    } != 0;
    // SAFETY: every form of the answer is these bits.
    let flags = unsafe { info.VirtualAttributes.Flags };
    // Bit 0: the page is in memory; bits 4 to 14: its protection then.
    (ok && flags & 1 != 0).then_some(((flags >> 4) & 0x7ff) as u32)
}

/// Whether `at` is committed read-write memory now.
fn writable(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
    };
    if let Some(protection) = page_protection(at) {
        return protection == PAGE_READWRITE;
    }
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE
}

/// A runtime that keeps views in its books alone, for tests
/// ([`use_soft_views`]; one set of hooks for the whole test process).
#[cfg(test)]
#[path = "../tests/unit/watch/test_books.rs"]
pub(crate) mod test_books;

#[cfg(test)]
#[path = "../tests/unit/watch/parts_tests.rs"]
mod parts_tests;

#[cfg(test)]
#[path = "../tests/unit/watch.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/watch/mapping_tests.rs"]
mod mapping_tests;

#[cfg(test)]
#[path = "../tests/unit/watch/many_askers_tests.rs"]
mod many_askers_tests;

#[cfg(test)]
#[path = "../tests/unit/watch/ask_holds.rs"]
mod ask_holds;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenWait {
    Done,
    Cleared,
    TimedOut,
}

const OPEN_FAST_SPINS: usize = 8;
const OPEN_LONGEST_US: u128 = 2_000;

/// Waits for another thread's block opening (`OPENING` -> `OPEN_DONE`) with a
/// bounded QPC-free fast spin (`OPEN_FAST_SPINS` rounds of 64 pauses) before
/// yielding cooperatively up to `OPEN_LONGEST_US` microseconds, avoiding
/// cross-CCD contention and `Instant::now()` overhead in the hot loop.
fn wait_open_done(is_opening: impl FnMut() -> bool, is_done: impl FnMut() -> bool) -> OpenWait {
    wait_open_done_with(OPEN_FAST_SPINS, OPEN_LONGEST_US, is_opening, is_done)
}

fn wait_open_done_with(
    fast_spins: usize,
    longest_us: u128,
    mut is_opening: impl FnMut() -> bool,
    mut is_done: impl FnMut() -> bool,
) -> OpenWait {
    if !is_opening() {
        return OpenWait::Cleared;
    }
    if is_done() {
        return OpenWait::Done;
    }
    for _ in 0..fast_spins {
        for _ in 0..64 {
            std::hint::spin_loop();
        }
        if !is_opening() {
            return OpenWait::Cleared;
        }
        if is_done() {
            return OpenWait::Done;
        }
    }
    let began = std::time::Instant::now();
    loop {
        if !is_opening() {
            return OpenWait::Cleared;
        }
        if is_done() {
            return OpenWait::Done;
        }
        if began.elapsed().as_micros() >= longest_us {
            return OpenWait::TimedOut;
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
#[path = "../tests/unit/watch/blocks_all_tests.rs"]
mod blocks_all_tests;
