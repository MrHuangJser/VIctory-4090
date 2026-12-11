//! Deferred upload and recheck queue for bindless/indexed textures in host
//! descriptor heaps (`TextureQueue`, `DueBuckets`, `QueueMarks`, `QueueBatch`).
//!
//! Extracted cleanly from `descriptor/host.rs` (Phase 2 of
//! `docs/module-decomposition-plan.md`) with zero behaviour change.

use super::*;

/// Frames a write of a table's slot waits in the queue for the draw that
/// reads it, before the slot is taken for one shaders pick by index.
/// Frames as `crate::frame::current` counts them: in its opening cutscene
/// The title begins two or three of them per frame it presents
/// (435 begun in the 353 s of run 52's, for some 140 presented).
pub(super) const TABLED_GRACE: u64 = 8;

/// Frames for which a record copied into a slot a draw read through a
/// table is left to such a draw ([`HostHeap::copied_tabled`]).
pub(super) const COPIED_FRAMES: u32 = 8;

/// Frames a record copied into any other slot waits for one, before it is
/// taken for one shaders pick by index ([`HostHeap::copied_wait`]).
pub(super) const COPIED_GRACE: u64 = 4;

/// In [`HostHeap::tabled`]: a draw read the slot in that frame.
pub(super) const TABLED_READ: u32 = 1 << 31;

/// Whether a slot's table stamp ([`HostHeap::tabled`]: the frame a draw's
/// table last showed it, plus one, in 31 bits; 0 never) is later than frame
/// `cutoff`, seen from frame `frame`. A stamp without [`TABLED_READ`] counts
/// too (a table showed the slot; whether the shader read it then is not
/// known): the answer errs toward "used". For slot eviction
/// (`crate::resource::slot_evict`; memory stack by skornuta,
/// skornuta/victory-memory-stack 57fb136, GPL-3.0).
pub(crate) fn seen_since(stamp: u32, cutoff: u64, frame: u64) -> bool {
    let stamp = stamp & !TABLED_READ;
    if stamp == 0 {
        return false;
    }
    let mask = !TABLED_READ;
    let now = (frame as u32).wrapping_add(1) & mask;
    let cut = (cutoff as u32).wrapping_add(1) & mask;
    // Ages back from now, in the stamps' 31 bits.
    let age = now.wrapping_sub(stamp) & mask;
    let limit = now.wrapping_sub(cut) & mask;
    age < limit
}

/// Since the start: writes of texture views into slots that count as a
/// table's (due later), and slots that left the queue because a draw read
/// them through a table; of the latter, those a draw read again in the
/// frame of their first read ([`tabled_reread`]).
pub(crate) static TABLED_WRITES: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Whether slots draws read through tables leave the queue of textures
/// picked by index; `VICTORY_TABLED_TEXTURES=1` keeps them in it as
/// before.
pub(super) fn tabled_out() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLED_TEXTURES").is_none_or(|v| v != "1"))
}

/// Whether a table read of a slot the queue holds leaves it out also when
/// the slot was read through a table before in the same frame
/// (`VICTORY_TABLED_REREAD=1`; off: once a frame, as before).
///
/// A slot leaves the queue at its first table read of a frame only. The
/// title rewrites tables' slots while it records (a table per draw), so a
/// slot written after that read waits in the queue `TABLED_GRACE` frames
/// for a draw, and the draws that read it in the same frame do not take it
/// out: the pass takes it 8 frames later and finds it uploaded by those
/// draws, or nothing to do (17,000-58,000 slots in 5 s of a cutscene,
/// coolfox-20261126-223059; analysis 6.6). On, such a read takes it out
/// (asked by the queue's marks: needs `VICTORY_QUEUE_MARKS` on), and the
/// draw's gate for records it told of already (`Listed::tabled`) lets a
/// slot the queue holds through. Off by default: what a shader that picks
/// such a slot by index sees then comes from the draw's making of it, not
/// the pass's 8 frames later (a candidate of the flicker at scene loads,
/// analysis 6.12).
pub(crate) fn tabled_reread() -> bool {
    crate::prod_default!("VICTORY_TABLED_REREAD")
}

pub(super) type FastMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<crate::host::AddressHash>>;

/// Entry flag: the slot was uploaded whole and has a fingerprint in
/// [`TextureQueue::checked`] (`checked.2 != 0`).
pub(super) const FLAG_CHECKED: u8 = 1 << 0;
/// Entry flag: the slot was uploaded in part and has a mapped-bytes count
/// (`>= 1`) in [`TextureQueue::mapped`].
pub(super) const FLAG_MAPPED: u8 = 1 << 1;
/// Entry flag: a slot given up as streamed out whose memory came back
/// ([`TextureQueue::changed_soon`]): taken with the slots looked at before,
/// the first of a pass.
pub(super) const FLAG_SOON: u8 = 1 << 2;
/// Sentinel index in [`Due::again`] meaning the slot has no [`Checked`] entry.
pub(super) const NO_CHECKED: u32 = u32::MAX;

/// Hot per-slot record in [`TextureQueue::entries`]: packed to 32 bytes so
/// scanning the queue for due slots touches half as many cache lines, with
/// cold recheck/partial-mapped fields split into side maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    /// The frame from which the slot is due.
    pub(super) due: u64,
    /// The frame it was written in.
    pub(super) written: u64,
    /// Which write of the queue put it here: the pass hands it back with
    /// what it did, so a slot written again meanwhile stays as written.
    pub(super) write: u64,
    /// The title descriptor slot index.
    pub(super) index: u32,
    /// Looks in a row that found nothing to upload (its memory not mapped,
    /// or no more of it than at the last upload).
    pub(super) looks: u8,
    /// Bitmask of [`FLAG_CHECKED`], [`FLAG_MAPPED`] and [`FLAG_SOON`].
    pub(super) flags: u8,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 32);

/// Which title slots the queue of textures picked by index holds, readable
/// without its lock: for each slot the write number of its entry (0: none),
/// plus the queue's monotonic write counter and whether any slots are held
/// back for lack of card room. Changed only by the queue itself, under its
/// lock; read without it by the places that would change nothing if they took
/// it: a slot's record noted that takes out a slot the queue does not hold,
/// or keeps one it holds (`seen`); a table read or a stale view that takes
/// out a slot it does not hold. Whoever reads a mark while the queue changes
/// it sees the slot as it was just before or just after: as if it had taken
/// the lock a moment earlier or later, which it may always have done.
///
/// The recording threads, the heaps' records thread and the draws note
/// every slot record they make here: the line split by place (18ff932) says
/// how many of the lock's takings changed nothing, and how long everyone
/// waited for it (33-44 s of other threads in a run of 150 s before, against
/// 3.8-5.2 s of the pass: coolfox-20261126-232343, -233017).
/// `VICTORY_QUEUE_MARKS=0`: the lock is taken every time, as before.
#[derive(Default)]
pub(crate) struct QueueMarks {
    pub(super) slots: Box<[std::sync::atomic::AtomicU64]>,
    pub(super) writes: std::sync::atomic::AtomicU64,
    pub(super) has_held: std::sync::atomic::AtomicBool,
}

impl QueueMarks {
    pub(super) fn new(count: usize) -> Self {
        QueueMarks {
            slots: (0..count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
            writes: std::sync::atomic::AtomicU64::new(0),
            has_held: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Under the queue's lock: slot `index` holds the entry of write
    /// `write` (0: none).
    pub(super) fn set(&self, index: u32, write: u64) {
        if let Some(mark) = self.slots.get(index as usize) {
            mark.store(write, std::sync::atomic::Ordering::Release);
        }
    }

    /// The write of slot `index`'s entry (0: none); `None`: not known here
    /// (past the marks), the queue knows.
    pub(super) fn get(&self, index: u32) -> Option<u64> {
        Some(self.slots.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Under the queue's lock: records the latest write counter.
    pub(super) fn note_write(&self, write: u64) {
        self.writes.store(write, std::sync::atomic::Ordering::Release);
    }

    /// The queue's write counter, read without its lock.
    pub(super) fn writes(&self) -> u64 {
        self.writes.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Under the queue's lock: records whether any slots are held back.
    pub(super) fn set_held(&self, held: bool) {
        self.has_held.store(held, std::sync::atomic::Ordering::Release);
    }

    /// Whether any slots are currently held back for lack of card room.
    pub(super) fn has_held(&self) -> bool {
        self.has_held.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// The queue's lock was not taken at place `site` (`crate::descriptor::queue_site`), as
/// nothing would have changed: counted in `crate::descriptor::QUEUE_LOCK`, by the
/// thread in batches (these happen hundreds of thousands of times in five
/// seconds, on many threads at once).
pub(super) fn not_taken(site: usize) {
    use crate::descriptor::queue_site::COUNT;
    const BATCH: u32 = 64;
    thread_local! {
        static NOT_TAKEN: std::cell::Cell<[u32; COUNT]> = const { std::cell::Cell::new([0; COUNT]) };
    }
    NOT_TAKEN.with(|n| {
        let mut counts = n.get();
        counts[site] += 1;
        if counts[site] >= BATCH {
            crate::descriptor::QUEUE_LOCK[3][site].fetch_add(u64::from(counts[site]), std::sync::atomic::Ordering::Relaxed);
            counts[site] = 0;
        }
        n.set(counts);
    });
}

/// Whether a slot's record of a texture object the host renders to or writes
/// (a target, depth or unordered access texture: not `resource::title_fills`)
/// is queued for the pass over textures picked by index, as any texture
/// (`VICTORY_QUEUE_HOST_TEXTURES=0`: it is not; the slot leaves the queue as
/// a buffer view's would).
///
/// The pass takes such a slot and finds nothing to bring up to date: it
/// neither makes nor uploads anything for it, and takes it out
/// (`draw.rs` `heap_textures`, the first of its "nothing to bring up to
/// date"). The title writes such views into its tables' slots every frame,
/// so they are queued again and again, take the queue's lock, and stand
/// among the slots due (58,978 of 90,699 slots the pass took in 5 s of a
/// cutscene found nothing to do, coolfox-20261126-233017 18:02:23; the line
/// of 18ff932 says how many of those were such views). Off by default: the
/// slots due are fewer, so a pass reaches others sooner, the catch-up budget
/// (`VICTORY_TEXTURE_CATCHUP`, by the count due) starts less often, and a
/// bake's pass is asked less often (the queue's write count).
pub(crate) fn queue_host_textures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_QUEUE_HOST_TEXTURES").is_none_or(|v| v != "0")
        } else {
            std::env::var_os("VICTORY_QUEUE_HOST_TEXTURES").is_some_and(|v| v == "1")
        }
    })
}

/// Records of textures the host writes left out of the queue
/// ([`queue_host_textures`]) since the start, counted by each thread in
/// batches.
pub(crate) static HOST_TEXTURES_LEFT_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) fn host_texture_left_out() {
    const BATCH: u32 = 64;
    thread_local! {
        static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    N.with(|n| {
        let now = n.get() + 1;
        if now >= BATCH {
            HOST_TEXTURES_LEFT_OUT.fetch_add(u64::from(now), std::sync::atomic::Ordering::Relaxed);
            n.set(0);
        } else {
            n.set(now);
        }
    });
}

/// Whether [`TextureQueue`] indexes queued entries by their `due` frame in a
/// `BTreeMap<u64, Vec<Entry>>` with O(1)-maintained census counters
/// (`VICTORY_DUE_INDEX=1`; off by default: linear scan over `entries`).
///
/// Even with dense 32-byte [`Entry`] records, `collect_due_and_census` scans
/// every queued slot (25,000-33,000 entries, 800-1,060 KiB) under the queue
/// mutex on every pass, even when only a small subset has `due <= frame`.
/// Grouping the same 32-byte entries per `due` frame keeps each bucket
/// contiguous in cache while visiting only `due <= frame`.
///
/// A/B on RTX 3060 12 GB (1440p, release, same binary, warm cache, logs
/// 20261128-214143 vs 20261128-214522): `held taking the slots due` per 5 s
/// dropped from 75.0 ms median (72.8 mean, 100 max; 27-48 ms steady state) to
/// 41.0 ms median (38.2 mean, 60 max; 3-9 ms steady state); total queue-lock
/// wait dropped from 721.9 ms mean (1,120 max) to 593.3 ms (915 max); 3D
/// median/p95/longest frame times improved from 82.9/125.3/640.7 ms to
/// 77.8/108.9/268.7 ms (0 spikes >= 300 ms vs 2).
pub(crate) fn due_index() -> bool {
    crate::prod_default!("VICTORY_DUE_INDEX")
}

/// Which global census bucket (`c[2]`, `c[3]`, `c[5]`) an [`Entry`] contributes
/// to, independent of the query frame:
/// - `Some(0)` -> `c[2]` (waiting for memory: `!mapped && !again && looks > 0`)
/// - `Some(1)` -> `c[3]` (uploaded in part: `mapped`)
/// - `Some(2)` -> `c[5]` (uploaded whole, waiting for recheck: `!mapped && again`)
#[inline]
pub(super) fn entry_census_kind(e: &Entry) -> Option<usize> {
    if e.flags & FLAG_MAPPED != 0 {
        Some(1)
    } else if e.flags & FLAG_CHECKED != 0 {
        Some(2)
    } else if e.looks > 0 {
        Some(0)
    } else {
        None
    }
}

/// Per-`due`-frame bucketed storage for [`TextureQueue`] when
/// `VICTORY_DUE_INDEX=1`. Keeps 32-byte [`Entry`] values contiguous inside
/// each `due` frame bucket, with O(1) slot lookup and swap-remove via
/// `by_slot` and O(1)-maintained global census counters `[c[2], c[3], c[5]]`.
#[derive(Default)]
pub(super) struct DueBuckets {
    pub(super) by_due: std::collections::BTreeMap<u64, Vec<Entry>>,
    pub(super) by_slot: FastMap<u32, (u64, u32)>,
    pub(super) len: usize,
    pub(super) counts: [u64; 3],
    /// Recycled empty bucket buffer so steady-state frame buckets do not
    /// re-allocate on every frame advance.
    pub(super) spare: Option<Vec<Entry>>,
}

impl DueBuckets {
    pub(super) const MAX_SPARE_CAP: usize = 8192;

    #[inline]
    pub(super) fn add_count(&mut self, e: &Entry) {
        if let Some(k) = entry_census_kind(e) {
            self.counts[k] += 1;
        }
    }

    #[inline]
    pub(super) fn sub_count(&mut self, e: &Entry) {
        if let Some(k) = entry_census_kind(e) {
            self.counts[k] -= 1;
        }
    }

    pub(super) fn recycle_bucket(&mut self, mut bucket: Vec<Entry>) {
        if bucket.capacity() > 0 && bucket.capacity() <= Self::MAX_SPARE_CAP {
            bucket.clear();
            let replace = self.spare.as_ref().is_none_or(|cur| bucket.capacity() > cur.capacity());
            if replace {
                self.spare = Some(bucket);
            }
        }
    }

    pub(super) fn push_into_due(&mut self, due: u64, entry: Entry) {
        let index = entry.index;
        let spare = &mut self.spare;
        let bucket = self
            .by_due
            .entry(due)
            .or_insert_with(|| spare.take().unwrap_or_default());
        let pos = bucket.len() as u32;
        bucket.push(entry);
        self.by_slot.insert(index, (due, pos));
    }

    pub(super) fn remove_from_due(&mut self, due: u64, pos: u32) -> Entry {
        let bucket = self.by_due.get_mut(&due).expect("by_slot points to existing due bucket");
        let removed = bucket.swap_remove(pos as usize);
        if let Some(moved) = bucket.get(pos as usize) {
            self.by_slot.insert(moved.index, (due, pos));
        }
        if bucket.is_empty()
            && let Some(empty) = self.by_due.remove(&due)
        {
            self.recycle_bucket(empty);
        }
        removed
    }

    pub(super) fn entry(&self, index: u32) -> Option<&Entry> {
        let &(due, pos) = self.by_slot.get(&index)?;
        Some(&self.by_due.get(&due)?[pos as usize])
    }

    pub(super) fn contains(&self, index: u32) -> bool {
        self.by_slot.contains_key(&index)
    }

    pub(super) fn has_same(&self, index: u32, write: u64) -> bool {
        self.entry(index).is_some_and(|e| e.write == write)
    }

    /// Inserts or overwrites `entry` for `index`. Returns the previous entry's
    /// flags (`0` if newly inserted) so the caller can clear cold side maps.
    pub(super) fn put(&mut self, index: u32, entry: Entry) -> u8 {
        debug_assert_eq!(entry.index, index);
        if let Some(&(old_due, old_pos)) = self.by_slot.get(&index) {
            if old_due == entry.due {
                let old = {
                    let bucket = self.by_due.get_mut(&old_due).expect("by_slot points to due bucket");
                    std::mem::replace(&mut bucket[old_pos as usize], entry)
                };
                self.sub_count(&old);
                self.add_count(&entry);
                old.flags
            } else {
                let old = self.remove_from_due(old_due, old_pos);
                self.sub_count(&old);
                self.push_into_due(entry.due, entry);
                self.add_count(&entry);
                old.flags
            }
        } else {
            self.push_into_due(entry.due, entry);
            self.len += 1;
            self.add_count(&entry);
            0
        }
    }

    pub(super) fn take_out(&mut self, index: u32) -> Option<Entry> {
        let (due, pos) = self.by_slot.remove(&index)?;
        let removed = self.remove_from_due(due, pos);
        debug_assert_eq!(removed.index, index);
        self.len -= 1;
        self.sub_count(&removed);
        Some(removed)
    }

    /// Mutates slot `index` in place if its write matches `write`, keeping
    /// `counts` and its `by_due` bucket consistent if flags, `looks` or `due`
    /// changed. Returns whether the slot matched.
    pub(super) fn update_same(&mut self, index: u32, write: u64, f: impl FnOnce(&mut Entry)) -> bool {
        let Some(&(old_due, pos)) = self.by_slot.get(&index) else {
            return false;
        };
        let (old_kind, new_kind, new_due) = {
            let bucket = self.by_due.get_mut(&old_due).expect("by_slot points to due bucket");
            let e = &mut bucket[pos as usize];
            if e.write != write {
                return false;
            }
            let old_kind = entry_census_kind(e);
            f(e);
            (old_kind, entry_census_kind(e), e.due)
        };
        if old_kind != new_kind {
            if let Some(k) = old_kind {
                self.counts[k] -= 1;
            }
            if let Some(k) = new_kind {
                self.counts[k] += 1;
            }
        }
        if new_due != old_due {
            let moved = self.remove_from_due(old_due, pos);
            self.push_into_due(new_due, moved);
        }
        true
    }

    pub(super) fn collect_due_and_census(&self, frame: u64, checked_map: &FastMap<u32, Checked>, due: &mut Due) -> [u64; 6] {
        let mut c = [self.len as u64, 0, self.counts[0], self.counts[1], 0, self.counts[2]];
        for (_, bucket) in self.by_due.range(..=frame) {
            c[1] += bucket.len() as u64;
            for e in bucket {
                let mapped = e.flags & FLAG_MAPPED != 0;
                let again = e.flags & FLAG_CHECKED != 0;
                let soon = e.flags & FLAG_SOON != 0;
                if !again {
                    c[4] = c[4].max(frame.saturating_sub(e.written));
                }
                if again || mapped || soon {
                    let checked_pos = if again {
                        if let Some(&checked) = checked_map.get(&e.index) {
                            let pos = due.checked.len() as u32;
                            due.checked.push(checked);
                            pos
                        } else {
                            NO_CHECKED
                        }
                    } else {
                        NO_CHECKED
                    };
                    due.again.push((e.index, e.write, checked_pos));
                } else if e.looks > 0 {
                    due.away.push((e.index, e.write));
                } else {
                    due.fresh.push((e.index, e.write));
                }
            }
        }
        c
    }

    pub(super) fn census(&self, frame: u64) -> [u64; 6] {
        let mut c = [self.len as u64, 0, self.counts[0], self.counts[1], 0, self.counts[2]];
        for (_, bucket) in self.by_due.range(..=frame) {
            c[1] += bucket.len() as u64;
            for e in bucket {
                if e.flags & FLAG_CHECKED == 0 {
                    c[4] = c[4].max(frame.saturating_sub(e.written));
                }
            }
        }
        c
    }

    pub(super) fn all_due(&self, frame: u64) -> Vec<(u32, bool)> {
        let mut out = Vec::new();
        for (_, bucket) in self.by_due.range(..=frame) {
            out.reserve(bucket.len());
            for e in bucket {
                out.push((e.index, e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0));
            }
        }
        out
    }
}

/// The queue of title slots whose texture view waits to be brought up to
/// date for shaders that pick textures by index: which are due, and in
/// which order (no host heap needed, so it is tested without one).
///
/// Dense `entries` + `by_slot` index keeps full-queue scans contiguous in
/// cache and slot updates O(1); cold recheck and partial-mapped metadata live
/// in side maps keyed by slot and guarded by entry flags. When
/// `VICTORY_DUE_INDEX=1`, entries instead live in `due_buckets` grouped by
/// their `due` frame so `collect_due_and_census` visits only `due <= frame`.
#[derive(Default)]
pub(crate) struct TextureQueue {
    /// Dense 32-byte hot entries; `by_slot[index] == pos` iff
    /// `entries[pos].index == index` (used when `due_buckets` is `None`).
    pub(super) entries: Vec<Entry>,
    pub(super) by_slot: FastMap<u32, u32>,
    /// Opt-in per-`due`-frame indexed storage (`VICTORY_DUE_INDEX=1`).
    pub(super) due_buckets: Option<DueBuckets>,
    /// Cold metadata for slots uploaded whole and waiting for a look again;
    /// contains `index` iff the entry's [`FLAG_CHECKED`] bit is set (`c.2 != 0`).
    pub(super) checked: FastMap<u32, Checked>,
    /// Cold metadata for slots uploaded in part (`>= 1` mapped bytes);
    /// contains `index` iff the entry's [`FLAG_MAPPED`] bit is set.
    pub(super) mapped: FastMap<u32, u64>,
    /// Slots held back because the card had no room for the host copy
    /// they need ([`TextureQueue::hold`]), each with the write it was
    /// held as.
    pub(super) held: FastMap<u32, u64>,
    pub(super) writes: u64,
    /// What the queue holds, for reading without the lock (the host heap
    /// keeps the same; none in tests made without a heap).
    pub(super) marks: std::sync::Arc<QueueMarks>,
}

impl TextureQueue {
    /// An empty queue whose marks are `marks` (default flat storage).
    #[cfg(test)]
    pub(super) fn with_marks(marks: std::sync::Arc<QueueMarks>) -> Self {
        Self::with_marks_and_index(marks, false)
    }

    /// An empty queue whose marks are `marks`, optionally indexed by `due`
    /// frame (`VICTORY_DUE_INDEX=1`).
    pub(super) fn with_marks_and_index(marks: std::sync::Arc<QueueMarks>, indexed: bool) -> Self {
        TextureQueue {
            marks,
            due_buckets: indexed.then(DueBuckets::default),
            ..Default::default()
        }
    }

    pub(super) fn entry(&self, index: u32) -> Option<&Entry> {
        if let Some(buckets) = &self.due_buckets {
            return buckets.entry(index);
        }
        let &pos = self.by_slot.get(&index)?;
        Some(&self.entries[pos as usize])
    }

    pub(super) fn contains(&self, index: u32) -> bool {
        if let Some(buckets) = &self.due_buckets {
            buckets.contains(index)
        } else {
            self.by_slot.contains_key(&index)
        }
    }

    /// Slot `index` holds fresh `entry` (`flags == 0`) now.
    pub(super) fn put(&mut self, index: u32, entry: Entry) {
        debug_assert_eq!(entry.index, index);
        debug_assert_eq!(entry.flags, 0);
        self.marks.set(index, entry.write);
        if let Some(buckets) = &mut self.due_buckets {
            let old_flags = buckets.put(index, entry);
            if old_flags & FLAG_CHECKED != 0 {
                self.checked.remove(&index);
            }
            if old_flags & FLAG_MAPPED != 0 {
                self.mapped.remove(&index);
            }
            return;
        }
        if let Some(&pos) = self.by_slot.get(&index) {
            let slot = &mut self.entries[pos as usize];
            let old_flags = slot.flags;
            *slot = entry;
            if old_flags & FLAG_CHECKED != 0 {
                self.checked.remove(&index);
            }
            if old_flags & FLAG_MAPPED != 0 {
                self.mapped.remove(&index);
            }
        } else {
            let pos = self.entries.len() as u32;
            self.entries.push(entry);
            self.by_slot.insert(index, pos);
        }
    }

    /// Slot `index` leaves the queue; whether it was there.
    pub(super) fn take_out(&mut self, index: u32) -> bool {
        let removed = if let Some(buckets) = &mut self.due_buckets {
            let Some(removed) = buckets.take_out(index) else {
                return false;
            };
            removed
        } else {
            let Some(pos) = self.by_slot.remove(&index) else {
                return false;
            };
            let removed = self.entries.swap_remove(pos as usize);
            debug_assert_eq!(removed.index, index);
            if let Some(moved) = self.entries.get(pos as usize) {
                self.by_slot.insert(moved.index, pos);
            }
            removed
        };
        if removed.flags & FLAG_CHECKED != 0 {
            self.checked.remove(&index);
        }
        if removed.flags & FLAG_MAPPED != 0 {
            self.mapped.remove(&index);
        }
        self.marks.set(index, 0);
        true
    }

    /// A texture view was written into slot `index` in `frame`, due from
    /// frame `due`. `seen`: it was not written, a draw or the pass made
    /// the host slot from a view the queue may hold already, which then
    /// stays as it is.
    pub(super) fn written(&mut self, index: u32, frame: u64, due: u64, seen: bool) {
        let _ = self.written_returning(index, frame, due, seen);
    }

    pub(super) fn written_returning(&mut self, index: u32, frame: u64, due: u64, seen: bool) -> Option<u64> {
        if seen && self.contains(index) {
            return None;
        }
        self.writes += 1;
        let write = self.writes;
        self.marks.note_write(write);
        self.put(index, Entry { due, written: frame, write, index, looks: 0, flags: 0 });
        Some(write)
    }

    pub(super) fn remove(&mut self, index: u32) {
        self.take_out(index);
    }

    /// Up to `max` slots due at `frame`, each with its write number, in
    /// the order to serve them:
    /// - first the ones looked at before (their memory was not mapped, or
    ///   only part of it): the look is a query, and memory that has
    ///   arrived since is what the title streamed in last;
    /// - then the others, the newest write first and the oldest next, in
    ///   turns: slot order served the low slots of a backlog of
    ///   25,000-40,000 while the textures of the shot on screen waited
    ///   (run 52: 98% of the drawn pixels had no colour texture in the
    ///   first 3D frames).
    #[cfg(test)]
    pub(super) fn due(&self, frame: u64, max: usize) -> Vec<(u32, u64)> {
        let (due, _) = self.due_and_census(frame);
        due.order(max)
    }

    /// [`TextureQueue::due`]'s slots, not in order yet, and
    /// [`TextureQueue::census`], in one look at every slot: what the queue's
    /// lock is held for. The order is made after it is let go
    /// ([`Due::ordered`]). Ordered under the lock, the queue of some 40,000
    /// slots in the first gameplay area kept it 1-5 ms a pass, and the
    /// title's recording threads, whose every descriptor copy notes its slot
    /// here, waited that long behind it (run timeline, 2026-11-26).
    pub(super) fn collect_due_and_census(&self, frame: u64, due: &mut Due) -> [u64; 6] {
        if let Some(buckets) = &self.due_buckets {
            return buckets.collect_due_and_census(frame, &self.checked, due);
        }
        let mut c = [self.entries.len() as u64, 0, 0, 0, 0, 0];
        for e in &self.entries {
            let mapped = e.flags & FLAG_MAPPED != 0;
            let again = e.flags & FLAG_CHECKED != 0;
            if mapped {
                c[3] += 1;
            } else if again {
                c[5] += 1;
            } else if e.looks > 0 {
                c[2] += 1;
            }
            let sampled_wake = e.due > frame
                && self.held.get(&e.index) == Some(&e.write)
                && crate::sampled::sampled_lately(e.index, 24) == Some(true);
            if e.due <= frame || sampled_wake {
                c[1] += 1;
                if !again {
                    c[4] = c[4].max(frame.saturating_sub(e.written));
                }
                if again || mapped || e.flags & FLAG_SOON != 0 {
                    // (Only these can wait for a look again: `recheck`
                    // leaves a look, `partly` some bytes mapped; and slots
                    // given up as streamed out go first when they come back.)
                    let checked_pos = if again {
                        if let Some(&checked) = self.checked.get(&e.index) {
                            let pos = due.checked.len() as u32;
                            due.checked.push(checked);
                            pos
                        } else {
                            NO_CHECKED
                        }
                    } else {
                        NO_CHECKED
                    };
                    due.again.push((e.index, e.write, checked_pos));
                } else if e.looks > 0 {
                    due.away.push((e.index, e.write));
                } else {
                    due.fresh.push((e.index, e.write));
                }
            }
        }
        c
    }

    #[cfg(test)]
    pub(super) fn due_and_census(&self, frame: u64) -> (Due, [u64; 6]) {
        let mut due = Due::default();
        let c = self.collect_due_and_census(frame, &mut due);
        (due, c)
    }

    /// Every queued slot due at `frame`, and whether it was already uploaded
    /// (in part, or whole and waiting for another look).
    pub(super) fn all_due(&self, frame: u64) -> Vec<(u32, bool)> {
        if let Some(buckets) = &self.due_buckets {
            return buckets.all_due(frame);
        }
        self.entries
            .iter()
            .filter(|e| e.due <= frame)
            .map(|e| (e.index, e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0))
            .collect()
    }

    /// Whether slot `index` was already uploaded before (out of the queue, or
    /// queued after an upload in part or whole).
    pub(super) fn was_uploaded(&self, index: u32) -> bool {
        self.entry(index).is_none_or(|e| e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0)
    }

    /// Diagnostic description of slot `index` at `frame`.
    #[cfg(feature = "diagnostics")]
    pub(super) fn slot_state(&self, index: u32, frame: u64) -> String {
        match self.entry(index) {
            None => "not queued".into(),
            Some(e) => format!(
                "queued due={} written@{} looks={} part_mapped={} recheck={}",
                if e.due <= frame { "now".to_string() } else { format!("@{}", e.due) },
                e.written,
                e.looks,
                self.mapped(index),
                e.flags & FLAG_CHECKED != 0
            ),
        }
    }
}

/// What [`TextureQueue::recheck`] noted of a slot uploaded whole: where its
/// memory is (address, bytes), its fingerprint, the looks that found it
/// unchanged, the frame of the upload.
pub(crate) type Checked = (u64, u64, u64, u8, u64);

/// A speculative recheck owns the slot until its result is told to the queue.
pub(crate) struct TextureRecheck<'a> {
    pub(super) checking: &'a Mutex<std::collections::HashSet<u32>>,
    pub(super) index: u32,
}

impl Drop for TextureRecheck<'_> {
    fn drop(&mut self) {
        self.checking.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.index);
    }
}

/// What the pass over textures picked by index found of a slot it took, as
/// told to the queue ([`HostHeap::texture_slots_told`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Told {
    /// Up to date ([`HostHeap::texture_slot_done`]): due again from frame
    /// `.0` with `.1` bytes of its memory there, or not until written.
    Done(Option<(u64, u64)>),
    /// Uploaded whole, looked at again ([`HostHeap::texture_slot_recheck`]):
    /// from frame, memory (address, bytes), fingerprint, looks, upload frame.
    Recheck(u64, (u64, u64), u64, u8, u64),
    /// Nothing to upload now ([`HostHeap::texture_slot_later`]): frame, most.
    Later(u64, u64),
    /// No room on the card ([`HostHeap::texture_slot_held`]): until frame.
    Held(u64),
}

/// The slots due, taken from the queue ([`TextureQueue::collect_due_and_census`]):
/// `(slot, write, checked_pos_or_NO_CHECKED)` of active rechecks/partial/remapped
/// slots, `(slot, write)` of previously unmapped (`Away`) retries, `(slot, write)`
/// of genuinely brand-new fresh slots, and the side table of [`Checked`] records.
#[derive(Default)]
pub(super) struct Due {
    pub(super) again: Vec<(u32, u64, u32)>,
    pub(super) away: Vec<(u32, u64)>,
    pub(super) fresh: Vec<(u32, u64)>,
    pub(super) checked: Vec<Checked>,
}

const _: () = assert!(std::mem::size_of::<(u32, u64, u32)>() == 16);
const _: () = assert!(std::mem::size_of::<(u32, u64)>() == 16);

impl Due {
    pub(super) fn with_capacity(again: usize, fresh: usize, checked: usize) -> Self {
        Due {
            again: Vec::with_capacity(again),
            away: Vec::new(),
            fresh: Vec::with_capacity(fresh),
            checked: Vec::with_capacity(checked),
        }
    }

    /// Up to `max` of them, in the order [`TextureQueue::due`] serves them.
    #[cfg(test)]
    pub(super) fn order(self, max: usize) -> Vec<(u32, u64)> {
        self.ordered(max).0
    }

    /// [`Due::order`], and beside it what [`TextureQueue::checked`] said of
    /// each when they were taken.
    #[cfg(test)]
    pub(super) fn ordered(self, max: usize) -> (Vec<(u32, u64)>, Vec<Option<Checked>>) {
        let (order, known, _) = self.ordered_with_fresh(max);
        (order, known)
    }

    /// Like [`Due::ordered`], also returning the exact slice range inside `order`
    /// belonging to genuinely brand-new `fresh` slots (excluding `away` retries
    /// whose memory was previously unmapped).
    pub(super) fn ordered_with_fresh(
        self,
        max: usize,
    ) -> (Vec<(u32, u64)>, Vec<Option<Checked>>, std::ops::Range<usize>) {
        if max == 0 {
            return (Vec::new(), Vec::new(), 0..0);
        }
        let Due { mut again, mut away, mut fresh, checked } = self;
        // During a scene-load or high-speed driving streaming burst
        // (`fresh.len() >= 16`), or whenever a large backlog of speculative
        // rechecks / unmapped open-world slots (`again + away >= 256`) would
        // otherwise starve even a small batch of incoming map textures, defer
        // both speculative rechecks (`checked_pos != NO_CHECKED`) AND
        // previously-unmapped `away` retries behind genuinely new `fresh` map
        // textures (and active partial/remapped `again` entries). Without this,
        // 16,000-36,000 unmapped/unchanged slots cut ahead of newly streamed
        // road/building mips whenever `fresh` dipped below 16 in a frame.
        let mut deferred_rechecks: Vec<(u32, u64, u32)> = Vec::new();
        let mut deferred_away: Vec<(u32, u64)> = Vec::new();
        let defer_cold = fresh.len() >= 16
            || (!fresh.is_empty() && again.len().saturating_add(away.len()) >= 256);
        if defer_cold {
            let mut streaming = Vec::with_capacity(again.len());
            for item in again {
                if item.2 != NO_CHECKED {
                    deferred_rechecks.push(item);
                } else {
                    streaming.push(item);
                }
            }
            again = streaming;
            deferred_away = std::mem::take(&mut away);
        } else if !away.is_empty() {
            // Calm small queue: preserve original ordering of `again` + `away` before `fresh`.
            again.reserve(away.len());
            for (index, write) in away.drain(..) {
                again.push((index, write, NO_CHECKED));
            }
        }
        // By the number of the write, counted over the run.
        if again.len() > max {
            again.select_nth_unstable_by_key(max, |e| std::cmp::Reverse(e.1));
            again.truncate(max);
        }
        again.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        let cap = (again.len() + fresh.len() + deferred_away.len() + deferred_rechecks.len()).min(max);
        let mut order: Vec<(u32, u64)> = Vec::with_capacity(cap);
        let mut known: Vec<Option<Checked>> = Vec::with_capacity(cap);
        for &(index, write, checked_pos) in &again {
            order.push((index, write));
            known.push((checked_pos != NO_CHECKED).then(|| checked[checked_pos as usize]));
        }
        let fresh_start = order.len();
        let need = max - order.len();
        if need > 0 && !fresh.is_empty() {
            let mut hot = Vec::new();
            fresh.retain(|&(index, write)| {
                if crate::sampled::sampled_lately(index, 60) == Some(true) {
                    hot.push((index, write));
                    false
                } else {
                    true
                }
            });
            if !hot.is_empty() {
                hot.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
                for item in hot.into_iter().take(max - order.len()) {
                    order.push(item);
                }
            }
            let need = max - order.len();
            if need > 0 && !fresh.is_empty() {
                if fresh.len() > need {
                    // Only select the `top_n` newest and `bot_n` oldest entries
                    // instead of sorting the entire fresh backlog.
                    let top_n = need.div_ceil(2);
                    let bot_n = need / 2;
                    fresh.select_nth_unstable_by_key(top_n, |e| std::cmp::Reverse(e.1));
                    let (top, rest) = fresh.split_at_mut(top_n);
                    top.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
                    if bot_n > 0 {
                        rest.select_nth_unstable_by_key(bot_n, |e| e.1);
                        let bot = &mut rest[..bot_n];
                        bot.sort_unstable_by_key(|e| e.1);
                        for i in 0..bot_n {
                            order.push(top[i]);
                            order.push(bot[i]);
                        }
                    }
                    if top_n > bot_n {
                        order.push(top[bot_n]);
                    }
                } else {
                    fresh.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
                    let (mut new, mut old) = (0, fresh.len());
                    while new < old && order.len() < max {
                        order.push(fresh[new]);
                        new += 1;
                        if new < old && order.len() < max {
                            old -= 1;
                            order.push(fresh[old]);
                        }
                    }
                }
            }
        }
        let fresh_end = order.len();
        known.resize(order.len(), None);
        let need = max - order.len();
        if need > 0 && !deferred_away.is_empty() {
            if deferred_away.len() > need {
                deferred_away.select_nth_unstable_by_key(need, |e| std::cmp::Reverse(e.1));
                deferred_away.truncate(need);
            }
            deferred_away.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            order.extend_from_slice(&deferred_away);
            known.resize(order.len(), None);
        }
        let need = max - order.len();
        if need > 0 && !deferred_rechecks.is_empty() {
            if deferred_rechecks.len() > need {
                deferred_rechecks.select_nth_unstable_by_key(need, |e| std::cmp::Reverse(e.1));
                deferred_rechecks.truncate(need);
            }
            deferred_rechecks.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            for &(index, write, checked_pos) in &deferred_rechecks {
                order.push((index, write));
                known.push(Some(checked[checked_pos as usize]));
            }
        }
        (order, known, fresh_start..fresh_end)
    }
}

impl TextureQueue {
    /// Position of `index` in `self.entries` if it is still the write the pass
    /// was handed (flat storage path).
    pub(super) fn same_pos(&self, index: u32, write: u64) -> Option<usize> {
        let &pos = self.by_slot.get(&index)?;
        (self.entries[pos as usize].write == write).then_some(pos as usize)
    }

    /// Mutates slot `index` if its write matches `write`, in either flat or
    /// `due_buckets` storage. Returns whether the slot matched.
    pub(super) fn update_same(&mut self, index: u32, write: u64, f: impl FnOnce(&mut Entry)) -> bool {
        if let Some(buckets) = &mut self.due_buckets {
            return buckets.update_same(index, write, f);
        }
        let Some(pos) = self.same_pos(index, write) else {
            return false;
        };
        f(&mut self.entries[pos]);
        true
    }

    /// Slot `index` is up to date: out of the queue until written again.
    pub(super) fn done(&mut self, index: u32, write: u64) {
        let _ = self.done_if(index, write);
    }

    pub(super) fn done_if(&mut self, index: u32, write: u64) -> bool {
        let matched = if let Some(buckets) = &self.due_buckets {
            buckets.has_same(index, write)
        } else {
            self.same_pos(index, write).is_some()
        };
        if matched {
            self.take_out(index);
            true
        } else {
            false
        }
    }

    /// Nothing to upload at slot `index` now: looked at again after 1, 2,
    /// 4, ... frames, at most `most`.
    pub(super) fn later(&mut self, index: u32, write: u64, frame: u64, most: u64) {
        let mut clear_checked = false;
        self.update_same(index, write, |e| {
            if e.flags & FLAG_CHECKED != 0 {
                e.flags &= !FLAG_CHECKED;
                clear_checked = true;
            }
            e.due = frame + (1u64 << e.looks.min(16)).min(most.max(1));
            e.looks = e.looks.saturating_add(1);
        });
        if clear_checked {
            self.checked.remove(&index);
        }
    }

    /// The card has no room for the host copy slot `index` needs: it is
    /// not handed out again before frame `due`, or before the card has
    /// room again ([`TextureQueue::room`]). Nothing else of it changes: it
    /// is not a slot "waiting for its memory", and when it is due it has
    /// its old place among the slots never looked at. (It stayed due, so
    /// every pass on a full card looked at the same few hundred slots
    /// again and stopped there, and the slots behind them were never
    /// reached: the ones whose host copy exists and only wants bringing up
    /// to date, and the ones whose memory went, which is what lets host
    /// copies go and makes room.)
    pub(super) fn hold(&mut self, index: u32, write: u64, due: u64) {
        if self.update_same(index, write, |e| e.due = e.due.max(due)) {
            self.held.insert(index, write);
            self.marks.set_held(true);
        }
    }

    /// The card has room again at `frame`: the slots held back for lack of
    /// it are due now, as if they had never been held. Returns how many.
    pub(super) fn room(&mut self, frame: u64) -> usize {
        if self.held.is_empty() {
            return 0;
        }
        let held = std::mem::take(&mut self.held);
        self.marks.set_held(false);
        let mut back = 0;
        for (index, write) in held {
            if self.update_same(index, write, |e| e.due = e.due.min(frame)) {
                back += 1;
            }
        }
        back
    }

    /// Slot `index` was uploaded with `mapped` bytes of its memory there,
    /// not all of it: looked at again from frame `due`.
    pub(super) fn partly(&mut self, index: u32, write: u64, due: u64, mapped: u64) {
        // A whole-upload fingerprint cannot describe a partial upload.
        let mut clear_checked = false;
        if self.update_same(index, write, |e| {
            if e.flags & FLAG_CHECKED != 0 {
                e.flags &= !FLAG_CHECKED;
                clear_checked = true;
            }
            e.due = due;
            e.looks = 0;
            e.flags |= FLAG_MAPPED;
        }) {
            self.mapped.insert(index, mapped.max(1));
        }
        if clear_checked {
            self.checked.remove(&index);
        }
    }

    /// Slot `index` was uploaded whole from memory `at` (address, bytes)
    /// with fingerprint `print`: looked at again from frame `due`, for a
    /// title that fills a texture's memory after it wrote the view (the
    /// `looks`-th such look; `uploaded` is the upload's frame).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn recheck(&mut self, index: u32, write: u64, due: u64, at: (u64, u64), print: u64, looks: u8, uploaded: u64) {
        let mut clear_mapped = false;
        let mut clear_checked = false;
        if self.update_same(index, write, |e| {
            e.due = due;
            e.looks = 1;
            if e.flags & FLAG_MAPPED != 0 {
                e.flags &= !FLAG_MAPPED;
                clear_mapped = true;
            }
            if print != 0 {
                e.flags |= FLAG_CHECKED;
            } else if e.flags & FLAG_CHECKED != 0 {
                e.flags &= !FLAG_CHECKED;
                clear_checked = true;
            }
        }) {
            if clear_mapped {
                self.mapped.remove(&index);
            }
            if print != 0 {
                self.checked.insert(index, (at.0, at.1, print, looks, uploaded));
            } else if clear_checked {
                self.checked.remove(&index);
            }
        }
    }

    /// What [`TextureQueue::recheck`] noted of slot `index`, if it is
    /// waiting for such a look.
    pub(super) fn checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
        self.checked.get(&index).copied()
    }

    /// The memory slot `index`'s texture lies in was mapped, unmapped or
    /// written in `frame`: the slot is looked at from frame `due` as one
    /// written now, whatever was known of it (a pass at work on it does
    /// not take it out).
    pub(super) fn changed(&mut self, index: u32, frame: u64, due: u64) {
        self.writes += 1;
        let write = self.writes;
        self.marks.note_write(write);
        let due = self.entry(index).map_or(due, |e| e.due.min(due));
        self.put(index, Entry { due, written: frame, write, index, looks: 0, flags: 0 });
    }

    /// [`TextureQueue::changed`] of a slot given up as streamed out whose
    /// memory came back: taken first by the next pass that has it due.
    pub(super) fn changed_soon(&mut self, index: u32, frame: u64, due: u64) {
        self.changed(index, frame, due);
        let write = self.writes;
        let _ = self.update_same(index, write, |e| e.flags |= FLAG_SOON);
    }

    /// Bytes of slot `index`'s memory that were mapped at its last upload
    /// (0: not uploaded, or all of it was).
    pub(super) fn mapped(&self, index: u32) -> u64 {
        self.mapped.get(&index).copied().unwrap_or(0)
    }

    /// For the frame line (made with the slots due, by
    /// [`TextureQueue::collect_due_and_census`]): slots in the queue; of them due at `frame`;
    /// waiting for their memory (looked at, never uploaded); uploaded in
    /// part; the frames the oldest due one not uploaded yet has waited
    /// since its write; and the slots uploaded whole that wait for a look
    /// again ([`TextureQueue::recheck`]). (Those were counted as waiting
    /// for their memory, and their writes as the oldest: 19,023 of a
    /// cutscene's 19,277 "waiting for their memory" were such slots,
    /// coolfox-20261126-223059 17:02:04, where 1,700 looks in all had found
    /// memory not there.)
    pub(super) fn census(&self, frame: u64) -> [u64; 6] {
        if let Some(buckets) = &self.due_buckets {
            return buckets.census(frame);
        }
        let mut c = [self.entries.len() as u64, 0, 0, 0, 0, 0];
        for e in &self.entries {
            let mapped = e.flags & FLAG_MAPPED != 0;
            let again = e.flags & FLAG_CHECKED != 0;
            if mapped {
                c[3] += 1;
            } else if again {
                c[5] += 1;
            } else if e.looks > 0 {
                c[2] += 1;
            }
            if e.due <= frame {
                c[1] += 1;
                if !again {
                    c[4] = c[4].max(frame.saturating_sub(e.written));
                }
            }
        }
        c
    }

    /// The pass serves slot `index` (as handed out with `write`) in
    /// `frame`: if it was not served before (not uploaded in part, not
    /// waiting for a look again), counted in [`SERVED`]: at its first look,
    /// by the frames it was due and not taken; after looks that found its
    /// memory not there, by the frames since its write.
    pub(super) fn note_served(&self, index: u32, write: u64, frame: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(e) = self.entry(index).filter(|e| e.write == write) else {
            return;
        };
        if e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0 {
            return;
        }
        let (which, frames) = if e.looks == 0 {
            (0, frame.saturating_sub(e.due.max(e.written)))
        } else {
            (3, frame.saturating_sub(e.written))
        };
        SERVED[which].fetch_add(1, Relaxed);
        SERVED[which + 1].fetch_add(frames, Relaxed);
        SERVED[which + 2].fetch_max(frames, Relaxed);
    }
}

/// Deferred [`TextureQueue`] update buffered by [`QueueBatch`] to amortize
/// `WRITE` lock acquisitions across bulk descriptor mirroring loops.
#[derive(Clone, Copy, Debug)]
pub(super) enum QueueOp {
    Write { index: u32, state: u32, frame: u64, due: u64, seen: bool },
    /// Conditional removal guarded by the `write` number and per-slot `state`
    /// observed under the slot's [`Made`] lock so a concurrent newer write is
    /// never clobbered.
    RemoveIf { index: u32, state: u32, write: u64, frame: u64 },
}

impl QueueOp {
    pub(super) fn index(self) -> u32 {
        match self {
            QueueOp::Write { index, .. } | QueueOp::RemoveIf { index, .. } => index,
        }
    }
}

/// Per-loop buffer of [`TextureQueue`] `WRITE` operations flushed under a
/// single lock acquisition once [`QueueBatch::LIMIT`] ops accumulate or when
/// flushed explicitly (prefer [`QueueFlusher`] so early returns always flush).
#[derive(Default)]
pub(crate) struct QueueBatch {
    pub(super) ops: Vec<QueueOp>,
    /// 64-bit bloom filter of `1u64 << (index & 63)` for buffered ops: zero
    /// false positives for sequential ranges up to [`Self::LIMIT`].
    pub(super) seen_bits: u64,
}

impl QueueBatch {
    pub(super) const LIMIT: usize = 64;

    pub(super) fn has_slot(&self, index: u32) -> bool {
        let bit = 1u64 << (index & 63);
        self.seen_bits & bit != 0 && self.ops.iter().any(|op| op.index() == index)
    }

    pub(super) fn push(&mut self, host: &HostHeap, op: QueueOp) {
        self.seen_bits |= 1u64 << (op.index() & 63);
        self.ops.push(op);
        if self.ops.len() >= Self::LIMIT {
            self.flush(host);
        }
    }

    pub(super) fn apply(&mut self, textures: &mut TextureQueue, slot_state: &[std::sync::atomic::AtomicU32]) {
        use std::sync::atomic::Ordering::{Acquire, SeqCst};
        #[derive(Clone, Copy)]
        enum Applied {
            Write { index: u32, state: u32, write: u64 },
            Remove { index: u32, state: u32, frame: u64 },
        }
        let verify = |applied: &mut [Option<Applied>; Self::LIMIT], count: &mut usize, textures: &mut TextureQueue| {
            if *count == 0 {
                return;
            }
            std::sync::atomic::fence(SeqCst);
            for item in applied[..*count].iter().flatten().copied() {
                match item {
                    Applied::Write { index, state, write } => {
                        if let Some(a) = slot_state.get(index as usize) {
                            let after = a.load(Acquire);
                            if after != state && after & 1 == 0 {
                                textures.done(index, write);
                            }
                        }
                    }
                    Applied::Remove { index, state, frame } => {
                        if let Some(a) = slot_state.get(index as usize) {
                            let after = a.load(Acquire);
                            if after != state && after & 1 != 0 {
                                textures.written(index, frame, 0, false);
                            }
                        }
                    }
                }
            }
            *count = 0;
        };
        self.seen_bits = 0;
        let mut applied = [None; Self::LIMIT];
        let mut count = 0usize;
        for op in self.ops.drain(..) {
            let atom = slot_state.get(op.index() as usize);
            match op {
                QueueOp::Write { index, state, frame, due, seen } => {
                    if atom.is_some_and(|a| a.load(Acquire) != state) {
                        continue;
                    }
                    if let Some(write) = textures.written_returning(index, frame, due, seen)
                        && atom.is_some()
                    {
                        applied[count] = Some(Applied::Write { index, state, write });
                        count += 1;
                    }
                }
                QueueOp::RemoveIf { index, state, write, frame } => {
                    if atom.is_some_and(|a| a.load(Acquire) != state) {
                        continue;
                    }
                    if textures.done_if(index, write) && atom.is_some() {
                        applied[count] = Some(Applied::Remove { index, state, frame });
                        count += 1;
                    }
                }
            }
            if count == Self::LIMIT {
                verify(&mut applied, &mut count, textures);
            }
        }
        verify(&mut applied, &mut count, textures);
    }

    pub(crate) fn flush(&mut self, host: &HostHeap) {
        if self.ops.is_empty() {
            return;
        }
        let mut textures = host.queue(crate::descriptor::queue_site::WRITE);
        self.apply(&mut textures, &host.slot_state);
    }
}

/// Scoped guard pairing a [`QueueBatch`] and retired resource list with its
/// [`HostHeap`], flushing buffered queue ops and batch-retiring replaced
/// resources once on drop instead of locking `RETIRED` per descriptor.
pub(crate) struct QueueFlusher<'a> {
    pub(super) host: &'a HostHeap,
    pub(super) batch: QueueBatch,
    pub(super) retired: Vec<ID3D12Resource>,
}

impl<'a> QueueFlusher<'a> {
    pub(crate) fn new(host: &'a HostHeap) -> Self {
        QueueFlusher { host, batch: QueueBatch::default(), retired: Vec::new() }
    }

    pub(crate) fn mirror(&mut self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
        self.host.mirror_inner(index, handle, for_draw, Some(&mut self.batch), Some(&mut self.retired))
    }

    /// [`HostHeap::mirror_for_pass`], batched as [`QueueFlusher::mirror`].
    pub(crate) fn mirror_for_pass(&mut self, index: u32, handle: u64) -> Option<View> {
        self.mirror(index, handle, true)
    }
}

impl Drop for QueueFlusher<'_> {
    fn drop(&mut self) {
        self.batch.flush(self.host);
        if !self.retired.is_empty() {
            crate::host::retire_resources(std::mem::take(&mut self.retired));
        }
    }
}

/// Slots of textures picked by index the pass served for the first time,
/// since the last 5-second line: at their first look, with the frames they
/// had been due before the pass took them (in all, and the most); after
/// looks that found their memory not there, with the frames since their
/// write (in all, and the most). ([`TextureQueue::note_served`].)
pub(crate) static SERVED: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

