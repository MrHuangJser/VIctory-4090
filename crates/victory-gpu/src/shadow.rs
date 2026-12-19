//! Host copies of title buffers (decision 0007, step 3 and "Copies of title
//! memory"). Title buffers are title memory, which the host GPU cannot
//! read, so a buffer a draw uses gets a persistent host buffer of its size
//! on first use (system memory shaders may also write), and the ranges each
//! submission reads (vertex, index and constant data, buffer views) are
//! brought up to date from title memory before it runs: the 64 KiB pages
//! the title wrote since they were last copied ([`crate::watch`]: write
//! watching, or read-only guards on physical-page views), all of it where
//! neither works. A title GPU address inside the buffer is the same offset
//! in its copy. Ranges shaders write go back to title memory after the
//! submission ([`Shadow::gpu_writes`]).
//!
//! shortcut: only the ranges draws are known to read are brought up to
//! date (vertex and index buffer views, constant buffers in tables, root
//! descriptors, buffer views in tables); buffers read through directly
//! indexed heaps keep what their first use copied.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{HostList, host};
use crate::watch::PAGE;

mod file_cpu;

mod bar_pool;
mod card_io;
mod exact;
mod wide;

pub(crate) use bar_pool::{
    CARD_STATS, DirtyRanges, arena_bytes, card_hash_bytes, card_room_kept, card_stats, cards,
    guard_diff_copy, live_span_bytes, pc_span_bytes,
};
use bar_pool::*;
#[cfg(test)]
pub(crate) use card_io::joined_piece_runs;
#[cfg(feature = "diagnostics")]
pub(crate) use card_io::windows_by_use;
pub(crate) use card_io::{
    CardSpan, card_dirty, carded_copies, preparing, relay, relay_fetched, send_copied,
    stale_pages, trim_snapshot_pool,
};
use card_io::*;
#[cfg(test)]
pub(crate) use exact::exact_suballoc_resource_width;
pub(crate) use exact::{OWN_MADE, exact, exact_line, exact_suballoc};
use exact::*;
#[cfg(test)]
pub(crate) use wide::{set_passes_hot, wide_each_from};
pub(crate) use wide::{
    Beside, back_line, find_all, hot, snapshots_beside, spin_for,
    sub_pool_each_isolated, take_snapshots, wait_spin, wide_back, wide_each,
    wide_each_scoped,
};
use wide::*;

/// A validated, external directory for the CPU mirror files. Set before the title starts.
pub fn use_shadow_file_dir(dir: std::path::PathBuf) { file_cpu::set_dir(dir); }

/// The CPU-side address can be used while this guard is held. Shared/private
/// allocations borrow the shadow; a file view is pinned through cache eviction.
/// When created via [`Shadow::card_data_range`], `data` starts at byte offset
/// `base` inside the shadow and covers `len` bytes.
pub(crate) struct CpuMapping<'a> {
    data: usize,
    base: usize,
    len: usize,
    file: Option<file_cpu::MappingLease>,
    shadow: std::marker::PhantomData<&'a Shadow>,
}

impl<'a> CpuMapping<'a> {
    #[cfg(test)]
    pub(crate) fn from_test_slice(slice: &'a mut [u8]) -> Self {
        Self { data: slice.as_mut_ptr() as usize, base: 0, len: slice.len(), file: None, shadow: std::marker::PhantomData }
    }

    #[cfg(any(test, feature = "diagnostics"))]
    pub(crate) fn as_ptr(&self) -> *mut u8 {
        debug_assert_eq!(self.base, 0);
        self.data as *mut u8
    }

    pub(crate) fn ptr_at(&self, offset: usize) -> *mut u8 {
        debug_assert!(offset >= self.base && offset <= self.base.saturating_add(self.len));
        (self.data + (offset - self.base)) as *mut u8
    }

    pub(crate) fn covers(&self, offset: usize, len: usize) -> bool {
        offset >= self.base && offset.saturating_add(len) <= self.base.saturating_add(self.len)
    }

    #[inline]
    pub(crate) fn holds_lease(&self) -> bool {
        self.file.is_some()
    }
}

/// Dirty title-memory runs outside pending shader writes returned by
/// [`Shadow::dirty_free_runs`].
#[derive(Default)]
pub(crate) struct DirtyRuns {
    pub(crate) runs: Vec<(usize, usize)>,
    pub(crate) bytes: usize,
    stamp: Vec<(usize, u64)>,
    ranged_gaps: Vec<(usize, usize, u64)>,
}

impl DirtyRuns {
    fn push_run(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        if let Some(prev) = self.runs.last_mut()
            && from <= prev.1
        {
            if to > prev.1 {
                self.bytes += to - prev.1;
                prev.1 = to;
            }
            return;
        }
        self.bytes += to - from;
        self.runs.push((from, to));
    }
}

/// A title buffer's host copy.
/// Number of 1 MiB stripe locks for [`Shadow::merging`]. Splitting the
/// copy-back / under-write merge lock across 64 stripes prevents `victory-relay`
/// landing one region of a multi-gigabyte heap from blocking `victory-submit`
/// merging title writes into disjoint regions of the same heap.
const MERGE_SHARDS: usize = 64;
const MERGE_STRIPE_SHIFT: usize = 20;

#[inline]
fn merge_stripe_mask(from: usize, to: usize) -> u64 {
    if from >= to {
        return 0;
    }
    let s0 = from >> MERGE_STRIPE_SHIFT;
    let s1 = (to - 1) >> MERGE_STRIPE_SHIFT;
    if s1 - s0 >= MERGE_SHARDS - 1 {
        return u64::MAX;
    }
    let mut mask = 0u64;
    for s in s0..=s1 {
        mask |= 1u64 << (s & (MERGE_SHARDS - 1));
    }
    mask
}

/// Ordered multi-stripe read guards on [`Shadow::merging`] (locked 0..64).
struct MergeReadGuards<'a> {
    _guards: [Option<std::sync::RwLockReadGuard<'a, ()>>; MERGE_SHARDS],
}

/// Ordered multi-stripe write guards on [`Shadow::merging`] (locked 0..64).
struct MergeWriteGuards<'a> {
    _guards: [Option<std::sync::RwLockWriteGuard<'a, ()>>; MERGE_SHARDS],
}

/// Inline-first snapshot of 1 MiB `MEM_WRITE_WATCH` stripe epochs taken before
/// `watch::nothing_new_with` and committed only if still unchanged after
/// (`VICTORY_WATCH_CLEAN_STRIPES`, 100% TOCTOU-free).
#[allow(clippy::large_enum_variant)]
enum WatchStripeSnaps {
    Inline([(usize, u16, u64); 16], usize),
    Heap(Vec<(usize, u16, u64)>),
}

impl WatchStripeSnaps {
    #[inline]
    fn as_slice(&self) -> &[(usize, u16, u64)] {
        match self {
            Self::Inline(arr, n) => &arr[..*n],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

/// 2-bit bitmask of GPU write producers that have written a [`Shadow`]:
/// used by `cross::record_into` (`mid_cross`) to emit narrow Enhanced Barriers
/// (`ALL_SHADING / UNORDERED_ACCESS` for pure UAV, `COPY / COPY_DEST` for pure
/// copy, `ALL_SHADING | COPY / ACCESS_COMMON` for mixed) without stalling ROP/RTV/DSV.
pub(crate) const WRITE_SRC_UAV: u8 = 1;
pub(crate) const WRITE_SRC_COPY: u8 = 2;

pub(crate) struct Shadow {
    /// Title memory's pages of 4 KiB (from the one `start` lies in on), a bit
    /// each, that what shaders wrote was put into since a refresh last looked
    /// at them ([`Shadow::take_landed`]); lazily allocated lock-free atomic
    /// bitmap so parallel `take_all` workers never serialize on one mutex.
    landings: std::sync::OnceLock<Box<[AtomicU64]>>,
    /// Sequence counter (odd while `note_landing` is setting bits) so
    /// [`Shadow::maybe_clear_landing`] never races a concurrent landing.
    landing_gen: AtomicU64,
    /// Whether any is.
    landing: std::sync::atomic::AtomicBool,
    /// The bytes and UAV capability of `buffer`, once asked.
    desc_info: std::sync::OnceLock<(u64, bool)>,
    pub(crate) buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
    /// Where the title buffer starts and how long it is.
    start: u64,
    len: u64,
    /// Serializes writers updating `copied` and `ranged` (`copy_stale`, `merge_under_writes`, `landed`).
    copy_lock: Mutex<()>,
    /// Per page of title memory from `start`'s on: the write-watch asking
    /// after which it was last copied (0: never). Written under `copy_lock`,
    /// read lock-free by [`Shadow::nothing_new_with`].
    copied: Box<[AtomicU64]>,
    /// Two ranges of title memory taken whole, the last one and the longest,
    /// and the asking after which each was ([`Shadow::copy_stale`]). A page
    /// a range holds in part cannot say so in `copied`. Written under
    /// `copy_lock`, read lock-free via SeqLock (`ranged_seq`).
    ranged_seq: AtomicU64,
    ranged: [(AtomicUsize, AtomicUsize, AtomicU64); 2],
    /// Whether the memory is write-watched: unknown, yes, no.
    watched: AtomicU8,
    /// Monotonic 2-bit bitmask of GPU write sources (`WRITE_SRC_UAV | WRITE_SRC_COPY`).
    write_src: AtomicU8,
    /// Exact per-1 MiB-VA-stripe clean epoch cache (`#267` B3a + `#462` R4):
    /// - `GUARDED` (`bit 63 == 0`): `(shard << 48) | (epoch & 0xFFFF_FFFF_FFFF)`.
    /// - `MEM_WRITE_WATCH` (`bit 63 == 1`): `(1 << 63) | (idx12 << 48) | (epoch & 0xFFFF_FFFF_FFFF)`.
    ///
    /// Every slot is 1 MiB VA-aligned, so full shadows and sub-spans prove
    /// unchanged in 1 `AtomicU64` load per covered 1 MiB stripe.
    clean_stripe_epochs: Box<[AtomicU64]>,
    /// Lock-free SeqLock single-stripe sub-1 MiB clean epoch cache (`#858` 20B-3):
    /// `[seq, from, to, packed_epoch]`, where `seq` is even when stable and odd
    /// while a writer is updating (`packed_epoch` uses the same bit-63 tag as
    /// `clean_stripe_epochs`). Invalidated in `clear_clean_stripes()`.
    clean_sub: [AtomicU64; 4],
    /// Ranges shaders of a submission not yet copied back may be writing:
    /// title memory there is older than the copy.
    pending: Mutex<Vec<(usize, usize)>>,
    /// Lock-free fast-path mirror of `!pending.is_empty()`, updated under `pending`'s lock.
    has_pending: std::sync::atomic::AtomicBool,
    /// With [`relay`]: how many submissions not yet copied back declared
    /// each range of `pending` ([`Flights`]). Locked inside `pending`'s
    /// lock.
    flights: Mutex<Flights>,
    /// The copy's bytes before the submission ran, for the ranges its
    /// shaders write (`pending`), stored sparsely in title-aligned 64 KiB
    /// chunks so small GPU writes inside large loose windows never commit a
    /// full-window snapshot buffer.
    before: Mutex<Option<SparseSnapshot>>,
    /// Held shared per 1 MiB stripe while pieces of the copy are landed
    /// (`crate::land`), and exclusively per touched stripe while title bytes
    /// go in under shader writes ([`Shadow::merge_under_writes`]) or
    /// [`Shadow::placed_copy`]. Always locked in strictly ascending stripe
    /// order `0..MERGE_SHARDS` ahead of `before` and `card.dirty`.
    merging: [RwLock<()>; MERGE_SHARDS],
    /// When the copy was last asked for (`crate::host::moment`): a window
    /// outside buffers nothing asked for in a while, and nothing holds, is
    /// let go ([`let_go_idle`]).
    used: AtomicU64,
    /// Of a window, the frames after the one it was made in that asked for
    /// it ([`card_late`]).
    frames: std::sync::atomic::AtomicU32,
    /// The lowest and highest title address asked for in the copy (a
    /// window is 4 MiB whatever was asked: measured for the memory line).
    asked: [AtomicU64; 2],
    /// Asks for the copy that gave no length (root views: they read from
    /// their address to the copy's end, whatever lies there).
    unsized_asks: AtomicU64,
    /// Whether shaders were ever declared to write it.
    written: std::sync::atomic::AtomicBool,
    /// Set when a strictly longer `VICTORY_WINDOW_TAILS` window covering this
    /// tail's end is inserted into `LOOSE`, so `let_go_idle` reclaims it as
    /// soon as `IDLE_FRAMES` + `evictable` pass (~1s) instead of waiting 15-60s.
    superseded: std::sync::atomic::AtomicBool,
    /// A number no other copy has had. Its address is no name for a copy:
    /// one let go and another made may share it.
    id: u64,
    /// With [`cards`], for a big title buffer: `buffer` is in the card's
    /// own memory, and this is the rest of the copy.
    card: Option<Card>,
    /// Wave 11 Rank #1 Layer 3: learned 64 KiB GPU-written piece bitmap (+1
    /// piece halo) for `>= 16 MiB` carded heaps so disjoint CPU constant-ring
    /// writes skip `under_flights` when shaders only write a stable sub-region.
    gpu_written_pieces: Option<LearnedPieces>,
    /// A window of title memory outside buffers, not a title buffer's copy.
    window: bool,
    /// Of a copy with two sides: only the dwords the title changed go up
    /// ([`by_address`]).
    changes_only: std::sync::atomic::AtomicBool,
    /// Whether its title memory is write-combined ([`Shadow::write_combined`]):
    /// the generation in the high bits and the answer in bit zero. Zero is unknown.
    wc: AtomicU64,
    /// Set once if a retained `VICTORY_WC_BAR` shadow outlives its write-combined
    /// registration, so the warning is logged at most once per shadow.
    wc_bar_warned: std::sync::atomic::AtomicBool,
    /// A window in card memory the CPU maps ([`window_mapped_for`]).
    mapped: bool,
    /// A single-view copy of off-element bytes created by [`exact`].
    exact: bool,
    /// Suballocation slot inside a 4 MiB [`ExactSlabBacking`] for small
    /// read-only [`exact_suballoc`] views (`None` for dedicated buffers).
    slab: Option<ExactSlabSlot>,
    /// Placement slot inside a 64 MiB `D3D12_HEAP_TYPE_GPU_UPLOAD` heap for
    /// loose BAR windows (`None` for committed resources). Declared after
    /// `buffer` so the placed `ID3D12Resource` is destroyed before its heap
    /// range is returned to [`BAR_HEAPS`].
    bar_slot: Option<BarHeapSlot>,
    /// With `crate::inplace`: not a copy at all. `buffer` is placed in a
    /// heap opened on the title memory itself, so shaders read and write
    /// the title's own bytes and nothing is copied either way. The heap,
    /// and the bytes from the buffer's first byte to `start` (the heap
    /// begins on a 64 KiB line; a title buffer need not).
    place: Option<(windows::Win32::Graphics::Direct3D12::ID3D12Heap, u64)>,
}

/// From crossducking/RAZDA4A-XEN 76b58130 via vix0e0e/VIctory-LITE e66dcc25
/// and advantyx/VIctyx 7f5497c8. The GPU reads the submission's snapshot, so a two-sided
/// shadow's CPU mirror can use pageable process memory. Single-sided buffers
/// and the upload checker still need a D3D12 resource.
enum CardCpu {
    Shared(ID3D12Resource),
    Private { address: usize, size: u64 },
    File { _view: file_cpu::View },
}

pub(crate) static PRIVATE_CPU_BYTES: AtomicU64 = AtomicU64::new(0);

impl CardCpu {
    fn cpu_only() -> bool {
        !crate::host::upcheck::on()
    }

    /// `VICTORY_SHADOW_FILE`: CPU-only twins use sparse file-backed mappings by
    /// default in production (`VICTORY_SHADOW_FILE=0` disables).
    fn file_enabled() -> bool { crate::prod_default!("VICTORY_SHADOW_FILE") }

    fn private_enabled() -> bool {
        (Self::file_enabled() || crate::prod_default!("VICTORY_CARD_CPU_HEAP")) && Self::cpu_only()
    }

    fn allocate(size: u64) -> Option<(Self, *mut u8)> {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        if Self::file_enabled() && Self::cpu_only() && let Some(view) = file_cpu::allocate(size) {
            // File-backed mirrors have no permanent address: users take a mapping lease.
            return Some((Self::File { _view: view }, std::ptr::null_mut()));
        }
        if crate::prod_default!("VICTORY_CARD_CPU_HEAP") && Self::cpu_only() {
            // SAFETY: fresh, zero-filled process pages owned until this mirror drops.
            let data = unsafe { VirtualAlloc(std::ptr::null(), usize::try_from(size).ok()?, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
            if !data.is_null() {
                PRIVATE_CPU_BYTES.fetch_add(size, Ordering::Relaxed);
                return Some((Self::Private { address: data as usize, size }, data.cast()));
            }
        }
        let (buffer, data) = host()?.shared_buffer(size)?;
        Some((Self::Shared(buffer), data))
    }

    fn shared(&self) -> Option<&ID3D12Resource> {
        match self { Self::Shared(buffer) => Some(buffer), Self::Private { .. } | Self::File { .. } => None }
    }
}

impl Drop for CardCpu {
    fn drop(&mut self) {
        if let Self::Private { address, size } = self {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            // SAFETY: the base of this mirror's VirtualAlloc reservation, released once.
            unsafe { VirtualFree(*address as *mut _, 0, MEM_RELEASE) };
            PRIVATE_CPU_BYTES.fetch_sub(*size, Ordering::Relaxed);
        }
    }
}

/// Allocate the GPU side first only for the private-mirror experiment. The
/// stock path keeps its allocation order and neither path allocates an unused mirror.
fn buffer_sides(size: u64, make_card: fn(u64) -> Option<ID3D12Resource>, counted: &AtomicU64)
    -> Option<(ID3D12Resource, *mut u8, Option<CardCpu>)>
{
    let host = host()?;
    if CardCpu::private_enabled() {
        if let Some(gpu) = make_card(size) {
            if let Some((cpu, data)) = CardCpu::allocate(size) {
                return Some((gpu, data, Some(cpu)));
            }
            counted.fetch_sub(size, Ordering::Relaxed);
            return None;
        }
        let (buffer, data) = take_loose_spare(size).or_else(|| host.shared_buffer(size))?;
        return Some((buffer, data, None));
    }
    let (buffer, data) = take_loose_spare(size).or_else(|| host.shared_buffer(size))?;
    Some(match make_card(size) {
        Some(gpu) => (gpu, data, Some(CardCpu::Shared(buffer))),
        None => (buffer, data, None),
    })
}

/// What a copy in the card's memory ([`cards`]) has beside the buffer
/// shaders see.
struct Card {
    /// The CPU mirror owns the storage that `data` points into. Title memory
    /// is copied into it as into any copy, and what changed in it goes to
    /// the card's side before the next submission.
    staging: CardCpu,
    /// What the card's side held when the submission's shaders started, as
    /// a hash of each 64 KiB piece ([`card_hash_bytes`]: 16 bytes a piece,
    /// not the bytes themselves), in the card's memory too, with its cached
    /// GPU virtual address: set once when shader writes are first declared
    /// for the copy, and compared with hashes of the card's side, on the card,
    /// after each submission that declares some.
    before: std::sync::OnceLock<(ID3D12Resource, u64)>,
    /// Serializes one-time creation of `before` in [`Shadow::card_make_before`].
    before_lock: Mutex<()>,
    /// Offsets of the copy whose bytes changed on the CPU's side and have
    /// not gone to the card's side yet.
    dirty: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: the offsets that went from `dirty` to the card's
    /// side, each with the number of the send that took it
    /// ([`card_dirty`]), kept until a fetch sent after it has been merged.
    /// Locked inside `dirty`'s lock.
    sent: Mutex<SentRuns>,
    /// Whether something was put into `dirty` since it was last taken.
    touched: std::sync::atomic::AtomicBool,
    /// The copy itself, set once it is in an `Arc` ([`carded`]): put on
    /// [`TOUCHED`] when `touched` is set.
    me: std::sync::OnceLock<std::sync::Weak<Shadow>>,
    /// The buffers' bytes (the title buffer's, rounded up to 64 KiB).
    size: u64,
    /// Whether this is [`by_address`]'s copy of an arena, and where its card side lies: the bytes
    /// of those on the card are [`ARENA_CARD_BYTES`], not the windows' [`WINDOW_CARD_BYTES`].
    arena: Arena,
}

/// What a [`Card`] is of the ray-tracing arenas of title memory by address.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arena {
    /// Not an arena's.
    No,
    /// An arena's, its card side in the card's memory.
    OnCard,
    /// An arena's, its card side in the PC's memory: nothing of the card's.
    Spilled,
}

#[cfg(test)]
#[path = "../tests/unit/shadow/card_tests.rs"]
mod card_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/relay_tests.rs"]
mod relay_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/difference_tests.rs"]
mod difference_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/wide_tests.rs"]
mod wide_tests;

/// What [`Shadow::copy_back`] does with a piece that differs from the
/// snapshot: `host` is the copy's bytes there, `old` the snapshot's. From
/// the first byte that differs to the last, title memory is read into
/// `title` (scratch, sized to that stretch) by `read` (the stretch's offset
/// in the piece, where to), the GPU's bytes are put in and `host` takes the
/// result. The stretch's offset in the piece and its length if that changed
/// title memory; none if nothing differs or title memory is not there.
/// `runs` takes the runs of the stretch (offsets into `title`, lengths)
/// whose bytes are the GPU's and differ from the title's as read: only
/// those are to be written, so a title write that lands between the read
/// and the write elsewhere in the stretch stays (upstream VIctory #2009).
/// `mask` is scratch.
fn back_piece(
    host: &mut [u8],
    old: &[u8],
    title: &mut Vec<u8>,
    mask: &mut Vec<u8>,
    runs: &mut Vec<(usize, usize)>,
    read: impl FnOnce(usize, &mut [u8]) -> bool,
) -> Option<(usize, usize)> {
    runs.clear();
    // From the first byte that differs to the last: title memory is read
    // and written there only (a shader that sets a few words of a piece
    // cost a read, a walk and a write of all 64 KiB of it).
    let first = first_difference(host, old)?;
    let last = last_difference(host, old).unwrap_or(first);
    let n = last + 1 - first;
    let (host, old) = (&mut host[first..=last], &old[first..=last]);
    title.clear();
    title.resize(n, 0);
    if !read(first, title) {
        return None;
    }
    // Title memory with the GPU's bytes put in; the copy takes the title's
    // bytes in turn.
    // Without a branch, so the loop runs many bytes at a time: the GPU's
    // byte where the copy's byte is not what it was before the submission
    // and the title left its byte as it was, else the title's. (With the
    // two searches above this was 44 ms a frame for 970 pieces.)
    // Where the shader and the title both changed a byte while the GPU ran,
    // the title's stays: the shader computed its byte from the copy's older
    // data (one cleared a bit of a record the title had already replaced,
    // and copying it back broke the title's object: an access violation
    // through 0xffffffff00000000; PalmVIDev e0b70476, VIctory f39c6c2).
    mask.clear();
    mask.resize(n, 0);
    let mut differs = 0u8;
    for (((t, h), o), m) in title.iter_mut().zip(host.iter_mut()).zip(old).zip(mask.iter_mut()) {
        let gpu = if (*h != *o) & (*t == *o) { 0xffu8 } else { 0 };
        let merged = (*t & !gpu) | (*h & gpu);
        *m = merged ^ *t;
        differs |= *m;
        *t = merged;
        *h = merged;
    }
    if differs == 0 {
        return None;
    }
    let mut i = 0;
    while i < n {
        while i < n && mask[i] == 0 {
            i += 1;
        }
        let start = i;
        while i < n && mask[i] != 0 {
            i += 1;
        }
        if i > start {
            runs.push((start, i - start));
        }
    }
    Some((first, n))
}

/// Since the last frame-rate line, of [`Shadow::merge_under_writes`]: pages
/// compared, changed runs put in, and their bytes.
static MERGED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Why [`Shadow::merge_under_writes`] last left the caller to wait.
static STALE_WHY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_stale(why: usize) {
    STALE_WHY.store(why, Ordering::Relaxed);
}

/// [`STALE_WHY`] in words (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn stale_why() -> &'static str {
    const WHY: [&str; 4] = [
        "the memory is not watched",
        "the journal does not say what was written",
        "more changed runs than a submission sends up",
        "no snapshot",
    ];
    WHY[STALE_WHY.load(Ordering::Relaxed).min(3)]
}

/// [`MERGED`], taken.
pub(crate) fn merged_stats() -> [u64; 3] {
    [0, 1, 2].map(|i| MERGED[i].swap(0, Ordering::Relaxed))
}

/// The runs of bytes where `now` differs from `was` (of one length), as
/// (offset, bytes) in order: every differing byte is in a run and no equal
/// byte is.
fn changed_runs(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    let n = now.len().min(was.len());
    let mut runs = Vec::new();
    let mut i = 0;
    while i < n {
        // Equal bytes, many at a time while they last (a page looked at
        // under a flight's writes hardly ever differs at all).
        while i + 512 <= n && now[i..i + 512] == was[i..i + 512] {
            i += 512;
        }
        while i + 8 <= n && now[i..i + 8] == was[i..i + 8] {
            i += 8;
        }
        while i < n && now[i] == was[i] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let first = i;
        while i < n && now[i] != was[i] {
            i += 1;
        }
        runs.push((first, i - first));
    }
    runs
}

/// The kernel's page.
const KERNEL_PAGE: usize = 4096;

/// Whether a refresh looks if what counts as written is only what a landing
/// put there, and then sends nothing of it up (`VICTORY_LAND_ECHO=0`: it copies
/// and sends it, as before).
///
/// What shaders wrote comes down, goes into title memory and into the CPU's
/// side of the copy alike. In memory the kernel watches that is a write like
/// any other (it cannot be told as the guards' blocks can, `crate::land`), and
/// the next refresh of it copied the pages and sent them up again: in the dorm
/// 14.4 MB a frame of one copy of 90 MB whose 263 pieces were all fetched and
/// all sent, 28 of 72 MB over the bus in all (run submit-2). Only pages a
/// landing was noted in are compared, 4 KiB at a time: a page that is not the
/// same goes up whole, as before, and so does every other.
fn land_echo() -> bool {
    crate::toggled!("VICTORY_LAND_ECHO")
}

/// Since the last frame-rate line: bytes found to be a landing's alone, and
/// bytes a landing was noted in that were the title's too.
pub(crate) static ECHO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Title memory the title asked for write-combined (the console's 0x400
/// protection bit), as `[start, end)` ([`title_memory_write_combined`]).
static WRITE_COMBINED: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());

// A retained shadow can outlive a decommit and a different mapping at the
// same address. Advance under WRITE_COMBINED's write lock only when coverage
// changes. Leave bit zero to the cached answer and reserve zero for a miss.
static WC_GENERATION: AtomicU64 = AtomicU64::new(2);

/// The title asked for `[at, at + len)` write-combined: its CPU writes the
/// memory and does not read it (reads of such memory are uncached on the
/// console, the GDK's read-back memory is cacheable).
///
/// Kept sorted and merged as disjoint `[start, end)` intervals so `LOOSE`
/// windows spanning adjacent write-combined allocations are recognised as
/// write-combined in O(log N) (`#610` Rank 3).
pub fn title_memory_write_combined(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let (mut lo, mut hi) = (at as u64, (at as u64).saturating_add(len as u64));
    if lo >= hi {
        return;
    }
    let mut all = WRITE_COMBINED.write().unwrap_or_else(|e| e.into_inner());
    let first = all.partition_point(|&(_, b)| b < lo);
    if all.get(first).is_some_and(|&(a, b)| a <= lo && hi <= b) {
        return;
    }
    let mut last = first;
    while last < all.len() && all[last].0 <= hi {
        lo = lo.min(all[last].0);
        hi = hi.max(all[last].1);
        last += 1;
    }
    all.splice(first..last, [(lo, hi)]);
    WC_GENERATION.fetch_add(2, Ordering::Release);
}

/// Forget the released bytes. A coalesced interval may contain several
/// reservations, so the caller resolves MEM_RELEASE before entering here.
pub(crate) fn write_combined_freed(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let mut all = WRITE_COMBINED.write().unwrap_or_else(|e| e.into_inner());
    let at = at as u64;
    let end = at.saturating_add(len as u64);
    let first = all.partition_point(|&(_, b)| b <= at);
    if first >= all.len() || all[first].0 >= end {
        return;
    }
    let mut last = first;
    let mut replacement = Vec::new();
    while last < all.len() && all[last].0 < end {
        let (a, b) = all[last];
        if a < at {
            replacement.push((a, at));
        }
        if b > end {
            replacement.push((end, b));
        }
        last += 1;
    }
    all.splice(first..last, replacement);
    WC_GENERATION.fetch_add(2, Ordering::Release);
}

/// Whether all of `[start, start + len)` lies in write-combined title memory
/// (after coalescing adjacent/overlapping write-combined allocations).
fn is_write_combined(start: u64, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    let end = start.saturating_add(len);
    let all = WRITE_COMBINED.read().unwrap_or_else(|e| e.into_inner());
    let i = all.partition_point(|&(_, b)| b <= start);
    all.get(i).is_some_and(|&(from, to)| from <= start && end <= to)
}

/// Splits `[start, start + len)` into `(non_wc, wc)` sub-ranges where every
/// `(a, b)` in `wc` lies inside `WRITE_COMBINED` and has `b - a >= min_wc`.
/// Returns `None` when no `>= min_wc` write-combined sub-range overlaps
/// (zero-allocation fast path).
pub(crate) fn split_wc_subranges(start: u64, len: u64, min_wc: u64) -> Option<(Vec<(u64, u64)>, Vec<(u64, u64)>)> {
    let end = start.saturating_add(len);
    if len == 0 || len < min_wc {
        return None;
    }
    let all = WRITE_COMBINED.read().unwrap_or_else(|e| e.into_inner());
    let mut i = all.partition_point(|&(_, b)| b <= start);
    if all.get(i).is_none_or(|&(a, _)| a >= end) {
        return None;
    }
    let mut has_qualifying = false;
    let mut scan = i;
    while let Some(&(a, b)) = all.get(scan) {
        if a >= end {
            break;
        }
        let ov_lo = a.max(start);
        let ov_hi = b.min(end);
        if ov_hi.saturating_sub(ov_lo) >= min_wc {
            has_qualifying = true;
            break;
        }
        scan += 1;
    }
    if !has_qualifying {
        return None;
    }
    let mut non_wc = Vec::new();
    let mut wc = Vec::new();
    let mut cursor = start;
    while let Some(&(a, b)) = all.get(i) {
        if a >= end {
            break;
        }
        let ov_lo = a.max(cursor);
        let ov_hi = b.min(end);
        if ov_hi.saturating_sub(ov_lo) >= min_wc {
            if ov_lo > cursor {
                non_wc.push((cursor, ov_lo));
            }
            wc.push((ov_lo, ov_hi));
            cursor = ov_hi;
        }
        if cursor >= end {
            break;
        }
        i += 1;
    }
    if cursor < end {
        non_wc.push((cursor, end));
    }
    Some((non_wc, wc))
}

/// Title memory the title asked for with read-only GPU page protection
/// (`PAGE_GRAPHICS_READONLY` / `PAGE_GRAPHICS_EXECUTE` /
/// `PAGE_GRAPHICS_EXECUTE_READ`, without `PAGE_GRAPHICS_READWRITE` or
/// `PAGE_GRAPHICS_EXECUTE_READWRITE`). Kept sorted and merged as disjoint
/// `[start, end)` intervals.
///
/// On console hardware the GPU MMU forbids shader stores to these pages.
/// A title may still place one large buffer across adjacent regions of
/// different GPU protections (for example a CPU-written constant ring with
/// `PAGE_GRAPHICS_EXECUTE_READ` followed by GPU-written skinning pools with
/// `PAGE_GRAPHICS_READWRITE`) and bind one raw UAV over the whole buffer.
/// Subtracting these read-only intervals from shader UAV write declarations
/// avoids false read-after-write waits on CPU constant fills and skips
/// hashing/comparing pages shaders cannot write.
static GPU_READONLY: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());

/// Lowest start and highest end across `GPU_READONLY` (both 0 when empty), for
/// a lock-free fast path on hot shader write declarations.
static GPU_READONLY_BOUNDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn update_gpu_ro_bounds(all: &[(u64, u64)]) {
    let (lo, hi) = match (all.first(), all.last()) {
        (Some(&(first, _)), Some(&(_, last))) => (first, last),
        _ => (0, 0),
    };
    GPU_READONLY_BOUNDS[0].store(lo, Ordering::Relaxed);
    GPU_READONLY_BOUNDS[1].store(hi, Ordering::Relaxed);
}

/// Bytes of shader UAV write declarations clipped away as GPU-read-only since
/// the last frame-rate line.
pub(crate) static GPU_RO_LEFT: AtomicU64 = AtomicU64::new(0);

/// Records `[at, at + len)` as GPU-read-only title memory.
pub fn title_memory_gpu_readonly(at: usize, len: usize) {
    let Some(end) = (at as u64).checked_add(len as u64) else {
        return;
    };
    let start = at as u64;
    if len == 0 {
        return;
    }
    let mut all = GPU_READONLY.write().unwrap_or_else(|e| e.into_inner());
    let mut merged = Vec::with_capacity(all.len() + 1);
    let mut inserted = false;
    let (mut cur_s, mut cur_e) = (start, end);
    for &(a, b) in all.iter() {
        if b < cur_s {
            merged.push((a, b));
        } else if a > cur_e {
            if !inserted {
                merged.push((cur_s, cur_e));
                inserted = true;
            }
            merged.push((a, b));
        } else {
            cur_s = cur_s.min(a);
            cur_e = cur_e.max(b);
        }
    }
    if !inserted {
        merged.push((cur_s, cur_e));
    }
    *all = merged;
    update_gpu_ro_bounds(&all);
    drop(all);
    tracing::info!(
        start = format_args!("{start:#x}"),
        len = format_args!("{len:#x}"),
        "GPU-read-only title memory noted"
    );
}

/// Removes `[at, at + len)` from GPU-read-only tracking (splitting any larger
/// interval that contains it).
pub fn title_memory_gpu_writable(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let start = at as u64;
    let end = start.saturating_add(len as u64);
    let hi = GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed);
    if hi <= start || GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) >= end {
        return;
    }
    let mut all = GPU_READONLY.write().unwrap_or_else(|e| e.into_inner());
    let mut next = Vec::with_capacity(all.len() + 1);
    for &(a, b) in all.iter() {
        if b <= start || a >= end {
            next.push((a, b));
        } else {
            if a < start {
                next.push((a, start));
            }
            if b > end {
                next.push((end, b));
            }
        }
    }
    *all = next;
    update_gpu_ro_bounds(&all);
}

/// The title let go of `[at, at + len)` (`len` 0: fallback when the caller
/// could not resolve an allocation extent): GPU-read-only intervals in it are
/// forgotten.
pub(crate) fn gpu_readonly_freed(at: usize, len: usize) {
    let start = at as u64;
    if GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) <= start {
        return;
    }
    if len != 0 {
        title_memory_gpu_writable(at, len);
        return;
    }
    let mut all = GPU_READONLY.write().unwrap_or_else(|e| e.into_inner());
    let before = all.len();
    all.retain(|&(a, _)| a != start);
    if all.len() != before {
        update_gpu_ro_bounds(&all);
    }
}

/// Whether `[start, start + len)` overlaps any GPU-read-only region.
#[cfg(test)]
pub(crate) fn overlaps_gpu_readonly(start: u64, len: u64) -> bool {
    let end = start.saturating_add(len);
    if len == 0
        || GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) <= start
        || GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) >= end
    {
        return false;
    }
    let all = GPU_READONLY.read().unwrap_or_else(|e| e.into_inner());
    let i = all.partition_point(|&(_, b)| b <= start);
    all.get(i).is_some_and(|&(a, _)| a < end)
}

/// Subtracts GPU-read-only regions from `[start, start + len)`.
/// Returns `None` when nothing overlaps (fast path, zero allocation), or
/// `Some(remaining)` with the GPU-writable sub-ranges inside `[start, end)`.
fn writable_subranges(start: u64, len: u64) -> Option<Vec<(u64, u64)>> {
    let end = start.saturating_add(len);
    if len == 0
        || GPU_READONLY_BOUNDS[1].load(Ordering::Relaxed) <= start
        || GPU_READONLY_BOUNDS[0].load(Ordering::Relaxed) >= end
    {
        return None;
    }
    let all = GPU_READONLY.read().unwrap_or_else(|e| e.into_inner());
    let mut i = all.partition_point(|&(_, b)| b <= start);
    if all.get(i).is_none_or(|&(a, _)| a >= end) {
        return None;
    }
    let mut out = Vec::new();
    let mut cursor = start;
    while let Some(&(a, b)) = all.get(i) {
        if a >= end {
            break;
        }
        if a > cursor {
            out.push((cursor, a));
        }
        cursor = cursor.max(b.min(end));
        if cursor >= end {
            break;
        }
        i += 1;
    }
    if cursor < end {
        out.push((cursor, end));
    }
    Some(out)
}

/// Whether what shaders write into copies in the card's memory of
/// write-combined title memory stays on the card and is not compared,
/// fetched and merged into title memory (`VICTORY_WC_NO_BACK=1`; off by
/// default: an experiment).
///
/// The write-back of shader writes (`Shadow::gpu_writes`: hashes after
/// sends, compare passes after the lists, fetches of the pieces that differ
/// and their merge into title memory) keeps title memory the newest for the
/// title's CPU. Of what the gameplay frame compared (log
/// coolfox-20261126-184458), seven of the eight largest ranges, about 360 of
/// 730 MB a frame, lie in the title's write-combined memory (protection
/// 0x2404: 2.2 and 3.2 GB), and 36 MB a frame of it came back.
///
/// What it risks, and why it may hold:
/// - The title's CPU reading what shaders wrote there reads older bytes.
///   Write-combined memory is what the CPU writes and the GPU reads; read
///   back it is uncached on the console too, and results the CPU reads go
///   to cacheable memory.
/// - A page the CPU writes goes up whole from title memory (as before) and
///   so takes back what shaders wrote in the same 4 KiB page since: mixed
///   pages lose the shaders' bytes (with the write-back they were in title
///   memory). Not the dwords alone (`send_changed`): the title writing a
///   value it wrote before (a counter set to 0 again) would not go up.
/// - Another host copy of the same bytes (a texture placed there) does not
///   see what shaders wrote through title memory.
fn wc_no_back() -> bool {
    crate::prod_default!("VICTORY_WC_NO_BACK")
}

/// Master kill-switch for Wave 11 Rank #1 (`VICTORY_LAZY_BACK`, default ON):
/// persistent `GPU_RESIDENT_MAP` GPU->GPU forwarding, lazy `PAGE_NOACCESS`
/// `BESIDE` readback, and learned piece-bitmap `writes_pending_in` on `>= 16 MiB`
/// carded heaps.
pub(crate) fn lazy_back() -> bool {
    crate::toggled!("VICTORY_LAZY_BACK")
}

/// Persistent interval map of title-memory ranges whose authoritative bytes
/// live on the GPU in a retired `Shadow` (either a `wc_no_back` WC buffer or a
/// Layer 2 lazy `PAGE_NOACCESS` `BESIDE` piece), kept sorted and non-overlapping.
struct ResidentEntry {
    lo: usize,
    hi: usize,
    writer: std::sync::Weak<Shadow>,
    writer_id: u64,
}

static GPU_RESIDENT_COUNT: AtomicUsize = AtomicUsize::new(0);
static GPU_RESIDENT_BOUNDS: [AtomicUsize; 2] = [AtomicUsize::new(usize::MAX), AtomicUsize::new(0)];
static GPU_RESIDENT_MAP: RwLock<Vec<ResidentEntry>> = RwLock::new(Vec::new());

#[inline]
fn update_gpu_resident_meta(map: &[ResidentEntry]) {
    let (lo, hi) = match (map.first(), map.last()) {
        (Some(f), Some(l)) => (f.lo, l.hi),
        _ => (usize::MAX, 0),
    };
    GPU_RESIDENT_BOUNDS[0].store(lo, Ordering::Release);
    GPU_RESIDENT_BOUNDS[1].store(hi, Ordering::Release);
    GPU_RESIDENT_COUNT.store(map.len(), Ordering::Release);
}

#[inline]
fn gpu_resident_may_overlap(lo: usize, hi: usize) -> bool {
    lo < hi
        && has_gpu_resident()
        && hi > GPU_RESIDENT_BOUNDS[0].load(Ordering::Acquire)
        && lo < GPU_RESIDENT_BOUNDS[1].load(Ordering::Acquire)
}

/// Fast lock-free check: `true` iff at least one range is tracked in `GPU_RESIDENT_MAP`.
#[inline]
pub(crate) fn has_gpu_resident() -> bool {
    GPU_RESIDENT_COUNT.load(Ordering::Acquire) != 0
}

/// Records `[lo, hi)` as GPU-resident in `writer`, replacing any overlapping
/// older intervals and merging adjacent spans of the same writer.
pub(crate) fn gpu_resident_record(writer: &Arc<Shadow>, lo: usize, hi: usize) {
    if lo >= hi || !lazy_back() {
        return;
    }
    let writer_id = writer.id;
    let mut map = GPU_RESIDENT_MAP.write().unwrap_or_else(|e| e.into_inner());
    let p = map.partition_point(|e| e.hi <= lo);
    if p < map.len() && map[p].writer_id == writer_id && map[p].lo <= lo && hi <= map[p].hi && map[p].writer.strong_count() > 0 {
        return;
    }
    // Merge before insertion: an overwritten alias can be followed by
    // the writer's old right tail. Publishing the new end while visiting
    // the alias would then silently drop that still-live tail.
    let (mut new_lo, mut new_hi) = (lo, hi);
    let mut right = None;
    map.retain_mut(|entry| {
        if entry.writer.strong_count() == 0 {
            return false;
        }
        if entry.hi < lo || entry.lo > hi {
            return true;
        }
        if entry.writer_id == writer_id {
            new_lo = new_lo.min(entry.lo);
            new_hi = new_hi.max(entry.hi);
            return false;
        }
        if entry.lo < lo {
            if entry.hi > hi {
                // Only one old interval can straddle both ends.
                right = Some(ResidentEntry {
                    lo: hi,
                    hi: entry.hi,
                    writer: entry.writer.clone(),
                    writer_id: entry.writer_id,
                });
            }
            entry.hi = lo;
            return true;
        }
        if entry.hi > hi {
            entry.lo = hi;
            return true;
        }
        false
    });
    let i = map.partition_point(|e| e.hi <= new_lo);
    map.insert(i, ResidentEntry { lo: new_lo, hi: new_hi, writer: Arc::downgrade(writer), writer_id });
    if let Some(tail) = right {
        map.insert(i + 1, tail);
    }
    update_gpu_resident_meta(&map);
}

/// Removes/clips any `GPU_RESIDENT_MAP` entries overlapping `[lo, hi)`.
pub(crate) fn gpu_resident_invalidate_range(lo: usize, hi: usize) {
    if !gpu_resident_may_overlap(lo, hi) {
        return;
    }
    {
        let map = GPU_RESIDENT_MAP.read().unwrap_or_else(|e| e.into_inner());
        let p = map.partition_point(|e| e.hi <= lo);
        if p == map.len() || map[p].lo >= hi {
            return;
        }
    }
    let mut map = GPU_RESIDENT_MAP.write().unwrap_or_else(|e| e.into_inner());
    let p = map.partition_point(|e| e.hi <= lo);
    if p == map.len() || map[p].lo >= hi {
        return;
    }
    let mut next: Vec<ResidentEntry> = Vec::with_capacity(map.len() + 1);
    for entry in map.drain(..) {
        if entry.writer.strong_count() == 0 {
            continue;
        }
        if entry.hi <= lo || entry.lo >= hi {
            next.push(entry);
            continue;
        }
        if entry.lo < lo {
            next.push(ResidentEntry {
                lo: entry.lo,
                hi: lo,
                writer: entry.writer.clone(),
                writer_id: entry.writer_id,
            });
        }
        if entry.hi > hi {
            next.push(ResidentEntry {
                lo: hi,
                hi: entry.hi,
                writer: entry.writer,
                writer_id: entry.writer_id,
            });
        }
    }
    *map = next;
    update_gpu_resident_meta(&map);
}

/// Removes only `GPU_RESIDENT_MAP` entries owned by `owner_id` (or whose weak
/// owner has already dropped) overlapping `[lo, hi)`. Used by `Shadow::drop`
/// so an older shadow retiring asynchronously on `victory-bury` NEVER wipes a
/// newer live shadow's resident entries at the same VA.
pub(crate) fn gpu_resident_invalidate_owner(owner_id: u64, lo: usize, hi: usize) {
    if !gpu_resident_may_overlap(lo, hi) {
        return;
    }
    {
        let map = GPU_RESIDENT_MAP.read().unwrap_or_else(|e| e.into_inner());
        let p = map.partition_point(|e| e.hi <= lo);
        let hit = map[p..]
            .iter()
            .take_while(|e| e.lo < hi)
            .any(|e| e.writer_id == owner_id || e.writer.strong_count() == 0);
        if !hit {
            return;
        }
    }
    let mut map = GPU_RESIDENT_MAP.write().unwrap_or_else(|e| e.into_inner());
    let before = map.len();
    map.retain(|entry| {
        if entry.writer.strong_count() == 0 {
            return false;
        }
        if entry.writer_id == owner_id && entry.hi > lo && entry.lo < hi {
            return false;
        }
        true
    });
    if map.len() != before {
        update_gpu_resident_meta(&map);
    }
}

/// Batch-invalidates all `GPU_RESIDENT_MAP` entries overlapping any sorted,
/// non-overlapping `(lo, hi)` run yielded by `build_runs` inside bounding
/// envelope `[bound_lo, bound_hi)`. Uses a lock-free bounds check + shared
/// read-lock overlap test so non-overlapping refreshes/merges never acquire
/// the exclusive write lock, and overlapping batches take `write()` once.
pub(crate) fn gpu_resident_invalidate_runs(
    bound_lo: usize,
    bound_hi: usize,
    build_runs: impl FnOnce(&mut Vec<(usize, usize)>),
) {
    if !gpu_resident_may_overlap(bound_lo, bound_hi) {
        return;
    }
    {
        let map = GPU_RESIDENT_MAP.read().unwrap_or_else(|e| e.into_inner());
        let p = map.partition_point(|e| e.hi <= bound_lo);
        if p == map.len() || map[p].lo >= bound_hi {
            return;
        }
    }
    let mut runs: Vec<(usize, usize)> = Vec::new();
    build_runs(&mut runs);
    runs.retain(|&(a, b)| a < b);
    if runs.is_empty() {
        return;
    }
    if runs.len() > 1 {
        runs.sort_unstable_by_key(|&(a, _)| a);
        let mut w = 0usize;
        for r in 1..runs.len() {
            let (a, b) = runs[r];
            if a <= runs[w].1 {
                runs[w].1 = runs[w].1.max(b);
            } else {
                w += 1;
                runs[w] = (a, b);
            }
        }
        runs.truncate(w + 1);
    }
    let min_lo = runs[0].0;
    let max_hi = runs[runs.len() - 1].1;
    let mut map = GPU_RESIDENT_MAP.write().unwrap_or_else(|e| e.into_inner());
    let p = map.partition_point(|e| e.hi <= min_lo);
    if p == map.len() || map[p].lo >= max_hi {
        return;
    }
    let mut next: Vec<ResidentEntry> = Vec::with_capacity(map.len() + runs.len());
    let mut ri = 0usize;
    for entry in map.drain(..) {
        if entry.writer.strong_count() == 0 {
            continue;
        }
        while ri < runs.len() && runs[ri].1 <= entry.lo {
            ri += 1;
        }
        if ri >= runs.len() || runs[ri].0 >= entry.hi {
            next.push(entry);
            continue;
        }
        let mut cur = entry.lo;
        let mut rj = ri;
        while rj < runs.len() && runs[rj].0 < entry.hi {
            let (r_lo, r_hi) = runs[rj];
            if r_lo > cur {
                next.push(ResidentEntry {
                    lo: cur,
                    hi: r_lo,
                    writer: entry.writer.clone(),
                    writer_id: entry.writer_id,
                });
            }
            cur = cur.max(r_hi);
            if cur >= entry.hi {
                break;
            }
            rj += 1;
        }
        if cur < entry.hi {
            next.push(ResidentEntry {
                lo: cur,
                hi: entry.hi,
                writer: entry.writer,
                writer_id: entry.writer_id,
            });
        }
    }
    *map = next;
    update_gpu_resident_meta(&map);
}

/// Visits every live `GPU_RESIDENT_MAP` interval overlapping `[min, max)` with
/// its clipped `[lo, hi)` title range.
pub(crate) fn gpu_resident_for_each_overlapping(
    min: usize,
    max: usize,
    mut f: impl FnMut(&Arc<Shadow>, usize, usize),
) {
    if min >= max || !has_gpu_resident() {
        return;
    }
    let map = GPU_RESIDENT_MAP.read().unwrap_or_else(|e| e.into_inner());
    let p = map.partition_point(|e| e.hi <= min);
    for entry in &map[p..] {
        if entry.lo >= max {
            break;
        }
        if let Some(shadow) = entry.writer.upgrade() {
            let lo = entry.lo.max(min);
            let hi = entry.hi.min(max);
            if lo < hi {
                f(&shadow, lo, hi);
            }
        }
    }
}

/// Wave 11 Rank #1 Layer 3: per-shadow learned 64 KiB piece bitmap for
/// `>= 16 MiB` carded heaps (e.g. 174 MiB skinning+constants heap). Tracks
/// which 64 KiB pieces shaders actually modify (+1 piece halo) and resets if
/// the declared UAV envelope ever expands beyond previously observed bounds.
struct LearnedPieces {
    first_piece: usize,
    total_pieces: usize,
    bits: Box<[AtomicU64]>,
    observed_flights: std::sync::atomic::AtomicU32,
    seen_min: AtomicUsize,
    seen_max: AtomicUsize,
}

impl LearnedPieces {
    const WARMUP_FLIGHTS: u32 = 4;

    fn new(start: u64, len: u64) -> Self {
        let first_piece = start as usize / PIECE;
        let last_piece = (start + len).saturating_sub(1) as usize / PIECE;
        let total_pieces = last_piece.saturating_sub(first_piece) + 1;
        let words = total_pieces.div_ceil(64);
        Self {
            first_piece,
            total_pieces,
            bits: (0..words).map(|_| AtomicU64::new(0)).collect(),
            observed_flights: std::sync::atomic::AtomicU32::new(0),
            seen_min: AtomicUsize::new(usize::MAX),
            seen_max: AtomicUsize::new(0),
        }
    }

    #[inline]
    fn is_ready(&self) -> bool {
        self.observed_flights.load(Ordering::Acquire) >= Self::WARMUP_FLIGHTS
    }

    /// Resets warmup if a newly declared pending UAV range expands outside the
    /// previously observed envelope.
    fn note_pending_range(&self, lo: usize, hi: usize) {
        let mut expanded = false;
        let mut cur_min = self.seen_min.load(Ordering::Relaxed);
        while lo < cur_min {
            match self.seen_min.compare_exchange_weak(cur_min, lo, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => {
                    expanded = true;
                    break;
                }
                Err(v) => cur_min = v,
            }
        }
        let mut cur_max = self.seen_max.load(Ordering::Relaxed);
        while hi > cur_max {
            match self.seen_max.compare_exchange_weak(cur_max, hi, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => {
                    expanded = true;
                    break;
                }
                Err(v) => cur_max = v,
            }
        }
        if expanded {
            self.observed_flights.store(0, Ordering::Release);
        }
    }

    /// Marks `piece` plus a +/- 1 piece halo as GPU-written.
    fn note_written(&self, piece: u32) {
        let p = piece as usize;
        let lo = p.saturating_sub(1);
        let hi = (p + 1).min(self.total_pieces.saturating_sub(1));
        for idx in lo..=hi {
            self.bits[idx / 64].fetch_or(1u64 << (idx % 64), Ordering::Release);
        }
    }

    fn note_flight_completed(&self) {
        let cur = self.observed_flights.load(Ordering::Relaxed);
        if cur < Self::WARMUP_FLIGHTS {
            let _ = self.observed_flights.compare_exchange(
                cur,
                cur + 1,
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
    }

    /// Returns `true` iff any 64 KiB piece overlapping `[from, to)` is marked.
    fn any_set_in(&self, from: usize, to: usize) -> bool {
        if from >= to || self.total_pieces == 0 {
            return false;
        }
        let p_lo = (from / PIECE).saturating_sub(self.first_piece);
        let p_hi = ((to - 1) / PIECE)
            .saturating_sub(self.first_piece)
            .min(self.total_pieces - 1);
        if p_lo > p_hi {
            return false;
        }
        let w_lo = p_lo / 64;
        let w_hi = p_hi / 64;
        for w in w_lo..=w_hi {
            let lo_bit = if w == w_lo { p_lo % 64 } else { 0 };
            let hi_bit = if w == w_hi { p_hi % 64 } else { 63 };
            let mask = if hi_bit - lo_bit == 63 {
                u64::MAX
            } else {
                ((1u64 << (hi_bit - lo_bit + 1)) - 1) << lo_bit
            };
            if (self.bits[w].load(Ordering::Acquire) & mask) != 0 {
                return true;
            }
        }
        false
    }

    /// Appends contiguous title-VA intervals of set 64 KiB pieces overlapping
    /// `[lo, hi)` into `out` via word-level bit scanning.
    fn push_busy_runs(&self, lo: usize, hi: usize, out: &mut Vec<(usize, usize)>) {
        if lo >= hi || self.total_pieces == 0 {
            return;
        }
        let p_lo = (lo / PIECE).saturating_sub(self.first_piece);
        let p_hi = ((hi - 1) / PIECE)
            .saturating_sub(self.first_piece)
            .min(self.total_pieces - 1);
        if p_lo > p_hi {
            return;
        }
        let w_lo = p_lo / 64;
        let w_hi = p_hi / 64;
        let mut run: Option<(usize, usize)> = None;
        for w in w_lo..=w_hi {
            let lo_bit = if w == w_lo { p_lo % 64 } else { 0 };
            let hi_bit = if w == w_hi { p_hi % 64 } else { 63 };
            let mask = if hi_bit - lo_bit == 63 {
                u64::MAX
            } else {
                ((1u64 << (hi_bit - lo_bit + 1)) - 1) << lo_bit
            };
            let mut bits = self.bits[w].load(Ordering::Acquire) & mask;
            if bits == 0 {
                if let Some((ra, rb)) = run.take() {
                    out.push((ra, rb));
                }
                continue;
            }
            let word_base = self.first_piece + w * 64;
            while bits != 0 {
                let start_bit = bits.trailing_zeros() as usize;
                let shifted = bits >> start_bit;
                let len_bits = shifted.trailing_ones() as usize;
                let r_lo = ((word_base + start_bit) * PIECE).max(lo);
                let r_hi = ((word_base + start_bit + len_bits) * PIECE).min(hi);
                if r_lo < r_hi {
                    match run.as_mut() {
                        Some((_, prev_hi)) if *prev_hi == r_lo => *prev_hi = r_hi,
                        Some(_) => {
                            let (ra, rb) = run.replace((r_lo, r_hi)).unwrap();
                            out.push((ra, rb));
                        }
                        None => run = Some((r_lo, r_hi)),
                    }
                }
                let clear_end = start_bit + len_bits;
                if clear_end >= 64 {
                    break;
                }
                bits &= !(((1u64 << len_bits) - 1) << start_bit);
            }
        }
        if let Some((ra, rb)) = run {
            out.push((ra, rb));
        }
    }
}

/// The smallest copy whose shader writes [`wc_no_back`] leaves on the card,
/// in bytes (`VICTORY_WC_NO_BACK_MIN_KB`, 0 unset: all). With `VICTORY_LAZY_BACK=1`
/// (Wave 11 Rank #1 Layer 1), persistent `GPU_RESIDENT_MAP` GPU->GPU forwarding
/// keeps cross-shadow reads coherent, lowering the default from `1024` to `64` KiB.
fn wc_no_back_min() -> u64 {
    static MIN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| {
        let default_kb = if cfg!(test) {
            0
        } else if lazy_back() {
            64
        } else {
            1024
        };
        std::env::var("VICTORY_WC_NO_BACK_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default_kb) * 1024
    })
}

/// The active cutoff for leaving a WC copy's shader writes on the card.
fn wc_no_back_cutoff() -> Option<u64> {
    wc_no_back().then(wc_no_back_min)
}

/// Bytes shaders were declared to write in write-combined copies and that
/// were left on the card ([`wc_no_back`]), since the last frame-rate line.
pub(crate) static WC_LEFT: AtomicU64 = AtomicU64::new(0);

/// Whether a title buffer in write-combined memory gets one copy, in card
/// memory the CPU maps (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, this
/// PC's 4070 SUPER has a 16 GiB one) instead of two sides
/// (`VICTORY_WC_BAR=1`; off by default). Honor the write-back size policy:
/// small shader results can feed title CPU reads or refreshes of other copies.
/// `VICTORY_WC_BAR=2` selects the original policy for comparison.
///
/// Refreshes write title memory into the mapping through the bus (as they
/// write a CPU's side now); shaders read and write the card's memory; there
/// is no CPU's side, no send of what changed (a copy on the card before each
/// submission), no hashes and no compare, and what shaders write stays
/// there as with [`wc_no_back`], whose risks it takes: the CPU reading the
/// mapping would cross the bus a few bytes at a time, so nothing of ours
/// reads it for shader writes. A refresh writes whole pages, so a page the
/// title writes takes back what shaders wrote in it.
///
/// What it costs: the same card memory as the card's side of a copy with
/// two sides, counted with them ([`card_limits`]) and made only while a
/// fifth of the budget is free; the PC's memory of the CPU's side is saved.
/// Copies already made, or turned down for room, keep their two sides or
/// stay in the PC's memory.
fn wc_bar_env() -> Option<&'static str> {
    static MODE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    MODE.get_or_init(|| match std::env::var("VICTORY_WC_BAR") {
        Ok(v) => Some(v),
        Err(_) if !cfg!(test) => Some("1".to_owned()),
        Err(_) => None,
    })
    .as_deref()
}

fn wc_bar(len: u64) -> bool {
    wc_bar_allowed(wc_bar_env(), wc_no_back_cutoff(), len)
}

fn wc_bar_allowed(mode: Option<&str>, cutoff: Option<u64>, len: u64) -> bool {
    match mode {
        Some("1") => cutoff.is_some_and(|min| len >= min),
        Some("2") => true,
        _ => false,
    }
}

/// A buffer of `size` bytes in card memory the CPU maps, for [`wc_bar`],
/// counted with the card sides of copies ([`card_limits`]).
fn wc_mapped_for(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let (_, most) = card_limits();
    if size >= 1 << 30 {
        return None;
    }
    let host = host()?;
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 10 * 8
    {
        return None;
    }
    if CARD_BYTES[0].fetch_add(size, Ordering::Relaxed) + size > most {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let made = host.mapped_card_buffer(size, true);
    if made.is_none() {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
    }
    made
}

/// Whether a refresh of a copy in the card's memory takes, and sends up,
/// the dwords that title memory changed and no others
/// (`VICTORY_SEND_CHANGED=1`; off: the 64 KiB pages written since it last
/// took them, whole). Off since run tile1-0: the room lost its indirect light
/// and geometry exploded; run bis1-0, the same but for this, was right.
///
/// A page that counts as written is mostly not the title's doing, or not all
/// of it: a word the title wrote, and around it what shaders wrote and the
/// title never touched; or only what the relay put into title memory, which
/// the card and the CPU's side hold already ([`Shadow::card_merge_relay`]).
/// Sent up whole, such a page goes over whatever the card holds there that
/// did not come back yet, or never will (a write through a view nobody
/// declared): what stood on the card, newer, was gone.
///
/// What it rests on: the CPU's side is what the card's side was last known
/// to hold, for every range no shader may be writing (no refresh touches
/// the others). So a dword goes up only if title memory holds another value
/// of it than the CPU's side, which then holds it too; title memory is read
/// once, what is compared is what is stored and sent. Dwords, not bytes:
/// Since the last frame-rate line, of pages taken into `changes_only` copies in
/// the card's memory: bytes compared, those of pages that held the same, bytes
/// to go up, and the runs they are.
static SEND: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// [`SEND`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn send_stats() -> [u64; 4] {
    [0, 1, 2, 3].map(|i| SEND[i].swap(0, Ordering::Relaxed))
}

/// Since the last frame-rate line: pieces put back by [`put_changed`], the
/// writes they took, the bytes written, and the pieces whose runs were
/// joined over bytes that had not changed.
pub(crate) static PUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The dwords (of title memory from `at` on) where `merged` differs from
/// `title`, as (offset, bytes) in order, joined where at most `gap` bytes
/// lie between.
fn dword_runs(at: usize, title: &[u8], merged: &[u8], gap: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (from, n) in changed_runs(merged, title) {
        // Shaders write dwords: the whole of each.
        let lo = ((at + from) & !3).max(at) - at;
        let hi = ((at + from + n + 3) & !3).min(at + title.len()) - at;
        match runs.last_mut() {
            Some((a, len)) if lo <= *a + *len + gap => *len = (*len).max(hi - *a),
            _ => runs.push((lo, hi - lo)),
        }
    }
    runs
}

/// [`dword_runs`] with no gap, the fast way where it can be: a frame compares
/// 12 MB this way and finds 80,000 runs.
fn word_runs(at: usize, title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if at.is_multiple_of(4) && title.len().is_multiple_of(4) && title.len() == held.len() && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2, and the lengths are the same.
        return unsafe { word_runs_avx2(title, held) };
    }
    dword_runs(at, title, held, 0)
}

/// # Safety
/// AVX2, and two slices of one length, whole words.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn word_runs_avx2(title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    use std::arch::x86_64::*;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut push = |from: usize, len: usize| match runs.last_mut() {
        Some((a, n)) if *a + *n == from => *n += len,
        _ => {
            if runs.is_empty() {
                runs.reserve(128);
            }
            runs.push((from, len));
        }
    };
    let n = title.len();
    let mut i = 0;
    while i + 256 <= n {
        let mut differ = 0u64;
        for k in 0..8 {
            // SAFETY: inside both slices (`i + 256 <= n`).
            let same = unsafe {
                _mm256_cmpeq_epi32(
                    _mm256_loadu_si256(title.as_ptr().add(i + 32 * k).cast()),
                    _mm256_loadu_si256(held.as_ptr().add(i + 32 * k).cast()),
                )
            };
            differ |= u64::from(!_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u8) << (8 * k);
        }
        while differ != 0 {
            let first = differ.trailing_zeros();
            let count = (differ >> first).trailing_ones();
            push(i + 4 * first as usize, 4 * count as usize);
            if first + count >= 64 {
                break;
            }
            differ &= u64::MAX << (first + count);
        }
        i += 256;
    }
    while i + 4 <= n {
        if title[i..i + 4] != held[i..i + 4] {
            push(i, 4);
        }
        i += 4;
    }
    runs
}

/// Compact inline-first storage for changed `(offset, len)` runs within a
/// single 64 KiB page (`Shadow::merge_page_under_writes`). Keeps up to 4
/// disjoint runs inline without heap allocation or cross-thread deallocation;
/// spills to `Heap` only when a single 64 KiB page has > 4 disjoint runs.
enum PageRuns {
    Inline { buf: [(u32, u32); 4], len: u8 },
    Heap(Vec<(u32, u32)>),
}

impl PageRuns {
    const EMPTY: Self = Self::Inline { buf: [(0, 0); 4], len: 0 };

    #[inline]
    fn from_usize_runs(runs: &[(usize, usize)]) -> Self {
        if runs.len() <= 4 {
            let mut buf = [(0u32, 0u32); 4];
            for (dst, &(r, m)) in buf.iter_mut().zip(runs.iter()) {
                *dst = (r as u32, m as u32);
            }
            Self::Inline { buf, len: runs.len() as u8 }
        } else {
            Self::Heap(runs.iter().map(|&(r, m)| (r as u32, m as u32)).collect())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[(u32, u32)] {
        match self {
            Self::Inline { buf, len } => &buf[..*len as usize],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Fused single-pass [`word_runs`] + in-place update of `held` from `title`:
/// writes each differing 32-byte AVX2 chunk into `held` during the compare
/// pass itself, avoiding a second pass and tens of thousands of tiny
/// `copy_from_slice` calls per frame.
#[cfg_attr(not(test), allow(dead_code))]
fn word_runs_and_update(at: usize, title: &[u8], held: &mut [u8]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    word_runs_and_update_into(at, title, held, 0, &mut runs);
    runs
}

/// Zero-allocation variant of [`word_runs_and_update`]: appends `(off + r, m)`
/// directly into `out` (coalescing only strictly adjacent runs with zero gap
/// bridging), eliminating per-sub-span `Vec` allocation and secondary merge
/// loops in [`Shadow::merge_page_under_writes`].
fn word_runs_and_update_into(
    at: usize,
    title: &[u8],
    held: &mut [u8],
    off: usize,
    out: &mut Vec<(usize, usize)>,
) {
    #[cfg(target_arch = "x86_64")]
    if at.is_multiple_of(4)
        && title.len().is_multiple_of(4)
        && title.len() == held.len()
        && std::arch::is_x86_feature_detected!("avx2")
    {
        // SAFETY: the processor has AVX2, and the lengths are the same.
        unsafe { word_runs_and_update_into_avx2(title, held, off, out) };
        return;
    }
    let runs = dword_runs(at, title, held, 0);
    for (a, len) in runs {
        held[a..a + len].copy_from_slice(&title[a..a + len]);
        let r_abs = off + a;
        match out.last_mut() {
            Some((prev_r, prev_m)) if *prev_r + *prev_m == r_abs => *prev_m += len,
            _ => out.push((r_abs, len)),
        }
    }
}

/// # Safety
/// AVX2, and two slices of one length, whole words.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn word_runs_and_update_into_avx2(
    title: &[u8],
    held: &mut [u8],
    off: usize,
    out: &mut Vec<(usize, usize)>,
) {
    use std::arch::x86_64::*;
    let mut push = |from: usize, len: usize| match out.last_mut() {
        Some((a, n)) if *a + *n == from => *n += len,
        _ => {
            if out.is_empty() {
                out.reserve(128);
            }
            out.push((from, len));
        }
    };
    let n = title.len();
    let mut i = 0;
    while i + 256 <= n {
        let mut differ = 0u64;
        for k in 0..8 {
            // SAFETY: inside both slices (`i + 256 <= n`).
            let mask = unsafe {
                let tv = _mm256_loadu_si256(title.as_ptr().add(i + 32 * k).cast());
                let hp = held.as_mut_ptr().add(i + 32 * k).cast();
                let hv = _mm256_loadu_si256(hp);
                let same = _mm256_cmpeq_epi32(tv, hv);
                let m = !_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u8;
                if m != 0 {
                    // Matching dwords in `tv` equal `hv`, so storing all 32
                    // bytes updates only the differing dwords in one instruction.
                    _mm256_storeu_si256(hp, tv);
                }
                m
            };
            differ |= u64::from(mask) << (8 * k);
        }
        if differ == u64::MAX {
            push(off + i, 256);
        } else {
            while differ != 0 {
                let first = differ.trailing_zeros();
                let count = (differ >> first).trailing_ones();
                push(off + i + 4 * first as usize, 4 * count as usize);
                if first + count >= 64 {
                    break;
                }
                differ &= u64::MAX << (first + count);
            }
        }
        i += 256;
    }
    while i + 4 <= n {
        if title[i..i + 4] != held[i..i + 4] {
            held[i..i + 4].copy_from_slice(&title[i..i + 4]);
            push(off + i, 4);
        }
        i += 4;
    }
}

/// Whether the pages of [`Shadow::merge_under_writes`] are compared on several
/// threads (`VICTORY_UNDER_WIDE=0`: on the submitting one).
fn under_wide() -> bool {
    crate::toggled!("VICTORY_UNDER_WIDE")
}

/// What shaders wrote goes into title memory from `at` on: `title` is what
/// was read there, `merged` the same with their bytes put in. Only the
/// dwords that differ are written. The whole stretch from the first changed
/// byte to the last was: between the read and the write the title's own
/// threads, or data streamed in, may have written the bytes between (a heap
/// holds what shaders write beside what the CPU does), and those writes were
/// undone. Beside running title threads (the relay) that is a piece of
/// memory going back in time now and then: runs pool1, blame1 and seriess2
/// ended in the title decoding garbage.
///
/// shortcut: a piece with very many runs has them joined over small gaps,
/// where the old race is left.
fn put_changed(at: usize, title: &[u8], merged: &[u8]) -> usize {
    // A size answered at the builder's call stays: the builder's own store
    // lands frames later (`crate::dxr`).
    let kept = crate::dxr::keep_answers(at, title, merged);
    let merged = kept.as_deref().unwrap_or(merged);
    crate::watch::landing(at, title.len());
    if crate::safecopy::on() {
        PUT[0].fetch_add(1, Ordering::Relaxed);
        PUT[2].fetch_add(merged.len() as u64, Ordering::Relaxed);
        let since = crate::watch::changes();
        // SAFETY: title memory; a page of it that is not there fails the
        // put, and the rest is put page by page.
        if unsafe { crate::safecopy::put_changed(at as *mut u8, title, merged) } {
            crate::watch::landed_direct_range(at, merged.len());
            return merged.len();
        }
        let mut from = 0;
        while from < merged.len() {
            let n = (4096 - (at + from) % 4096).min(merged.len() - from);
            let (was, now) = (&title[from..from + n], &merged[from..from + n]);
            // SAFETY: as above.
            let put = || unsafe { crate::safecopy::put_changed((at + from) as *mut u8, was, now) };
            // A page that is away only while the runtime changes a mapping
            // beside it gets its bytes when that is done.
            if !put() && !crate::watch::again_after_change(since, put) {
                crate::watch::lost("what shaders wrote", at + from, n);
            }
            from += n;
        }
        crate::watch::landed_direct_range(at, merged.len());
        return merged.len();
    }
    let mut runs = word_runs(at, title, merged);
    if runs.len() > 64 {
        runs = dword_runs(at, title, merged, 32);
        PUT[3].fetch_add(1, Ordering::Relaxed);
    }
    let mut written = 0;
    for &(from, n) in &runs {
        crate::host::write_mapped((at + from) as *mut u8, merged[from..].as_ptr(), n);
        written += n;
    }
    if written > 0 {
        crate::watch::landed_direct_range(at, merged.len());
    }
    PUT[0].fetch_add(1, Ordering::Relaxed);
    PUT[1].fetch_add(runs.len() as u64, Ordering::Relaxed);
    PUT[2].fetch_add(written as u64, Ordering::Relaxed);
    written
}

/// For `crate::land`'s measurement: a piece as [`Shadow::card_merge_relay`]
/// lands it without `VICTORY_LAND`: `n` bytes at `now`, `held` what the CPU's
/// side held, both the caller's alone.
#[cfg(test)]
pub(crate) fn land_as_before(start: usize, now: usize, held: usize, n: usize, title: &mut Vec<u8>) {
    // SAFETY: the caller's.
    let (gpu, held) = unsafe { (std::slice::from_raw_parts(now as *const u8, n), std::slice::from_raw_parts_mut(held as *mut u8, n)) };
    let Some(first) = first_difference(gpu, held) else {
        return;
    };
    let last = last_difference(gpu, held).unwrap_or(first);
    let n = last + 1 - first;
    title.clear();
    title.resize(n, 0);
    assert!(crate::host::read_into((start + first) as *const u8, title));
    let was = title.clone();
    if merge_piece(&gpu[first..=last], &mut held[first..=last], title) {
        put_changed(start + first, &was, title);
    }
}

#[cfg(test)]
#[path = "../tests/unit/shadow/merge_tests.rs"]
mod merge_tests;

/// Host copies alive (also those only a list, a descriptor pass or a
/// snapshot still holds) and the bytes of title memory they copy.
static LIVE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// 2 KiB L1d-resident counting Bloom filter over `Arc::as_ptr(shadow)` keys
/// currently having `has_pending == true` (`W5-A1`), eliminating ~23k–54k/frame
/// random DRAM `Shadow::writes_pending()` pointer chases in `Batch::copy_spans`.
static PENDING_SHADOW_BLOOM: [std::sync::atomic::AtomicU32; 512] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 512];
static PENDING_SHADOW_TOTAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[inline(always)]
fn pending_bloom_slot(key: usize) -> usize {
    (((key >> 5) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 55) as usize & 511
}

/// Fast L1d pre-filter for [`Shadow::writes_pending`]: returns `false` with
/// zero false negatives whenever no shadow in `key`'s Bloom bucket (or globally)
/// currently has `has_pending == true`.
#[inline(always)]
pub(crate) fn maybe_writes_pending(key: usize) -> bool {
    PENDING_SHADOW_TOTAL.load(Ordering::Acquire) != 0
        && PENDING_SHADOW_BLOOM[pending_bloom_slot(key)].load(Ordering::Acquire) != 0
}

impl Drop for Shadow {
    fn drop(&mut self) {
        self.set_has_pending_false();
        if self.place.is_some() {
            // Never counted with the copies (`Shadow::placed`).
            crate::inplace::gone(self.window, self.len);
            return;
        }
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(self.len, Ordering::Relaxed);
        if self.written.load(Ordering::Relaxed) && has_gpu_resident() {
            gpu_resident_invalidate_owner(self.id, self.start as usize, (self.start + self.len) as usize);
        }
        let window = self.window;
        if self.mapped && window {
            WINDOW_MAPPED_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        } else if self.mapped {
            // A write-combined buffer's (`wc_bar`), counted with card sides.
            CARD_BYTES[0].fetch_sub(self.width(), Ordering::Relaxed);
        }
        // Zero recycled BAR pool slots on the background retirement thread
        // (`victory-bury`) before `BarHeapSlot::drop` returns the range to
        // `BAR_HEAPS`, eliminating 5–16 ms PCIe BAR zeroing stalls on hot
        // `victory-list-*` threads when a slot is reused.
        if self.mapped
            && !self.data.is_null()
            && let Some(slot) = self.bar_slot.as_mut()
            && self.len == slot.len
            && crate::host::references(&self.buffer) == 1
        {
            // SAFETY: `self.buffer` is still alive during `Drop::drop` with
            // refcount == 1 (no external COM reference outlives `Shadow`),
            // `self.data` is its uniquely owned persistent mapping of `self.len`
            // bytes, and GPU work referencing this retired shadow has already
            // completed.
            unsafe { std::ptr::write_bytes(self.data, 0, self.len as usize) };
            slot.prezeroed = true;
            slot.cached = Some((self.buffer.clone(), self.data as usize));
        }
        if let Some(card) = &mut self.card {
            if card.arena == Arena::OnCard {
                ARENA_CARD_BYTES.fetch_sub(card.size, Ordering::Relaxed);
            } else if card.arena == Arena::Spilled {
                ARENA_SPILLED_BYTES.fetch_sub(card.size, Ordering::Relaxed);
            } else if window {
                WINDOW_CARD_BYTES.fetch_sub(card.size, Ordering::Relaxed);
            } else {
                CARD_BYTES[0].fetch_sub(card.size, Ordering::Relaxed);
            }
            if card.before.get_mut().is_some() {
                CARD_BYTES[1].fetch_sub(card_hash_bytes(card.size), Ordering::Relaxed);
            }
        }
    }
}

/// The 64 KiB pieces, cut at multiples of 64 KiB of title memory, that
/// hold offsets `[from, to)` of a copy of memory from `start` on
/// (`from < to`); piece 0 holds offset 0.
fn pieces_of(start: usize, from: usize, to: usize) -> std::ops::Range<usize> {
    let first = start / PIECE;
    (start + from) / PIECE - first..(start + to - 1) / PIECE - first + 1
}

/// The offsets that piece `piece` holds of a copy of `len` bytes of memory
/// from `start` on.
fn piece_at(start: usize, len: usize, piece: usize) -> (usize, usize) {
    let first = start / PIECE;
    let lo = ((first + piece) * PIECE).saturating_sub(start);
    let hi = ((first + piece + 1) * PIECE - start).min(len);
    (lo, hi)
}

#[cfg(test)]
#[path = "../tests/unit/shadow/piece_tests.rs"]
mod piece_tests;

/// The pages of `[a, e)` (title addresses, `a < e`) that a copy whose
/// first page is `base` must take from title memory before it holds the
/// title's bytes: those it never took (`copied` 0), whether or not the
/// title wrote them since tracking began, and those `written` (as
/// `crate::watch::writes` gives it, by page in order) shows written after
/// the copy took them. As [`Shadow::copy_stale`] decides it.
///
/// [`Shadow::stale_under_writes`] and [`Shadow::merge_under_writes`] looked
/// at `written` alone, so a page of a range shaders may be writing that the
/// copy never took, and the title had not written lately, was neither
/// merged nor a reason to settle; the refresh leaves such ranges alone, and
/// shaders read zeros there (fxceless/victory-fork#206: missing geometry
/// with `VICTORY_LATE_WAIT`/`VICTORY_RELAY`).
#[cfg(test)]
fn stale_pages_in(base: usize, copied: &[u64], a: usize, e: usize, written: &[(usize, u64)]) -> Vec<usize> {
    let lo = (a / PAGE).max(base);
    let hi = e.div_ceil(PAGE).min(base + copied.len());
    if lo >= hi {
        return Vec::new();
    }
    // `written`: by page, each once.
    let mut wi = written.partition_point(|&(p, _)| p < lo);
    let mut out = Vec::new();
    for page in lo..hi {
        let at = copied[page - base];
        if at == 0 {
            out.push(page);
            continue;
        }
        while wi < written.len() && written[wi].0 < page {
            wi += 1;
        }
        if wi < written.len() && written[wi].0 == page && written[wi].1 > at {
            out.push(page);
        }
    }
    out
}

fn has_stale_page_atomic(base: usize, copied: &[AtomicU64], a: usize, e: usize, written: &[(usize, u64)]) -> bool {
    let first = (a / PAGE).max(base);
    let last = e.div_ceil(PAGE).min(base + copied.len());
    if first >= last {
        return false;
    }
    let mut wi = written.partition_point(|&(p, _)| p < first);
    for page in first..last {
        let taken = copied[page - base].load(Ordering::Acquire);
        while wi < written.len() && written[wi].0 < page {
            wi += 1;
        }
        if taken == 0 || (wi < written.len() && written[wi].0 == page && written[wi].1 > taken) {
            return true;
        }
    }
    false
}

/// `runs` (from, to, whether the copy held it before), cut in those of pages
/// held before (`pages`: page number and asking, in order) to the parts of
/// each page that were written since (`parts`: a bit for each 4 KiB).
fn by_parts(runs: Vec<(usize, usize, bool)>, pages: &[(usize, u64)], parts: &[u16]) -> Vec<(usize, usize, bool)> {
    const PART: usize = PAGE / 16;
    if parts.iter().all(|&p| p == u16::MAX) {
        return runs;
    }
    let mut out: Vec<(usize, usize, bool)> = Vec::with_capacity(runs.len() + pages.len());
    let mut pages = pages.iter().zip(parts).peekable();
    for (from, to, known) in runs {
        if !known {
            out.push((from, to, known));
            continue;
        }
        while let Some((&(page, _), &parts)) = pages.next_if(|((page, _), _)| page * PAGE < to) {
            for (first, past) in crate::watch::part_runs(parts) {
                let (a, b) = ((page * PAGE + first * PART).max(from), (page * PAGE + past * PART).min(to));
                if a >= b {
                    continue;
                }
                match out.last_mut() {
                    Some((_, end, true)) if *end == a => *end = b,
                    _ => out.push((a, b, true)),
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/shadow/landing_tests.rs"]
mod landing_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/parts_tests.rs"]
mod parts_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/stale_tests.rs"]
mod stale_tests;

/// Copies of windows outside buffers let go since the start, and their
/// bytes.
static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// For the memory line: the windows let go since the start and their
/// bytes, and of the bytes of the windows alive, how many lie between the
/// lowest and the highest address ever asked for in each.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn windows() -> [u64; 3] {
    let asked: u64 = {
        let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        loose
            .values()
            .map(|s| {
                let low = s.asked[0].load(Ordering::Relaxed);
                let high = s.asked[1].load(Ordering::Relaxed);
                high.saturating_sub(low)
            })
            .sum()
    };
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed), asked]
}

/// For the memory line, of the windows alive: the bytes of their pages
/// ever copied from title memory (the rest of each window is memory the
/// host zeroed and nothing read: what a window made no bigger than what is
/// read would not hold); the windows a descriptor slot shows and their
/// bytes (they stay until the title writes the slot again); the windows a
/// list or a pass over the heap holds and their bytes; the windows asked
/// for without a length (root views, which keep the 4 MiB grid) and their
/// bytes; and the window grid in bytes ([`window`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn window_use() -> [u64; 8] {
    let mut out = [0u64; 8];
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    for s in loose.values() {
        let pages = s.copied.iter().filter(|at| at.load(Ordering::Relaxed) != 0).count() as u64;
        out[0] += (pages * PAGE as u64).min(s.len);
        if crate::host::references(&s.buffer) > 1 {
            out[1] += 1;
            out[2] += s.len;
        }
        if Arc::strong_count(s) > 1 {
            out[3] += 1;
            out[4] += s.len;
        }
        if s.unsized_asks.load(Ordering::Relaxed) > 0 {
            out[5] += 1;
            out[6] += s.len;
        }
    }
    out[7] = window();
    out
}

/// Lets go of the copies of windows outside buffers that nothing names any
/// more. They were never freed, and the world's streaming keeps asking for
/// new ones: 648 windows (2.8 GB) when the cutscene began, 974 (4.3 GB)
/// eight minutes later (run 24). A window goes when
/// - only the table of windows holds its copy: no list not yet reset reads
///   or writes it, no pass over the heap keeps its range, no submission is
///   comparing it;
/// - only the copy holds its host buffer: no descriptor slot views it (a
///   slot keeps the buffer it views, `HostHeap::kept`), so no draw can read
///   it through a slot made earlier;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// Selects oldest-first (`used` ascending) cold-window candidates until their
/// cumulative bytes reach `budget_bytes` (always taking at least one candidate
/// if non-empty and `budget_bytes > 0` so a single large window cannot starve
/// Red-zone reclamation).
fn select_red_zone_lru<K: Copy>(candidates: &mut [(u64, u64, K)], budget_bytes: u64) -> Vec<K> {
    if budget_bytes == 0 || candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_unstable_by_key(|&(used, _, _)| used);
    let mut picked = Vec::new();
    let mut bytes = 0u64;
    for &(_, len, key) in candidates.iter() {
        if !picked.is_empty() && bytes.saturating_add(len) > budget_bytes {
            break;
        }
        picked.push(key);
        bytes = bytes.saturating_add(len);
        if bytes >= budget_bytes {
            break;
        }
    }
    picked
}

pub(crate) fn file_cpu_hud_bytes() -> (u64, u64) {
    file_cpu::hud_bytes()
}

/// Effective idle timeout and Red-zone LRU eviction eligibility for card-local
/// VRAM `LOOSE` buffer windows (`s.card.is_some()`).
///
/// When GPU VRAM has free room and OS commit is not critical (`!card_pressured`),
/// soft host physical-RAM pressure (`MemoryZone::Red` on 32 GiB PCs) must NOT
/// evict active VRAM buffer windows after 1.5 s: their CPU mirrors are already
/// capped in sparse `file_cpu`, so evicting VRAM buffers frees almost zero host
/// RAM while triggering 250-514 MiB/s GPU re-allocation & re-upload stalls.
pub(crate) fn card_window_evict_policy(
    zone: crate::host::MemoryZone,
    idle_ms: u64,
    card_ms: u64,
    card_pressured: bool,
) -> (u64, bool) {
    if card_pressured {
        let ms = if card_ms > 0 { idle_ms.min(card_ms) } else { idle_ms };
        (ms, zone == crate::host::MemoryZone::Red)
    } else {
        let ms = if card_ms > 0 { card_ms } else { idle_ms.clamp(15_000, 60_000) };
        (ms, false)
    }
}

/// `[CARD_BYTES[0], WINDOW_MAPPED_BYTES, BAR_HEAPS_total, WINDOW_CARD_BYTES, ARENA_CARD_BYTES]`
/// for `hostmem::log_line` (`Wave 21 Track E`).
#[cfg(windows)]
pub(crate) fn copies_card_breakdown() -> [u64; 5] {
    bar_pool::copies_card_breakdown()
}

/// Per-window idle eviction timeout (ms) for a loose window in `let_go_idle`:
/// - Unwritten windows superseded by a longer tail (`superseded && !written`)
///   evict after `0 ms` (still gated on `IDLE_FRAMES = 4` + `evictable(s)`).
/// - Card-copied (`DEFAULT` VRAM) windows use `card_idle_ms`.
/// - BAR-mapped (`GPU_UPLOAD`) windows pinning a sparse (`<= 4 MiB` used) BAR
///   heap while `sparse_bias` is active tighten to `<= 10_000 ms` so pinned
///   `12 MiB` BAR heaps empty and return to Windows instead of holding `2+ GiB`
///   of slack.
/// - PC-spilled (`SHARED` L0) loose windows tighten to `<= 5_000 ms` whenever
///   DXGI shared GPU memory exceeds `2 GiB` (`shared_high`), preventing the
///   4+ GiB system-RAM spill seen once VRAM nears 90%.
#[allow(clippy::too_many_arguments)]
fn loose_window_idle_ms(
    is_card: bool,
    is_mapped: bool,
    in_sparse_bar_heap: bool,
    superseded: bool,
    written: bool,
    idle_ms: u64,
    card_idle_ms: u64,
    sparse_bias: bool,
    shared_high: bool,
) -> u64 {
    if superseded && !written {
        0
    } else if is_card {
        card_idle_ms
    } else if is_mapped {
        if sparse_bias && in_sparse_bar_heap {
            idle_ms.min(card_idle_ms).min(10_000)
        } else {
            idle_ms
        }
    } else if shared_high {
        idle_ms.min(2_500)
    } else {
        idle_ms
    }
}

/// Keys in `keys` that are strictly shorter tails ending at `start + len`
/// (`s2 > start && s2 + l2 == start + len`), superseded once `(start, len)`
/// is inserted into `LOOSE`.
fn superseded_tail_keys(
    keys: impl IntoIterator<Item = (u64, u64)>,
    start: u64,
    len: u64,
) -> Vec<(u64, u64)> {
    let end = start.saturating_add(len);
    keys.into_iter()
        .filter(|&(s2, l2)| s2 > start && l2 > 0 && s2.saturating_add(l2) == end)
        .collect()
}

/// The next read of that memory makes a new copy and copies the window
/// again. Called on `victory-sweep` (or before submission if fallback).
pub(crate) fn let_go_idle() {
    const IDLE_FRAMES: u64 = 4;
    const RED_ZONE_MIN_AGE_MS: u64 = 1_500;
    const RED_ZONE_EVICT_CAP: u64 = 256 << 20;
    const SHARED_HIGH_EVICT_CAP: u64 = 512 << 20;
    const SPARSE_BAR_MAX_IN_USE: u64 = 4 << 20;
    const BAR_SLACK_BIAS_BYTES: u64 = 768 << 20;
    const SHARED_HIGH_BYTES: u64 = 2 << 30;
    if CardCpu::file_enabled() { file_cpu::report(); }
    report_bar_heaps();
    let (zone, idle_ms) = crate::host::ram_watermark();
    let active_pressure = crate::residency::pressured() || zone != crate::host::MemoryZone::Green;
    let card_pressured = !crate::resource::room_lately() || crate::residency::critical_commit();
    let (bar_slack, sparse_heaps) = bar_pool::sparse_bar_heap_ids(SPARSE_BAR_MAX_IN_USE);
    let sparse_bias = !sparse_heaps.is_empty()
        && (bar_slack > BAR_SLACK_BIAS_BYTES
            || crate::host::current_vram_zone() != crate::host::VramZone::Green);
    let shared_high = crate::host::host()
        .and_then(|h| h.video_memory())
        .is_some_and(|[_, _, _, shared_used]| shared_used > SHARED_HIGH_BYTES);
    let red_evict_cap = if shared_high {
        SHARED_HIGH_EVICT_CAP
    } else {
        RED_ZONE_EVICT_CAP
    };
    // GPU-side BAR/EXACT slab pools live in VRAM/shared-BAR: only flush them
    // aggressively when VRAM is tight or commit is critical, not every second
    // under normal 32 GiB driving.
    trim_bar_heaps(card_pressured);
    trim_exact_pool(card_pressured);
    let snap_cap = match zone {
        crate::host::MemoryZone::Red => 8 << 20,
        crate::host::MemoryZone::Yellow => 16 << 20,
        crate::host::MemoryZone::Green => snapshot_pool_cap_bytes(),
    };
    trim_snapshot_pool(snap_cap);
    if card_pressured || shared_high {
        trim_loose_spares();
    }
    if active_pressure && CardCpu::file_enabled() {
        let cap = if zone == crate::host::MemoryZone::Red {
            512 << 20
        } else {
            1536 << 20
        };
        file_cpu::trim_to(cap);
    }
    let gone: Vec<Arc<Shadow>> = {
        let card_ms = card_windows_idle_ms();
        let (card_idle_ms, card_red_lru) =
            card_window_evict_policy(zone, idle_ms, card_ms, card_pressured);
        // Classify the first condition that prevents eviction. Use the existing checks in
        // order so the census adds no COM reference queries or reads of GPU memory.
        let report = crate::asked_for!("VICTORY_WINDOW_SWEEP_STATS");
        let evictable = |s: &Arc<Shadow>| {
            Arc::strong_count(s) == 1
                && crate::host::references(&s.buffer) == 1
                && !s.card.as_ref().is_some_and(|c| c.staging.shared().is_some_and(|b| crate::host::references(b) != 1))
        };
        // Fast path under shared read lock: if no window is currently both old
        // and unreferenced (and we are not in Red-zone incremental LRU trim),
        // avoid taking `LOOSE.write()` and avoid bumping `LOOSE_CHANGED`.
        let (maybe_evict, red_candidates): (Vec<(u64, u64)>, Vec<(u64, u64, (u64, u64))>) = {
            let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
            if map.is_empty() {
                return;
            }
            let mut bytes = [0u64; 4];
            let mut maybe = Vec::new();
            let mut red = Vec::new();
            let mut age_bytes = 0u64;
            for (&key, s) in map.iter() {
                let used = s.used.load(Ordering::Relaxed);
                let is_card = s.card.is_some();
                let in_sparse = s
                    .bar_slot
                    .as_ref()
                    .is_some_and(|slot| sparse_heaps.contains(&slot.heap_id));
                let ms = loose_window_idle_ms(
                    is_card,
                    s.mapped,
                    in_sparse,
                    s.superseded.load(Ordering::Relaxed),
                    s.written.load(Ordering::Relaxed),
                    idle_ms,
                    card_idle_ms,
                    sparse_bias,
                    shared_high,
                );
                if crate::host::long_ago(used, ms, IDLE_FRAMES) {
                    if evictable(s) {
                        maybe.push(key);
                        age_bytes = age_bytes.saturating_add(s.len);
                        if report { bytes[3] += s.len; }
                    } else if report {
                        if Arc::strong_count(s) != 1 {
                            bytes[0] += s.len;
                        } else {
                            bytes[2] += s.len;
                        }
                    }
                } else {
                    let red_eligible = if is_card {
                        card_red_lru
                    } else {
                        zone == crate::host::MemoryZone::Red
                    };
                    if red_eligible
                        && crate::host::long_ago(used, RED_ZONE_MIN_AGE_MS, IDLE_FRAMES)
                        && evictable(s)
                    {
                        red.push((used, s.len, key));
                    }
                    if report {
                        if Arc::strong_count(s) != 1 {
                            bytes[0] += s.len;
                        } else {
                            bytes[1] += s.len;
                        }
                    }
                }
            }
            if report && maybe.is_empty() && red.is_empty() {
                tracing::info!(windows = map.len(), idle_ms, shadow_ref_bytes = bytes[0], recent_bytes = bytes[1],
                    resource_ref_bytes = bytes[2], evictable_bytes = bytes[3], "loose window eviction census");
            }
            // Only collect Red-zone LRU top-up up to `red_evict_cap` total per sweep.
            let red_budget = red_evict_cap.saturating_sub(age_bytes);
            if red_budget == 0 {
                red.clear();
            }
            (maybe, red)
        };
        if maybe_evict.is_empty() && red_candidates.is_empty() {
            Vec::new()
        } else {
            // Held from the re-check to the removal: `loose` hands a copy out
            // under the same lock, so none is handed out in between.
            let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
            // Bump before re-checking `strong_count` so TLS `FOUND`/RCU snapshot
            // readers cannot upgrade an evicted window concurrently.
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
            let mut idle = Vec::new();
            let mut evicted_bytes = 0u64;
            for key in maybe_evict {
                let Some(s) = map.get(&key) else { continue };
                let in_sparse = s
                    .bar_slot
                    .as_ref()
                    .is_some_and(|slot| sparse_heaps.contains(&slot.heap_id));
                let ms = loose_window_idle_ms(
                    s.card.is_some(),
                    s.mapped,
                    in_sparse,
                    s.superseded.load(Ordering::Relaxed),
                    s.written.load(Ordering::Relaxed),
                    idle_ms,
                    card_idle_ms,
                    sparse_bias,
                    shared_high,
                );
                if crate::host::long_ago(s.used.load(Ordering::Relaxed), ms, IDLE_FRAMES) && evictable(s) {
                    evicted_bytes = evicted_bytes.saturating_add(s.len);
                    idle.push(key);
                }
            }
            if zone == crate::host::MemoryZone::Red && !red_candidates.is_empty() {
                let remaining = red_evict_cap.saturating_sub(evicted_bytes);
                if remaining > 0 {
                    let mut verified: Vec<(u64, u64, (u64, u64))> = red_candidates
                        .into_iter()
                        .filter_map(|(_, _, key)| {
                            let s = map.get(&key)?;
                            let red_eligible = if s.card.is_some() { card_red_lru } else { true };
                            let used = s.used.load(Ordering::Relaxed);
                            (red_eligible
                                && crate::host::long_ago(used, RED_ZONE_MIN_AGE_MS, IDLE_FRAMES)
                                && evictable(s))
                                .then_some((used, s.len, key))
                        })
                        .collect();
                    idle.extend(select_red_zone_lru(&mut verified, remaining));
                }
            }
            if report {
                let mut bytes = [0u64; 4];
                for (&key, s) in map.iter() {
                    let in_sparse = s
                        .bar_slot
                        .as_ref()
                        .is_some_and(|slot| sparse_heaps.contains(&slot.heap_id));
                    let ms = loose_window_idle_ms(
                        s.card.is_some(),
                        s.mapped,
                        in_sparse,
                        s.superseded.load(Ordering::Relaxed),
                        s.written.load(Ordering::Relaxed),
                        idle_ms,
                        card_idle_ms,
                        sparse_bias,
                        shared_high,
                    );
                    if !crate::host::long_ago(s.used.load(Ordering::Relaxed), ms, IDLE_FRAMES) {
                        bytes[usize::from(Arc::strong_count(s) == 1)] += s.len;
                    } else if idle.contains(&key) {
                        bytes[3] += s.len;
                    } else if Arc::strong_count(s) != 1 {
                        bytes[0] += s.len;
                    } else {
                        bytes[2] += s.len;
                    }
                }
                tracing::info!(windows = map.len(), idle_ms, shadow_ref_bytes = bytes[0], recent_bytes = bytes[1],
                    resource_ref_bytes = bytes[2], evictable_bytes = bytes[3], "loose window eviction census");
            }
            idle.into_iter().filter_map(|key| map.remove(&key)).collect()
        }
    };
    card_late_windows();
    if !gone.is_empty() {
        // Record evicted `(start, len)` keys so any window that re-faults after
        // eviction is classified as `BarTier::Resident` on re-creation.
        let evicted_keys: Vec<(u64, u64)> = gone.iter().map(|s| (s.start, s.len)).collect();
        bar_pool::note_evicted_window_keys(&evicted_keys);
        // Every window in `gone` passed `Arc::strong_count(s) == 1` and
        // `references(&s.buffer) == 1` under `LOOSE.write()`, so no thread-local
        // `ListViews` entry can reference it; avoid wiping all worker `ListViews`.
        let (went, bytes) = (gone.len(), gone.iter().map(|s| s.len).sum::<u64>());
        LET_GO[0].fetch_add(went as u64, Ordering::Relaxed);
        LET_GO[1].fetch_add(bytes, Ordering::Relaxed);
        crate::host::trail(|| {
            format!("sweep: {went} host copies of windows of title memory let go ({} KiB), held by no list and no slot", bytes >> 10)
        });
        recycle_loose_windows(gone, card_pressured || shared_high);
    }
    bar_pool::promote_pc_spilled_to_bar();
    bar_pool::compact_sparse_bar_heaps();
}

/// Host copies alive and the bytes of title memory they copy (counters only:
/// the always-on process memory: line, crate::procmem).
pub(crate) fn live_copies() -> [u64; 2] {
    [LIVE[0].load(Ordering::Relaxed), LIVE[1].load(Ordering::Relaxed)]
}

/// For the memory line: host copies alive and their bytes, of them the
/// windows of memory outside buffers and their bytes, and the snapshot
/// buffers kept for reuse and the bytes they reserve.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn memory() -> [u64; 6] {
    #[cfg(feature = "diagnostics")]
    if census_due() {
        same_bytes();
    }
    let (windows, window_bytes) = {
        let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        // Each copy once: a window may stand under several keys.
        let mut seen = std::collections::HashSet::new();
        let bytes: u64 = loose
            .values()
            .filter(|s| seen.insert(Arc::as_ptr(s) as usize))
            .map(|s| s.len)
            .sum();
        (seen.len() as u64, bytes)
    };
    let (kept, kept_bytes) = {
        let pool = CHUNK_POOL.lock().unwrap_or_else(|e| e.into_inner());
        (pool.len() as u64, (pool.len() * PIECE) as u64)
    };
    [
        LIVE[0].load(Ordering::Relaxed),
        LIVE[1].load(Ordering::Relaxed),
        windows,
        window_bytes,
        kept,
        kept_bytes,
    ]
}

/// Whether [`same_bytes`] is to run now: once, at the first memory line
/// `VICTORY_DUP_CENSUS` seconds or more after the first (off without it).
#[cfg(feature = "diagnostics")]
fn census_due() -> bool {
    static AFTER: std::sync::OnceLock<Option<(std::time::Instant, u64)>> = std::sync::OnceLock::new();
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some((first, after)) = *AFTER.get_or_init(|| {
        let after = std::env::var("VICTORY_DUP_CENSUS").ok()?.parse().ok()?;
        Some((std::time::Instant::now(), after))
    }) else {
        return false;
    };
    first.elapsed().as_secs() >= after && !DONE.swap(true, Ordering::Relaxed)
}

/// Logs how much of the host copies of title memory holds the same bytes
/// as another copy: whole copies, and 64 KiB pieces (from each copy's
/// first byte) the same as a piece seen before or all zeros; the title
/// memory under more than one copy; and the bytes the host buffers take
/// beyond the title's (each is its own committed resource: 64 KiB lines,
/// and no buffer goes on the 4 KiB line, on any card). Windows in card
/// memory the CPU maps are not read (reads there are slow), copies placed
/// on title memory are no copies. A one-off: it reads every copy, about
/// 4 GB, on the thread of the memory line, and bytes changing meanwhile
/// only blur it.
#[cfg(feature = "diagnostics")]
fn same_bytes() {
    let started = std::time::Instant::now();
    let mut copies: Vec<Arc<Shadow>> = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        let mut take = |s: &Arc<Shadow>| {
            if seen.insert(Arc::as_ptr(s) as usize) {
                copies.push(s.clone());
            }
        };
        BUFFERS.read().unwrap_or_else(|e| e.into_inner()).values().filter_map(|e| e.shadow.as_ref()).for_each(&mut take);
        LOOSE.read().unwrap_or_else(|e| e.into_inner()).values().for_each(&mut take);
        EXACT.map.read().unwrap_or_else(|e| e.into_inner()).values().for_each(|(s, _)| take(s));
    }
    copies.retain(|s| s.place.is_none());
    let mapped = copies.iter().filter(|s| s.mapped).count();
    copies.retain(|s| !s.mapped);

    // Bytes: looked at, whole copies alike, pieces alike (windows,
    // buffers, card copies), pieces of zeros; then the host buffers'
    // width, of copies under 64 KiB their bytes, width and 4 KiB lines.
    let mut b = [0u64; 10];
    // Of the zeros and of the copies alike whole: bytes in windows, buffers
    // and card copies.
    let (mut zero_in, mut alike_in) = ([0u64; 3], [0u64; 3]);
    let mut alike_copies = 0u64;
    let mut small = 0u64;
    let mut wholes = std::collections::HashSet::new();
    let mut pieces = std::collections::HashSet::new();
    let mut zeros: std::collections::HashMap<usize, blake3::Hash> = std::collections::HashMap::new();
    let mut spans = Vec::with_capacity(copies.len());
    for s in &copies {
        let len = s.len as usize;
        let kind = if s.card.is_some() { 2 } else if s.window { 0 } else { 1 };
        let mapping = s.card_data();
        if mapping.as_ptr().is_null() { continue; }
        // SAFETY: the copy is alive (held here) and its mapping holds `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(mapping.as_ptr().cast_const(), len) };
        let mut whole = blake3::Hasher::new();
        for piece in bytes.chunks(PIECE) {
            let hash = blake3::hash(piece);
            whole.update(hash.as_bytes());
            let zero = *zeros.entry(piece.len()).or_insert_with(|| blake3::hash(&vec![0u8; piece.len()]));
            let n = piece.len() as u64;
            if hash == zero {
                b[4] += n;
                zero_in[kind] += n;
            } else if !pieces.insert((piece.len(), hash)) {
                b[1 + kind] += n;
            }
        }
        if !wholes.insert((len, whole.finalize())) {
            alike_copies += 1;
            b[5] += s.len;
            alike_in[kind] += s.len;
        }
        b[0] += s.len;
        b[6] += s.width();
        if s.len < PIECE as u64 {
            small += 1;
            b[7] += s.len;
            b[8] += s.width();
            b[9] += s.len.next_multiple_of(KERNEL_PAGE as u64);
        }
        spans.push((s.start, s.start + s.len));
    }
    spans.sort_unstable();
    let mut under = 0u64;
    let mut reach = 0u64;
    for (start, end) in spans {
        under += end.saturating_sub(start.max(reach));
        reach = reach.max(end);
    }
    let mb = |v: u64| v >> 20;
    tracing::info!(
        "memory, the same bytes in host copies of title memory (VICTORY_DUP_CENSUS, once, {} ms): {} copies {} MB read, \
         {mapped} windows in card memory the CPU maps not read; {alike_copies} copies the same as another whole, {} MB \
         ({} MB windows, {} MB buffers, {} MB card copies); of 64 KiB pieces, the same as another: {} MB in windows, \
         {} MB in buffers, {} MB in copies in the card's memory, and {} MB all zeros ({} MB windows, {} MB buffers, \
         {} MB card copies); title memory under more than one copy: {} MB; host buffers {} MB for {} MB of title memory, \
         of them {small} under 64 KiB {} MB for {} KB (on 4 KiB lines {} KB)",
        started.elapsed().as_millis(),
        copies.len(),
        mb(b[0]),
        mb(b[5]),
        mb(alike_in[0]),
        mb(alike_in[1]),
        mb(alike_in[2]),
        mb(b[1]),
        mb(b[2]),
        mb(b[3]),
        mb(b[4]),
        mb(zero_in[0]),
        mb(zero_in[1]),
        mb(zero_in[2]),
        mb(b[0] - under),
        mb(b[6]),
        mb(b[0]),
        mb(b[8]),
        b[7] >> 10,
        b[9] >> 10,
    );
}

// SAFETY: D3D12 resources are free-threaded; `data` is a persistent mapping
// written only on the submitting thread.
unsafe impl Send for Shadow {}
// SAFETY: as above.
unsafe impl Sync for Shadow {}

impl Shadow {
    /// The host GPU address of a title address inside the buffer.
    pub(crate) fn gpu(&self, address: u64) -> u64 {
        self.gpu + (address - self.start)
    }

    /// Cached GPU virtual address shaders bind for host and card copies
    /// (`self.buffer`'s own VA; in-place copies include their window offset).
    #[inline]
    pub(crate) fn buffer_gpu(&self) -> u64 {
        debug_assert!(self.place.is_none(), "buffer_gpu on an in-place copy");
        self.gpu
    }

    /// The title memory the copy is of: its start and length.
    pub(crate) fn span(&self) -> (u64, u64) {
        (self.start, self.len)
    }

    /// The offset of a title address in the copy, if it lies in it.
    pub(crate) fn offset_in(&self, address: u64) -> Option<u64> {
        address.checked_sub(self.start).filter(|&at| at < self.len)
    }

    /// Bytes from a title address to the buffer's end.
    pub(crate) fn left(&self, address: u64) -> u64 {
        (self.start + self.len).saturating_sub(address)
    }

    /// Whether the memory behind the copy turned out not to be write-watched:
    /// every refresh then copies its whole range.
    pub(crate) fn unwatched(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == NOT_WATCHED
    }

    /// Whether a submission asks about the copy's ranges ahead (`ask_once`):
    /// only write-watched (`VirtualAlloc(MEM_WRITE_WATCH)`) copies. Guarded
    /// view-memory copies are handled inside `refresh_front` across `victory-wide`
    /// so `VirtualProtect` never contends with `GetWriteWatch` on Windows' VAD lock.
    pub(crate) fn asked_ahead(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == 1
    }

    /// Whether this copy is tracked via view-memory page guards (`GUARDED`),
    /// which never becomes kernel write-watched (`asked_ahead()` is always false).
    #[inline]
    pub(crate) fn is_guarded(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == GUARDED
    }

    fn lock_merging_read(&self, mut mask: u64) -> MergeReadGuards<'_> {
        let mut guards = [const { None }; MERGE_SHARDS];
        while mask != 0 {
            let s = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            guards[s] = Some(self.merging[s].read().unwrap_or_else(|e| e.into_inner()));
        }
        MergeReadGuards { _guards: guards }
    }

    fn lock_merging_write(&self, mut mask: u64) -> MergeWriteGuards<'_> {
        let mut guards = [const { None }; MERGE_SHARDS];
        while mask != 0 {
            let s = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            guards[s] = Some(self.merging[s].write().unwrap_or_else(|e| e.into_inner()));
        }
        MergeWriteGuards { _guards: guards }
    }

    /// The copy's own number (see the field).
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether it is no copy but title memory in place (`crate::inplace`).
    pub(crate) fn in_place(&self) -> bool {
        self.place.is_some()
    }

    /// Whether this is a single-view off-element copy from [`exact`].
    pub(crate) fn is_exact(&self) -> bool {
        self.exact
    }

    /// Whether this copy is suballocated inside a shared read-only [`ExactSlabBacking`].
    pub(crate) fn is_exact_slab(&self) -> bool {
        self.slab.is_some()
    }

    /// Whether `self.buffer` is a real host D3D12 resource (false only for
    /// `#[cfg(test)]` `Shadow::unbacked` dummy sentinels).
    #[inline]
    pub(crate) fn is_backed(&self) -> bool {
        windows::core::Interface::as_raw(&self.buffer) as usize > 0x1000
    }

    /// Offset of a title address from the buffer's start.
    pub(crate) fn offset(&self, address: u64) -> u64 {
        address - self.start
            + self.place.as_ref().map_or(0, |place| place.1)
            + self.slab.as_ref().map_or(0, |slab| slab.bias)
    }

    /// Title memory `[start, start + len)` in place: `placed` is a buffer
    /// over it in a heap opened on it. Shaped as a copy so that everything
    /// that binds, views or keeps a copy works on it unchanged; what
    /// copies does nothing ([`Shadow::update`], [`Shadow::gpu_writes`]).
    fn placed(placed: crate::inplace::Placed, start: u64, len: u64, window: bool) -> Shadow {
        crate::host::name(&placed.buffer, || format!("title memory {start:#x}+{len:#x} in place"));
        let mut shadow = Shadow::new(placed.buffer, start as *mut u8, placed.gpu, start, len);
        // Not a copy: not counted with them, and nothing asks what the
        // title wrote there.
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(len, Ordering::Relaxed);
        *shadow.watched.get_mut() = NOT_WATCHED;
        shadow.window = window;
        shadow.place = Some((placed.heap, placed.bias));
        shadow
    }

    /// Brings `len` bytes at `address` up to date when `list` is submitted,
    /// and keeps the copy alive until the list is reset.
    pub(crate) fn refresh(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        let len = len.min(self.start + self.len - address);
        list.defer_refresh(self, address as usize, len as usize);
    }

    #[inline]
    fn desc_info(&self) -> (u64, bool) {
        *self.desc_info.get_or_init(|| {
            // SAFETY: a live buffer.
            let desc = unsafe { self.buffer.GetDesc() };
            let allow_uav = desc.Flags.0
                & windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0
                != 0;
            (desc.Width, allow_uav)
        })
    }

    /// Whether this shadow is a loose window (rather than a placed/committed buffer).
    #[inline]
    pub(crate) fn is_window(&self) -> bool {
        self.window
    }

    /// The bytes of the host buffer.
    pub(crate) fn width(&self) -> u64 {
        self.desc_info().0
    }

    /// Whether shaders may bind the host buffer for unordered access (cached).
    #[inline]
    pub(crate) fn allow_uav(&self) -> bool {
        self.desc_info().1
    }

    fn new(buffer: ID3D12Resource, data: *mut u8, gpu: u64, start: u64, len: u64) -> Shadow {
        let pages = (start + len).div_ceil(PAGE as u64) - start / PAGE as u64;
        LIVE[0].fetch_add(1, Ordering::Relaxed);
        LIVE[1].fetch_add(len, Ordering::Relaxed);
        Shadow {
            landings: std::sync::OnceLock::new(),
            landing_gen: AtomicU64::new(0),
            landing: Default::default(),
            desc_info: Default::default(),
            buffer,
            data,
            gpu,
            start,
            len,
            copy_lock: Mutex::new(()),
            copied: (0..pages as usize).map(|_| AtomicU64::new(0)).collect(),
            ranged_seq: AtomicU64::new(0),
            ranged: [const { (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0)) }; 2],
            watched: AtomicU8::new(u8::from(crate::watch::all_known_watched(
                start as usize,
                start.saturating_add(len) as usize,
            ))),
            write_src: AtomicU8::new(0),
            clean_stripe_epochs: {
                let start_u = start as usize;
                let end_u = start.saturating_add(len.max(1)) as usize;
                let count = ((end_u - 1) >> 20).saturating_sub(start_u >> 20) + 1;
                (0..count).map(|_| AtomicU64::new(0)).collect()
            },
            clean_sub: [const { AtomicU64::new(0) }; 4],
            pending: Mutex::default(),
            has_pending: std::sync::atomic::AtomicBool::new(false),
            flights: Mutex::default(),
            before: Mutex::default(),
            merging: [const { RwLock::new(()) }; MERGE_SHARDS],
            used: AtomicU64::new(crate::host::moment()),
            frames: Default::default(),
            asked: [AtomicU64::new(u64::MAX), AtomicU64::new(0)],
            unsized_asks: AtomicU64::new(0),
            written: Default::default(),
            superseded: Default::default(),
            id: {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            card: None,
            gpu_written_pieces: None,
            window: false,
            changes_only: Default::default(),
            wc: AtomicU64::new(0),
            wc_bar_warned: Default::default(),
            mapped: false,
            exact: false,
            slab: None,
            bar_slot: None,
            place: None,
        }
    }

    /// `[address, address + len)` cut to the buffer, as offsets in the copy.
    fn inside(&self, address: usize, len: usize) -> (usize, usize) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let from = address.clamp(start, end);
        (from - start, (address + len).clamp(from, end) - start)
    }

    /// Shaders of `list` may write `[address, address + len)` of the copy
    /// (unordered access): after the list's submission has run, the range
    /// is copied back into title memory, where the title reads it; until
    /// then no refresh copies title memory over it. Call after the
    /// [`Shadow::refresh`] that gives the shaders the title's data.
    ///
    /// shortcut: what shaders wrote is found by keeping the range's bytes
    /// before the submission (a copy per declared range and submission);
    /// a GPU-side dirty mask would save that if big ranges make it slow.
    #[inline]
    pub(crate) fn note_write_src(&self, bit: u8) {
        if self.write_src.load(Ordering::Relaxed) & bit == 0 {
            self.write_src.fetch_or(bit, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn write_src_mask(&self) -> u8 {
        self.write_src.load(Ordering::Relaxed)
    }

    pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        self.note_write_src(WRITE_SRC_COPY);
        // In place the shaders write title memory itself: no snapshot, no
        // compare, nothing to copy back, and no wait on its account.
        // shortcut: another host copy of the same bytes (a title buffer
        // inside this one with a copy of its own, a texture in it) is not
        // told: the card's writes are not seen by write watching.
        if self.place.is_some() {
            list.note_batch_write(address, len);
            return;
        }
        // Write-combined title memory, which the title's CPU does not read
        // (`VICTORY_WC_NO_BACK`, and always for `VICTORY_WC_BAR`'s copies,
        // which the CPU would read through the bus): what shaders write stays
        // on the card.
        let len = len.min(self.left(address));
        if self.leaves_gpu_writes_on_card() {
            self.written.store(true, Ordering::Relaxed);
            WC_LEFT.fetch_add(len, Ordering::Relaxed);
            list.defer_gpu_write_resident(self, address as usize, len as usize);
            list.note_committed_write(self, address as usize, len as usize);
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        list.defer_gpu_write(self, address as usize, len as usize);
        list.note_committed_write(self, address as usize, len as usize);
    }

    /// Shaders of `list` may write `[address, address + len)` through an
    /// unordered-access view. Unlike [`Shadow::gpu_writes`] (which also serves
    /// explicit host-recorded `CopyBufferRegion` destinations), this subtracts
    /// sub-ranges whose title page protection forbids GPU writes
    /// ([`title_memory_gpu_readonly`]) when `VICTORY_GPU_RO_SKIP` is enabled.
    pub(crate) fn shader_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64, pipeline: usize) {
        self.note_write_src(WRITE_SRC_UAV);
        let _ = pipeline;
        if self.place.is_some() {
            return;
        }
        let len = len.min(self.left(address));
        if len == 0 {
            return;
        }
        if self.leaves_gpu_writes_on_card() {
            self.written.store(true, Ordering::Relaxed);
            WC_LEFT.fetch_add(len, Ordering::Relaxed);
            list.defer_gpu_write_resident(self, address as usize, len as usize);
            list.note_pending_write(self, address as usize, len as usize);
            return;
        }
        let can_split_wc = self.card.is_some() && wc_no_back();
        let min_wc = if can_split_wc { wc_no_back_min() } else { u64::MAX };
        let emit_range = |a: u64, b: u64| {
            if can_split_wc
                && let Some((non_wc, wc)) = split_wc_subranges(a, b - a, min_wc)
            {
                for (wa, wb) in wc {
                    WC_LEFT.fetch_add(wb - wa, Ordering::Relaxed);
                    list.defer_gpu_write_resident(self, wa as usize, (wb - wa) as usize);
                    list.note_pending_write(self, wa as usize, (wb - wa) as usize);
                }
                for (na, nb) in non_wc {
                    #[cfg(feature = "diagnostics")]
                    crate::host::wide_write(na, nb - na, pipeline);
                    list.defer_gpu_write(self, na as usize, (nb - na) as usize);
                    list.note_pending_write(self, na as usize, (nb - na) as usize);
                }
            } else {
                #[cfg(feature = "diagnostics")]
                crate::host::wide_write(a, b - a, pipeline);
                list.defer_gpu_write(self, a as usize, (b - a) as usize);
                list.note_pending_write(self, a as usize, (b - a) as usize);
            }
        };
        if crate::toggled!("VICTORY_GPU_RO_SKIP")
            && let Some(ranges) = writable_subranges(address, len)
        {
            let kept: u64 = ranges.iter().map(|&(a, b)| b - a).sum();
            let clipped = len - kept;
            GPU_RO_LEFT.fetch_add(clipped, Ordering::Relaxed);
            {
                static LOGGED: Mutex<Option<std::collections::HashSet<(u64, u64)>>> = Mutex::new(None);
                let mut seen = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
                let set = seen.get_or_insert_with(Default::default);
                if set.len() < 64 && set.insert((address, len)) {
                    let kept_desc: Vec<String> = ranges.iter().map(|&(a, b)| format!("{a:#x}..{b:#x}")).collect();
                    tracing::info!(
                        declared = format_args!("{address:#x}..{:#x}", address + len),
                        clipped_mb = format_args!("{:.1}", clipped as f64 / 1e6),
                        kept = kept_desc.join(", "),
                        "shader UAV write clipped GPU-read-only prefix/sub-range"
                    );
                }
            }
            if !ranges.is_empty() {
                self.written.store(true, Ordering::Relaxed);
                for (a, b) in ranges {
                    emit_range(a, b);
                }
            }
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        emit_range(address, address + len);
    }

    /// Whether this shadow is a `VICTORY_WC_BAR` (`D3D12_HEAP_TYPE_GPU_UPLOAD`)
    /// buffer mapped directly over PCIe BAR: `self.data` points to uncached WC
    /// VRAM, so CPU-side readback (`defer_gpu_write`, [`Shadow::writing`],
    /// [`Shadow::copy_back_with`]) is never permitted even if its title VA
    /// range is later released or remapped.
    #[inline]
    pub(crate) fn is_wc_bar(&self) -> bool {
        self.mapped && !self.window
    }

    /// Whether shader/GPU writes to this shadow stay on the card instead of
    /// entering CPU-side readback (`defer_gpu_write`).
    fn leaves_gpu_writes_on_card(&self) -> bool {
        if self.is_wc_bar() {
            if !self.wc_bar_warned.load(Ordering::Relaxed)
                && !self.write_combined()
                && !self.wc_bar_warned.swap(true, Ordering::Relaxed)
            {
                tracing::warn!(
                    start = format_args!("{:#x}", self.start),
                    len = format_args!("{:#x}", self.len),
                    "retained VICTORY_WC_BAR shadow outlived write-combined registration; keeping shader writes on card to avoid CPU reads over PCIe BAR"
                );
            }
            return true;
        }
        self.card.is_some()
            && wc_no_back_cutoff().is_some_and(|min| self.len >= min)
            && self.write_combined()
    }

    /// Cache only for this mapping generation. A streaming decommit or
    /// re-registration can change the answer while this copy is retained.
    fn write_combined(&self) -> bool {
        let generation = WC_GENERATION.load(Ordering::Acquire);
        let old = self.wc.load(Ordering::Relaxed);
        if old & !1 == generation {
            return old & 1 != 0;
        }
        let wc = is_write_combined(self.start, self.len);
        // Tag with the generation read *before* the lookup. A concurrent
        // change can cause a retry but cannot bless a stale answer.
        self.wc.store(generation | u64::from(wc), Ordering::Relaxed);
        if wc && old & 1 == 0 {
            tracing::info!(
                start = format_args!("{:#x}", self.start),
                len = format_args!("{:#x}", self.len),
                "write-combined title memory: what shaders write in its copy is not copied back (VICTORY_WC_NO_BACK)"
            );
        }
        wc
    }

    /// At submission, after the range's refresh: a submitted list's shaders
    /// write this range. Its bytes are kept to tell later what the GPU wrote:
    /// one snapshot per copy and submission, each byte taken once, when the
    /// first range holding it is declared (the world declares overlapping
    /// views of its 174 MB heap dozens of times, from different offsets: a
    /// snapshot grown to cover each was copied whole every time), in reused
    /// memory (fresh snapshots cost ~2.3 million page faults per world
    /// frame).
    pub(crate) fn writing(&self, address: usize, len: usize) {
        if self.place.is_some() || self.is_wc_bar() {
            return;
        }
        let range = (address, address + len);
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // With the copy-back on its own thread: counted for this submission
        // (once), whether or not an earlier one still holds the range.
        if relay() {
            self.flights.lock().unwrap_or_else(|e| e.into_inner()).declare(range, PREPARED.load(Ordering::Relaxed));
        }
        // Dispatches declare the same ranges thousands of times.
        if pending.contains(&range) {
            return;
        }
        // In the card's memory: no snapshot. What shaders wrote is found on
        // the card (`Host::card_before` reads the declared ranges from the
        // lists).
        if self.card.is_some() {
            pending.push(range);
            if let Some(learned) = &self.gpu_written_pieces {
                learned.note_pending_range(range.0, range.1);
            }
            self.set_has_pending_true();
            self.clear_clean_stripes();
            return;
        }
        // The parts no declared range holds yet: their bytes are taken now,
        // just after the range's refresh (a part declared earlier has not
        // been refreshed since, and keeps the bytes taken then).
        let mut parts = vec![self.inside(address, len)];
        for &(a, e) in pending.iter() {
            let (a, e) = self.inside(a, e - a);
            let mut rest = Vec::with_capacity(parts.len() + 1);
            for (from, to) in parts {
                if e <= from || a >= to {
                    rest.push((from, to));
                    continue;
                }
                if from < a {
                    rest.push((from, a));
                }
                if e < to {
                    rest.push((e, to));
                }
            }
            parts = rest;
        }
        pending.push(range);
        self.set_has_pending_true();
        self.clear_clean_stripes();
        let taken: usize = parts.iter().map(|&(from, to)| to.saturating_sub(from)).sum();
        BACK_CLASS[usize::from(!self.window)].fetch_add(taken as u64, Ordering::Relaxed);
        let start = self.start as usize;
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = before.get_or_insert_with(|| SparseSnapshot::new(start));
        if wide_back() {
            // Noted, and taken with the submission's other snapshots when
            // its refreshes are done (`take_snapshots`): the range is
            // declared from here on, so nothing changes its bytes before
            // then. Each `Chunk64K` stays at its heap address until
            // `copy_back_done`.
            let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            let data = self.data as usize;
            for (from, to) in parts {
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    let dst = snapshot.ensure_ptr_at(at) as usize;
                    snaps.push((data + at, dst, n));
                    at += n;
                }
            }
            return;
        }
        for (from, to) in parts {
            let mut at = from;
            while at < to {
                let n = (PIECE - (start + at) % PIECE).min(to - at);
                let dst = snapshot.ensure_ptr_at(at);
                // SAFETY: `self.data + at` holds at least `n` bytes (`to <= self.len`),
                // and `dst` points into the title-aligned 64 KiB chunk with at least `n`
                // bytes remaining before the next `PIECE` boundary.
                unsafe {
                    copy_wide(self.data.add(at), dst, n);
                }
                at += n;
            }
        }
    }

    /// After the submission ran: copies the bytes its shaders wrote back
    /// into title memory (unmapped pages left alone), and only those: the
    /// title's threads write the same buffers while the GPU runs (its
    /// command memory shares the big GPU heap with what shaders write), and
    /// putting back the copy's older bytes there broke the title's own
    /// records (a fence list read as -1, title+0x4e9b54a). Returns the bytes
    /// written. The range must lie in ranges declared with
    /// [`Shadow::writing`] and not yet done: `Host::execute` passes the
    /// union of a submission's ranges, each byte once, then calls
    /// [`Shadow::copy_back_done`].
    pub(crate) fn copy_back(&self, address: usize, len: usize) -> usize {
        self.copy_back_with(address, len, None)
    }

    /// [`Shadow::copy_back`]; `found`, if given, is the pieces of the range
    /// that differ from the snapshot, found beforehand ([`find_all`]).
    pub(crate) fn copy_back_with(&self, address: usize, len: usize, found: Option<Vec<(usize, usize)>>) -> usize {
        if self.place.is_some() || self.is_wc_bar() {
            return 0;
        }
        let snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = 0;
        let (from, to) = self.inside(address, len);
        let start = self.start as usize;
        self.compared(from, to);
        if let Some(before) = &*snapshot
            && from < to
        {
            // By 64 KiB piece: the copy compared with its bytes before the
            // submission (on several threads: gigabytes a frame, bound by
            // memory speed), title memory read only where the GPU wrote.
            #[cfg(feature = "diagnostics")]
            let scanning = std::time::Instant::now();
            let differing = match found {
                Some(found) => found,
                None => self.differing(from, to, before),
            };
            #[cfg(feature = "diagnostics")]
            let syncing = {
                use crate::copystat::{C, add};
                add(C::BackScanUs, scanning.elapsed().as_micros() as u64);
                add(C::BackDiffer, differing.len() as u64);
                std::time::Instant::now()
            };
            // Sized to each stretch read (`back_piece`): a zeroed 64 KiB per
            // range, most of whose ranges differ nowhere, was most of the
            // work for small ranges.
            let (mut title, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
            for (at, n) in differing {
                let Some(old) = before.slice_at(at, n) else {
                    continue;
                };
                // SAFETY: inside the mapping; only the submitting thread
                // writes it.
                let host = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), n) };
                let read = |first: usize, title: &mut [u8]| crate::host::read_into((start + at + first) as *const u8, title);
                let Some((first, n)) = back_piece(host, old, &mut title, &mut mask, &mut runs, read) else {
                    continue;
                };
                // Title memory as read, beside it with the card's bytes put
                // in: only the dwords that differ are written.
                let was: Vec<u8> = title.iter().zip(&mask).map(|(now, changed)| now ^ changed).collect();
                if !runs.is_empty() {
                    written += put_changed(start + at + first, &was[..n], &title[..n]);
                }
            }
            // Our write shows as a title write at the copy's next refresh,
            // which copies those pages once more (some dozens of MB a
            // frame). Asking about the whole range here, to note them
            // current, cost more: 19-31 askings a frame over 110-174 MB of
            // view memory, each a walk of its guards.
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BackSyncUs, syncing.elapsed().as_micros() as u64);
        }
        written
    }

    /// Offsets `[from, to)` of the copy are compared with the snapshot: for
    /// the frame line's counts.
    fn compared(&self, from: usize, to: usize) {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackCompared, (to - from) as u64);
        let (bytes, ranges) = if self.window { (2, 5) } else { (3, 6) };
        BACK_CLASS[bytes].fetch_add((to - from) as u64, Ordering::Relaxed);
        BACK_CLASS[ranges].fetch_add(1, Ordering::Relaxed);
        if !self.window && self.len >= 1 << 20 {
            BACK_CLASS[4].fetch_add((to - from) as u64, Ordering::Relaxed);
        }
    }

    /// [`relay`]: the declared range `[address, address + len)` of a copy
    /// in the PC's memory is about to be looked through
    /// (`crate::shadow::find_all`) by the thread that settles: counted as
    /// [`Shadow::copy_back_with`] counts it.
    pub(crate) fn relay_compared(&self, address: usize, len: usize) {
        let (from, to) = self.inside(address, len);
        self.compared(from, to);
    }

    /// [`relay`], for a copy in the PC's memory: offsets `[at, at + n)`
    /// are a 64 KiB piece of a declared range that differed from the
    /// snapshot when it was looked through. What the card wrote there
    /// since the snapshot was last brought up goes into title memory, from
    /// the first to the last such byte, and into the snapshot, so that the
    /// next flight's merge finds only what the card writes from now on.
    /// The copy is read once and never written: a later flight's shaders
    /// may be writing it at this moment. Under the snapshot's lock, which
    /// [`Shadow::merge_under_writes`] holds while it reads title memory
    /// and puts the title's bytes into the copy and the snapshot: the two
    /// never see each other half done. `now` and `title` are scratch
    /// memory. Returns the bytes written to title memory.
    pub(crate) fn relay_merge(&self, at: usize, n: usize, now: &mut Vec<u8>, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let mut snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = snapshot.as_mut() else {
            return 0;
        };
        let mut written = 0usize;
        let mut cur = at;
        let end = at + n;
        while cur < end {
            let step = (PIECE - (start + cur) % PIECE).min(end - cur);
            let Some(held) = before.slice_mut_at(cur, step) else {
                cur += step;
                continue;
            };
            now.clear();
            now.reserve(step);
            // SAFETY: inside the copy's mapping (checked above), read into
            // room just reserved; the card may write the mapping meanwhile, and
            // each byte read is one it held at some moment.
            unsafe {
                std::ptr::copy_nonoverlapping(self.data.add(cur), now.as_mut_ptr(), step);
                now.set_len(step);
            }
            if let Some(first) = first_difference(now, held) {
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::BackDiffer, 1);
                let last = last_difference(now, held).unwrap_or(first);
                let (piece_at, piece_n) = (cur + first, last + 1 - first);
                let (now_slice, held_slice) = (&now[first..=last], &mut held[first..=last]);
                title.clear();
                title.resize(piece_n, 0);
                // Title memory not there: looked at again when the next flight
                // that declared the range lands (the snapshot stays as it is).
                if crate::host::read_into((start + piece_at) as *const u8, title) {
                    let was = title.clone();
                    if merge_piece(now_slice, held_slice, title) {
                        written += put_changed(start + piece_at, &was, title);
                    }
                }
            }
            cur += step;
        }
        written
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory) of
    /// `[from, to)` of the copy that differ from `before` (sparse 64 KiB
    /// snapshot), as (offset, bytes) in order; compared on several threads
    /// when the range is big.
    fn differing(&self, from: usize, to: usize, before: &SparseSnapshot) -> Vec<(usize, usize)> {
        let (start, data) = (self.start as usize, self.data as usize);
        let scan = |a: usize, b: usize| -> Vec<(usize, usize)> {
            let mut found = Vec::new();
            let mut at = a;
            while at < b {
                let n = (PIECE - (start + at) % PIECE).min(b - at);
                if let Some(old) = before.slice_at(at, n) {
                    // SAFETY: inside the mapping, which nothing writes while a
                    // submission's results are compared.
                    let host = unsafe { std::slice::from_raw_parts((data + at) as *const u8, n) };
                    if host != old {
                        found.push((at, n));
                    }
                }
                at += n;
            }
            found
        };
        const PER_THREAD: usize = 16 << 20;
        let threads = ((to - from) / PER_THREAD).clamp(1, 8);
        if threads == 1 {
            return scan(from, to);
        }
        // Cut on piece boundaries, so that every thread sees whole pieces.
        let cut = |i: usize| {
            if i == threads {
                return to;
            }
            let at = from + (to - from) / threads * i;
            scan_boundary(start, from, at)
        };
        let scan = &scan;
        std::thread::scope(|s| {
            let parts: Vec<_> = (0..threads)
                .map(|i| {
                    let (a, b) = (cut(i), cut(i + 1));
                    s.spawn(move || scan(a, b))
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|part| match part.join() {
                    Ok(found) => found,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        })
    }

    /// After [`Shadow::copy_back`] of a submission's ranges: every submitted
    /// step that declared one of `ranges` (`(address, end)`, as declared) is
    /// done with it (one submission runs at a time), and the snapshot with
    /// the last range.
    ///
    /// With [`relay`] several submissions may hold a range: `ranges` are
    /// those of one of them (each once), and a range is done with when the
    /// last submission that declared it is ([`Flights`]).
    pub(crate) fn copy_back_done(&self, ranges: &[(usize, usize)]) {
        if self.place.is_some() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if relay() {
            let free = self.flights.lock().unwrap_or_else(|e| e.into_inner()).done(ranges);
            pending.retain(|r| free.binary_search(r).is_err());
        } else {
            pending.retain(|r| !ranges.contains(r));
        }
        if pending.is_empty() {
            self.set_has_pending_false();
        }
        if !pending.is_empty() || self.card.is_some() {
            return;
        }
        let gone = self.before.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(gone);
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
    /// [`Shadow::differing`] cuts them) that hold offsets `[from, to)` of
    /// the copy; `from < to`.
    fn pieces(&self, from: usize, to: usize) -> std::ops::Range<usize> {
        pieces_of(self.start as usize, from, to)
    }

    /// Transitions `has_pending` `false -> true` under `self.pending` lock,
    /// incrementing the L1d Bloom filter BEFORE publishing `has_pending = true`
    /// so `maybe_writes_pending(key)` can never produce a false negative.
    #[inline]
    fn set_has_pending_true(&self) {
        if !self.has_pending.load(Ordering::Relaxed) {
            let key = std::ptr::from_ref(self) as usize;
            PENDING_SHADOW_BLOOM[pending_bloom_slot(key)].fetch_add(1, Ordering::AcqRel);
            PENDING_SHADOW_TOTAL.fetch_add(1, Ordering::AcqRel);
            self.has_pending.store(true, Ordering::Release);
        }
    }

    /// Transitions `has_pending` `true -> false` under `self.pending` lock (or
    /// `Drop`), clearing `has_pending = false` BEFORE decrementing the L1d
    /// Bloom filter so `maybe_writes_pending(key)` can never produce a false
    /// negative.
    #[inline]
    fn set_has_pending_false(&self) {
        if self.has_pending.load(Ordering::Relaxed) {
            self.has_pending.store(false, Ordering::Release);
            let key = std::ptr::from_ref(self) as usize;
            PENDING_SHADOW_BLOOM[pending_bloom_slot(key)].fetch_sub(1, Ordering::AcqRel);
            PENDING_SHADOW_TOTAL.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Whether shaders of a submission not yet copied back may be writing
    /// the copy.
    pub(crate) fn writes_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    /// Records a GPU-written 64 KiB `piece` in the learned bitmap (Layer 3).
    #[inline]
    pub(crate) fn note_gpu_written_piece(&self, piece: u32) {
        if let Some(learned) = &self.gpu_written_pieces {
            learned.note_written(piece);
        }
    }

    /// Marks one completed `CardPlan` flight for the learned bitmap (Layer 3).
    #[inline]
    pub(crate) fn note_card_plan_completed(&self) {
        if let Some(learned) = &self.gpu_written_pieces {
            learned.note_flight_completed();
        }
    }

    /// Opt-in switch for speculative `LearnedPieces` narrowing (`VICTORY_LEARNED_PIECES=1`,
    /// default OFF in production because first-time writes into a previously untouched
    /// 64 KiB piece inside a whole-heap UAV can cause a 1-frame A-B-A foliage dropout
    /// before the flight's `CardPlan` lands and marks the piece).
    #[inline]
    fn learned_pieces_on() -> bool {
        lazy_back() && (cfg!(test) || crate::asked_for!("VICTORY_LEARNED_PIECES"))
    }

    /// Appends effective pending GPU-write intervals overlapping `[from, to)`
    /// into `out`, narrowed by `LearnedPieces` when `learned_pieces_on()` is active
    /// and warmed up. Shared by BOTH `merge_under_writes_shared` and `update_ranges`
    /// so their busy/gap partition of `[from, to)` is 100% exact (zero dropped
    /// CPU writes).
    fn push_effective_pending(&self, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
        let learned = if Self::learned_pieces_on() {
            self.gpu_written_pieces.as_ref().filter(|l| l.is_ready())
        } else {
            None
        };
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for &(a, e) in pending.iter() {
            if a < to && e > from {
                let (lo, hi) = (a.max(from), e.min(to));
                if let Some(l) = learned {
                    l.push_busy_runs(lo, hi, out);
                } else {
                    out.push((lo, hi));
                }
            }
        }
    }

    /// Whether one of those submissions may be writing in title memory
    /// `[from, to)`.
    pub(crate) fn writes_pending_in(&self, from: usize, to: usize) -> bool {
        if !self.has_pending.load(Ordering::Acquire) {
            return false;
        }
        let overlaps = self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from);
        if !overlaps {
            return false;
        }
        if Self::learned_pieces_on()
            && let Some(learned) = &self.gpu_written_pieces
            && learned.is_ready()
        {
            return learned.any_set_in(from, to);
        }
        true
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would leave
    /// title bytes behind: a range shaders may be writing holds a page the
    /// title wrote since the copy last took it. The answer comes from the
    /// write-watch journal alone, as the submission's one asking left it
    /// (`crate::watch::asked`); where the journal cannot say (memory not
    /// write-watched, a range not asked about) it is yes. A page the copy
    /// never took whole counts as written if the title ever wrote it.
    ///
    /// For submissions sent to the card without a wait
    /// (`crate::host::late`): the ranges are those of flights in the air,
    /// which are then settled before this refresh.
    pub(crate) fn stale_under_writes(&self, address: usize, len: usize) -> bool {
        if !self.has_pending.load(Ordering::Acquire) {
            return false;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        if busy.is_empty() {
            return false;
        }
        if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
            return true;
        }
        let base = start / PAGE;
        let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
        busy.into_iter().any(|(a, e)| match crate::watch::asked(a, e) {
            Some((_, written)) => has_stale_page_atomic(base, &self.copied, a, e, &written),
            None => true,
        })
    }

    /// Where [`Shadow::stale_under_writes`] says yes: puts the bytes the
    /// title changed into the copy, in the ranges shaders may be writing,
    /// and only those bytes, so that what the shaders write beside them
    /// stays (`crate::host::late_exact`). For each page of such a range
    /// that the title wrote since the copy last took it, title memory as
    /// it is now is compared with what the copy held when the range was
    /// given to the shaders: the copy's CPU side for a copy in the card's
    /// memory (the changed runs go up before the next submission, each a
    /// copy of its own bytes, `runs_left` of them at most), the snapshot
    /// for the others (the changed bytes go into the copy and into the
    /// snapshot, so the compare after the card ran takes them for the
    /// title's and not the shaders').
    ///
    /// Whether the caller must still settle the flights: the journal
    /// cannot say what was written, a snapshot is missing, or `runs_left`
    /// ran out. Pages done before that stay done.
    #[cfg(test)]
    pub(crate) fn merge_under_writes(&self, address: usize, len: usize, runs_left: &mut usize) -> bool {
        self.merge_under_writes_with(&[], address, len, runs_left)
    }

    /// Lock-free counterpart of [`Shadow::merge_under_writes`] using a
    /// pre-snapshotted `ahead` slice so clean pending ranges skip `JOURNAL`
    /// and `copy_lock` altogether, and dirty ranges query `WRITTEN_EPOCHS`
    /// via `for_each_written_epoch` without allocating a `Vec<(usize, u64)>`.
    pub(crate) fn merge_under_writes_with(
        &self,
        ahead: &[(usize, usize)],
        address: usize,
        len: usize,
        runs_left: &mut usize,
    ) -> bool {
        let left = std::sync::atomic::AtomicI64::new(*runs_left as i64);
        let need = self.merge_under_writes_shared(ahead, address, len, &left, true);
        *runs_left = left.into_inner().max(0) as usize;
        need
    }

    /// Parallel-safe counterpart of [`Shadow::merge_under_writes_with`] sharing
    /// a submission-wide atomic `runs_left` budget across concurrent shadows.
    /// Pass `allow_inner_wide = false` when already running inside `land::each_under`.
    pub(crate) fn merge_under_writes_shared(
        &self,
        ahead: &[(usize, usize)],
        address: usize,
        len: usize,
        runs_left: &std::sync::atomic::AtomicI64,
        allow_inner_wide: bool,
    ) -> bool {
        if !self.has_pending.load(Ordering::Acquire) {
            return false;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return false;
        }
        // Fast lock-free skip: if no page anywhere in `[from, to)` has a CPU
        // write newer than `self.copied`, no sub-range in `self.pending` can be
        // stale either. (Using `nothing_new_raw`, NOT `nothing_new_with`, which
        // always returned `false` on pending overlaps.)
        if self.nothing_new_raw(ahead, from, to - from) {
            return false;
        }
        thread_local! {
            static BUSY_TLS: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let mut busy = BUSY_TLS.with_borrow_mut(std::mem::take);
        busy.clear();
        self.push_effective_pending(from, to, &mut busy);
        if busy.is_empty() {
            BUSY_TLS.with_borrow_mut(|slot| *slot = busy);
            return false;
        }
        let mut prev_watched = self.watched.load(Ordering::Relaxed);
        if prev_watched == NOT_WATCHED {
            BUSY_TLS.with_borrow_mut(|slot| *slot = busy);
            note_stale(0);
            return true;
        }
        // The declared ranges overlap (views of the title's whole heap from
        // dozens of offsets): as one range each page is asked about and
        // compared once. Every byte of it is in a declared range, and of a
        // copy in the PC's memory in the snapshot.
        let busy = joined(busy);
        let base = start / PAGE;
        let mut need_settle = false;
        let mut stale: Vec<(usize, u64)> = Vec::new();
        let prof = crate::watch::prof_refresh();
        for &(a, e) in &busy {
            if self.nothing_new_raw(ahead, a, e - a) {
                continue;
            }
            // As the refresh itself asks (`update_free`): the journal if
            // the submission's asking covered the range, else the kernel,
            // else the guards. The journal alone said nothing for copies
            // of view memory, which is guarded and not write-watched, and
            // those were all of run 99's cases: the flights were settled
            // 4-5 times a frame for "0 pages looked at".
            let t_ask = prof.then(std::time::Instant::now);
            let epoch = crate::watch::lockfree_known_epoch(ahead, a, e)
                .or_else(|| crate::watch::ensure_asked(a, e, true));
            if let Some(t) = t_ask {
                UNDER_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let Some((now, was_guarded)) = epoch else {
                note_stale(1);
                need_settle = true;
                break;
            };
            let next_w = if prev_watched == GUARDED || was_guarded { GUARDED } else { 1 };
            if next_w != prev_watched {
                self.watched.store(next_w, Ordering::Relaxed);
                prev_watched = next_w;
            }
            let t_scan = prof.then(std::time::Instant::now);
            stale.clear();
            {
                let first = (a / PAGE).max(base);
                let last = e.div_ceil(PAGE).min(base + self.copied.len());
                if first < last {
                    let ranged = self.ranged_lockfree(a, e);
                    crate::watch::for_each_written_epoch(first, last, |page, write| {
                        let taken = self.copied[page - base].load(Ordering::Acquire).max(ranged);
                        if taken == 0 || write > taken {
                            stale.push((page, taken));
                        }
                    });
                }
            }
            if stale.is_empty() {
                if let Some(t) = t_scan {
                    UNDER_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                continue;
            }
            // For write-watched copies, query 4 KiB dirty bitmasks once so
            // unchanged sub-pages are skipped (guarded views report WHOLE).
            let page_parts: Vec<u16> = if self.watched.load(Ordering::Relaxed) == 1 {
                let known: Vec<(usize, u64)> = stale.iter().copied().filter(|&(_, t)| t != 0).collect();
                if known.is_empty() {
                    Vec::new()
                } else {
                    let got = crate::watch::parts_written(&known);
                    let mut out = Vec::with_capacity(stale.len());
                    let mut gi = 0usize;
                    for &(_, t) in &stale {
                        if t == 0 {
                            out.push(u16::MAX);
                        } else {
                            out.push(got[gi]);
                            gi += 1;
                        }
                    }
                    out
                }
            } else {
                Vec::new()
            };
            if let Some(t) = t_scan {
                UNDER_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            // The lock of the copy's reference (the snapshot, or the
            // CPU's side of a copy in the card's memory), from before
            // title memory is read until the title's bytes are in: with
            // the copy-back on its own thread ([`relay`]) that thread
            // puts what the card wrote into title memory and into the
            // reference under the same lock, and a page read before
            // such a merge and compared after it would take the card's
            // bytes for the title's.
            let t_lock = prof.then(std::time::Instant::now);
            let mut merge_mask = 0u64;
            for &(p, _) in &stale {
                let lo = (p * PAGE).max(a);
                let hi = ((p + 1) * PAGE).min(e);
                if lo < hi {
                    merge_mask |= merge_stripe_mask(lo - start, hi - start);
                }
            }
            let merging = self.lock_merging_write(merge_mask);
            if let Some(t) = t_lock {
                UNDER_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let mut before = if self.card.is_none() {
                Some(self.before.lock().unwrap_or_else(|e| e.into_inner()))
            } else {
                None
            };
            let page_of = |i: usize| -> (usize, usize) { ((stale[i].0 * PAGE).max(a), ((stale[i].0 + 1) * PAGE).min(e)) };
            let held_ptrs: Vec<usize> = if let Some(guard) = before.as_mut() {
                let Some(snapshot) = guard.as_mut() else {
                    note_stale(3);
                    need_settle = true;
                    break;
                };
                let mut ptrs = Vec::with_capacity(stale.len());
                let mut missing = false;
                for i in 0..stale.len() {
                    let (lo, hi) = page_of(i);
                    if lo < hi {
                        if let Some(p) = snapshot.ptr_mut_at(lo - start, hi - lo) {
                            ptrs.push(p as usize);
                        } else {
                            missing = true;
                            break;
                        }
                    } else {
                        ptrs.push(0);
                    }
                }
                if missing {
                    note_stale(3);
                    need_settle = true;
                    break;
                }
                ptrs
            } else {
                Vec::new()
            };
            // A page's part in the range, compared and put in: the runs it
            // changed; unread if the page is not there (left as it is, and
            // looked at again next time), or over if it had too many.
            enum PageMerge {
                Unread,
                Over,
                Merged(PageRuns, u64),
            }
            struct UnderSlots(Vec<std::cell::UnsafeCell<PageMerge>>);
            // SAFETY: each worker writes exclusively to its own index `i`.
            unsafe impl Sync for UnderSlots {}
            impl UnderSlots {
                unsafe fn write(&self, index: usize, value: PageMerge) {
                    // SAFETY: caller guarantees exclusive access to `index`.
                    unsafe { *self.0[index].get() = value };
                }
            }
            let over = std::sync::atomic::AtomicBool::new(false);
            let done = UnderSlots((0..stale.len()).map(|_| std::cell::UnsafeCell::new(PageMerge::Unread)).collect());
            let one = |i: usize| {
                let (lo, hi) = page_of(i);
                if lo < hi && !over.load(Ordering::Relaxed) {
                    let mask = page_parts.get(i).copied().unwrap_or(u16::MAX);
                    let held = held_ptrs.get(i).copied().unwrap_or(0);
                    // SAFETY: for non-carded shadows, `held` points directly to
                    // offset `lo - start` inside a distinct 64 KiB `Chunk64K`
                    // with at least `hi - lo` bytes; `before` and `merging` locks
                    // keep out all other writers and no two pages overlap.
                    let outcome = match unsafe { self.merge_page_under_writes(lo, hi - lo, mask, held as *mut u8, runs_left) } {
                        Ok(Some((runs, bytes))) => PageMerge::Merged(runs, bytes),
                        Ok(None) => PageMerge::Unread,
                        Err(()) => {
                            over.store(true, Ordering::Relaxed);
                            PageMerge::Over
                        }
                    };
                    // SAFETY: index `i` is written exclusively by this worker.
                    unsafe { done.write(i, outcome) };
                }
            };
            // (Not on the threads of `wide`: the thread that waits there
            // takes whatever work comes, and a landing's takes the lock.)
            let t_merge = prof.then(std::time::Instant::now);
            if allow_inner_wide && stale.len() > 2 && under_wide() {
                crate::land::each_under(stale.len(), &one);
            } else {
                (0..stale.len()).for_each(one);
            }
            if let Some(t) = t_merge {
                UNDER_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let t_fin = prof.then(std::time::Instant::now);
            let done: Vec<PageMerge> = done.0.into_iter().map(std::cell::UnsafeCell::into_inner).collect();
            let mut total_runs = 0usize;
            for entry in &done {
                if let PageMerge::Merged(runs, _) = entry {
                    total_runs += runs.len();
                }
            }
            if total_runs > 0
                && let Some(card) = &self.card
            {
                let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
                dirty.reserve(total_runs);
                for (i, entry) in done.iter().enumerate() {
                    let PageMerge::Merged(runs, _) = entry else {
                        continue;
                    };
                    if runs.is_empty() {
                        continue;
                    }
                    let lo = (stale[i].0 * PAGE).max(a);
                    let base_off = lo - start;
                    push_dirty_runs(
                        &mut dirty,
                        runs.as_slice()
                            .iter()
                            .map(|&(r, m)| (base_off + r as usize, base_off + r as usize + m as usize)),
                    );
                }
                // (Under the lock: what takes the list sees it or finds it set.)
                if !card.touched.swap(true, Ordering::AcqRel)
                    && let Some(me) = card.me.get()
                {
                    TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
                }
            }
            if total_runs > 0 && has_gpu_resident() {
                gpu_resident_invalidate_runs(a, e, |out| {
                    out.reserve(total_runs);
                    for (i, entry) in done.iter().enumerate() {
                        let PageMerge::Merged(runs, _) = entry else {
                            continue;
                        };
                        if runs.is_empty() {
                            continue;
                        }
                        let lo = (stale[i].0 * PAGE).max(a);
                        for &(r, m) in runs.as_slice() {
                            out.push((lo + r as usize, lo + r as usize + m as usize));
                        }
                    }
                });
            }
            drop(before);
            drop(merging);
            let mut pages_read = 0u64;
            let mut total_bytes = 0u64;
            {
                let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
                for (i, entry) in done.iter().enumerate() {
                    match entry {
                        PageMerge::Unread => continue,
                        PageMerge::Over => {
                            pages_read += 1;
                            continue;
                        }
                        PageMerge::Merged(_, bytes) => {
                            pages_read += 1;
                            total_bytes += *bytes;
                        }
                    }
                    let page = stale[i].0;
                    let (lo, hi) = ((page * PAGE).max(a), ((page + 1) * PAGE).min(e));
                    // Taken, if the range holds all of the page that is in the
                    // copy; else the rest of it is the refresh's, which notes
                    // only whole pages, and the page is looked at again.
                    if lo < hi
                        && (page * PAGE).max(start) >= a
                        && ((page + 1) * PAGE).min(end) <= e
                        && let Some(at) = self.copied.get(page - base)
                    {
                        at.store(now, Ordering::Release);
                    }
                }
            }
            if pages_read > 0 {
                MERGED[0].fetch_add(pages_read, Ordering::Relaxed);
            }
            if total_runs > 0 {
                MERGED[1].fetch_add(total_runs as u64, Ordering::Relaxed);
            }
            if total_bytes > 0 {
                MERGED[2].fetch_add(total_bytes, Ordering::Relaxed);
            }
            drop(done);
            if let Some(t) = t_fin {
                UNDER_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            if over.into_inner() {
                note_stale(2);
                need_settle = true;
                break;
            }
        }
        BUSY_TLS.with_borrow_mut(|slot| *slot = busy);
        need_settle
    }

    /// Of [`Shadow::merge_under_writes`]: title memory `[lo, lo + n)`, in one
    /// page, compared with the reference, which begins at `held`, and put in.
    /// `parts` is the 16-bit 4 KiB dirty sub-page mask for the 64 KiB page.
    /// The runs that changed and their total bytes, none if it cannot be read,
    /// and an error if there were more to copy one by one than `left`.
    ///
    /// # Safety
    /// The reference holds the copy's length, and nothing else writes these
    /// bytes of it during the call.
    unsafe fn merge_page_under_writes(
        &self,
        lo: usize,
        n: usize,
        parts: u16,
        held: *mut u8,
        left: &std::sync::atomic::AtomicI64,
    ) -> Result<Option<(PageRuns, u64)>, ()> {
        const PART: usize = PAGE / 16;
        if parts == 0 {
            return Ok(Some((PageRuns::EMPTY, 0)));
        }
        struct MergeScratch {
            title: Vec<u8>,
            runs: Vec<(usize, usize)>,
        }
        thread_local! {
            static SCRATCH: std::cell::RefCell<MergeScratch> = const {
                std::cell::RefCell::new(MergeScratch { title: Vec::new(), runs: Vec::new() })
            };
        }
        let use_safecopy = crate::watch::soft().is_none() && crate::safecopy::on();
        SCRATCH.with_borrow_mut(|scratch| {
            let title = &mut scratch.title;
            if title.len() < PAGE {
                title.resize(PAGE, 0);
            }
            let hi = lo + n;
            let page_base = (lo / PAGE) * PAGE;
            let mut sub_spans: [(usize, usize); 16] = [(0, 0); 16];
            let mut sub_n = 0usize;
            if parts == u16::MAX {
                sub_spans[0] = (lo, hi);
                sub_n = 1;
            } else {
                let mut bit = 0usize;
                while bit < 16 {
                    if (parts >> bit) & 1 == 0 {
                        bit += 1;
                        continue;
                    }
                    let start_bit = bit;
                    while bit < 16 && (parts >> bit) & 1 != 0 {
                        bit += 1;
                    }
                    let s_lo = (page_base + start_bit * PART).max(lo);
                    let s_hi = (page_base + bit * PART).min(hi);
                    if s_lo < s_hi {
                        sub_spans[sub_n] = (s_lo, s_hi);
                        sub_n += 1;
                    }
                }
            }
            if sub_n == 0 {
                return Ok(Some((PageRuns::EMPTY, 0)));
            }
            let at = lo - self.start as usize;
            let all_runs = &mut scratch.runs;
            all_runs.clear();
            let mut total_bytes = 0u64;
            if self.card.is_some() {
                let mapping = self.card_data_range(at, n);
                // SAFETY: `mapping` covers `[at, at + n)` and the caller holds
                // the merge locks keeping other writers out of these bytes.
                let held_full = unsafe { std::slice::from_raw_parts_mut(mapping.ptr_at(at), n) };
                for &(s_lo, s_hi) in &sub_spans[..sub_n] {
                    let s_len = s_hi - s_lo;
                    let off = s_lo - lo;
                    let title_slice = &mut title[..s_len];
                    // SAFETY: `title_slice` has length `s_len`; `s_lo` is title
                    // memory protected by `safecopy`'s VEH handler, falling back
                    // to `read_into` on any unmapped/guarded/soft-view page.
                    let fast_ok = use_safecopy
                        && unsafe { crate::safecopy::copy(title_slice.as_mut_ptr(), s_lo as *const u8, s_len) };
                    if !fast_ok && !crate::host::read_into(s_lo as *const u8, title_slice) {
                        return Ok(None);
                    }
                    let held_slice = &mut held_full[off..off + s_len];
                    // Maximum non-scatter (> 64 B) runs that `s_len` bytes can produce.
                    let max_copies = (s_len / 64) as i64 + 1;
                    if !crate::host::upcheck::on()
                        && left.fetch_sub(max_copies, Ordering::Relaxed) >= max_copies
                    {
                        let before_len = all_runs.len();
                        let before_last_m = all_runs.last().map_or(0, |r| r.1);
                        word_runs_and_update_into(s_lo, title_slice, held_slice, off, all_runs);
                        let merged_tail = before_len > 0 && all_runs[before_len - 1].1 > before_last_m;
                        if all_runs.len() == before_len && !merged_tail {
                            left.fetch_add(max_copies, Ordering::Relaxed);
                            continue;
                        }
                        let mut copies = 0i64;
                        if merged_tail {
                            let (r_abs, new_m) = all_runs[before_len - 1];
                            let delta = new_m - before_last_m;
                            if !crate::host::goes_as_words(at + r_abs + before_last_m, delta) {
                                copies += 1;
                            }
                            total_bytes += delta as u64;
                        }
                        for &(r_abs, m) in &all_runs[before_len..] {
                            if !crate::host::goes_as_words(at + r_abs, m) {
                                copies += 1;
                            }
                            total_bytes += m as u64;
                        }
                        let refund = max_copies - copies;
                        if refund != 0 {
                            left.fetch_add(refund, Ordering::Relaxed);
                        }
                    } else {
                        if !crate::host::upcheck::on() {
                            left.fetch_add(max_copies, Ordering::Relaxed);
                        }
                        let runs = word_runs(s_lo, title_slice, held_slice);
                        if runs.is_empty() {
                            continue;
                        }
                        let copies = runs
                            .iter()
                            .filter(|&&(r, m)| !crate::host::goes_as_words(at + off + r, m))
                            .count() as i64;
                        if copies > 0 && left.fetch_sub(copies, Ordering::Relaxed) < copies {
                            return Err(());
                        }
                        let was = crate::host::upcheck::on().then(|| held_slice.to_vec());
                        for &(r, m) in &runs {
                            held_slice[r..r + m].copy_from_slice(&title_slice[r..r + m]);
                            total_bytes += m as u64;
                            let r_abs = off + r;
                            match all_runs.last_mut() {
                                Some((prev_r, prev_m)) if *prev_r + *prev_m == r_abs => *prev_m += m,
                                _ => all_runs.push((r_abs, m)),
                            }
                        }
                        if let Some(was) = was {
                            crate::host::upcheck::note(self.id, at + off, &was, held_slice);
                        }
                    }
                }
                return Ok(Some((PageRuns::from_usize_runs(all_runs), total_bytes)));
            }
            // SAFETY: the caller's (`held` points directly to offset `at` inside
            // this page's `Chunk64K` snapshot for non-card copies).
            let held_full = unsafe { std::slice::from_raw_parts_mut(held, n) };
            for &(s_lo, s_hi) in &sub_spans[..sub_n] {
                let s_len = s_hi - s_lo;
                let off = s_lo - lo;
                let title_slice = &mut title[..s_len];
                // SAFETY: `title_slice` has length `s_len`; `s_lo` is title
                // memory protected by `safecopy`'s VEH handler, falling back
                // to `read_into` on any unmapped/guarded/soft-view page.
                let fast_ok = use_safecopy
                    && unsafe { crate::safecopy::copy(title_slice.as_mut_ptr(), s_lo as *const u8, s_len) };
                if !fast_ok && !crate::host::read_into(s_lo as *const u8, title_slice) {
                    return Ok(None);
                }
                let held_slice = &mut held_full[off..off + s_len];
                let runs = changed_runs(title_slice, held_slice);
                for &(r, m) in &runs {
                    // SAFETY: inside the copy's mapping. The card may be
                    // writing the copy beside these bytes; they are
                    // written here and nothing around them.
                    unsafe { std::ptr::copy_nonoverlapping(title_slice.as_ptr().add(r), self.data.add(at + off + r), m) };
                    held_slice[r..r + m].copy_from_slice(&title_slice[r..r + m]);
                    total_bytes += m as u64;
                    let r_abs = off + r;
                    match all_runs.last_mut() {
                        Some((prev_r, prev_m)) if *prev_r + *prev_m == r_abs => *prev_m += m,
                        _ => all_runs.push((r_abs, m)),
                    }
                }
            }
            Ok(Some((PageRuns::from_usize_runs(all_runs), total_bytes)))
        })
    }

    /// At submission: copies what changed of `[address, address + len)`
    /// since it was last copied (all of it if the memory is not
    /// write-watched). Returns the bytes copied.
    #[allow(dead_code)]
    pub(crate) fn update(&self, address: usize, len: usize) -> usize {
        self.update_with_ahead(&[], address, len)
    }

    /// Like [`Shadow::update`], using a pre-snapshotted `ahead` list from
    /// [`crate::watch::ahead_snapshot_into`] so ranges covered by `ask_once`,
    /// `published`, or `owned` read [`WRITTEN_EPOCHS`] lock-free without
    /// taking `JOURNAL.read()`, traversing `BTreeMap`, or allocating a `Vec`.
    pub(crate) fn update_with_ahead(&self, ahead: &[(usize, usize)], address: usize, len: usize) -> usize {
        self.update_ranges(ahead, address, len)
    }

    fn update_ranges(
        &self,
        ahead: &[(usize, usize)],
        address: usize,
        len: usize,
    ) -> usize {
        // In place: the card reads title memory itself.
        if self.place.is_some() {
            return 0;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return 0;
        }
        if self.has_pending.load(Ordering::Acquire) {
            let mut busy: Vec<(usize, usize)> = Vec::new();
            self.push_effective_pending(from, to, &mut busy);
            if !busy.is_empty() {
                // Around ranges shaders are writing: the gaps, each as below
                // (in the world most submissions have such ranges; copying the
                // gaps whole cost ~1 s per frame).
                busy.sort_unstable();
                let (mut at, mut bytes) = (from, 0);
                for (a, e) in busy {
                    if a > at && !self.nothing_new_raw(ahead, at, a - at) {
                        bytes += self.update_free(ahead, at, a);
                    }
                    at = at.max(e);
                }
                if at < to && !self.nothing_new_raw(ahead, at, to - at) {
                    bytes += self.update_free(ahead, at, to);
                }
                return bytes;
            }
        }
        self.update_free(ahead, from, to)
    }

    /// Queries dirty title-memory slices inside `[address, address + len)` that
    /// lie outside `self.pending` (mirroring [`Shadow::update_ranges`]) without
    /// modifying `self.data` or `self.copied`. Used by [`crate::host::cross`] to
    /// stage only changed pages of a conflicting non-carded buffer into a
    /// GPU-ordered transient upload buffer and then stamp epochs via
    /// [`Shadow::commit_dirty_runs`].
    fn dirty_free_gap(
        &self,
        ahead: &[(usize, usize)],
        g_from: usize,
        g_to: usize,
        prev: u8,
        out: &mut DirtyRuns,
    ) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let base = start / PAGE;
        thread_local! {
            static DIRTY_GAP_RUNS: std::cell::RefCell<Vec<(usize, usize, bool)>> =
                const { std::cell::RefCell::new(Vec::new()) };
            static DIRTY_AGAIN_AT: std::cell::RefCell<Vec<(usize, u64)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let epoch = if prev == NOT_WATCHED {
            None
        } else if let Some(pair) = crate::watch::lockfree_known_epoch(ahead, g_from, g_to) {
            Some(pair)
        } else {
            crate::watch::ensure_asked(g_from, g_to, true)
        };
        let Some((now, was_guarded)) = epoch else {
            if prev != NOT_WATCHED {
                self.watched.store(NOT_WATCHED, Ordering::Relaxed);
            }
            out.push_run(g_from, g_to);
            return;
        };
        let next = if prev == GUARDED || was_guarded { GUARDED } else { 1 };
        if next != prev {
            self.watched.store(next, Ordering::Relaxed);
            if next == GUARDED {
                crate::watch::note_shadow_diff_guarded(g_from, g_to, self.can_diff_guarded());
            }
        }
        // Lock-free read-only scan of `self.copied` + `self.ranged` (matching
        // `copy_stale_lockfree`, safe because `self.copied` uses Acquire
        // atomics and `self.ranged` uses the `ranged_seq` seqlock).
        let ranged = self.ranged_lockfree(g_from, g_to);
        let first_page = g_from / PAGE;
        let last_page = (g_to - 1) / PAGE;
        let mut gap_runs = DIRTY_GAP_RUNS.with_borrow_mut(std::mem::take);
        let mut again_at = DIRTY_AGAIN_AT.with_borrow_mut(std::mem::take);
        gap_runs.clear();
        again_at.clear();
        let mut cur_run = None::<(usize, bool)>;
        crate::watch::for_each_written_epoch(first_page, last_page + 1, |page, write| {
            let cur = self.copied[page - base].load(Ordering::Acquire);
            let taken = cur.max(ranged);
            if taken == 0 || write > taken {
                if (page * PAGE).max(start) >= g_from && ((page + 1) * PAGE).min(end) <= g_to {
                    out.stamp.push((page - base, now));
                }
                let again = taken != 0;
                if again && next == 1 {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = cur_run
                    && known != again
                {
                    gap_runs.push(((first * PAGE).max(g_from), (page * PAGE).min(g_to), known));
                    cur_run = None;
                }
                cur_run.get_or_insert((page, again));
            } else if let Some((first, known)) = cur_run.take() {
                gap_runs.push(((first * PAGE).max(g_from), (page * PAGE).min(g_to), known));
            }
        });
        if let Some((first, known)) = cur_run {
            gap_runs.push(((first * PAGE).max(g_from), ((last_page + 1) * PAGE).min(g_to), known));
        }
        if !gap_runs.is_empty() {
            // For write-watched buffers (`next == 1`), narrow previously-copied
            // pages to their dirty 4 KiB sub-pages via `watch::parts_written`,
            // avoiding up to 16× over-copying in `stage_noncarded_conflicts`.
            if next == 1 && !again_at.is_empty() {
                let parts = crate::watch::parts_written(&again_at);
                let narrowed = by_parts(std::mem::take(&mut gap_runs), &again_at, &parts);
                for (a, b, _) in &narrowed {
                    out.push_run(*a, *b);
                }
                gap_runs = narrowed;
            } else {
                for &(a, b, _) in &gap_runs {
                    out.push_run(a, b);
                }
            }
        }
        DIRTY_GAP_RUNS.with_borrow_mut(|slot| *slot = gap_runs);
        DIRTY_AGAIN_AT.with_borrow_mut(|slot| *slot = again_at);
        // Only record `ranged_gaps` for partial-page sub-ranges (matching
        // `copy_stale_lockfree`); whole-page spans are fully covered by `out.stamp`
        // so `commit_dirty_runs` stays 100% lock-free.
        if !((g_from == start || g_from.is_multiple_of(PAGE)) && (g_to == end || g_to.is_multiple_of(PAGE))) {
            out.ranged_gaps.push((g_from, g_to, now));
        }
    }

    pub(crate) fn dirty_free_runs(&self, ahead: &[(usize, usize)], address: usize, len: usize) -> DirtyRuns {
        let mut out = DirtyRuns::default();
        if self.place.is_some() {
            return out;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return out;
        }
        let prev = self.watched.load(Ordering::Relaxed);
        if prev == GUARDED {
            crate::watch::note_shadow_diff_guarded(from, to, self.can_diff_guarded());
        }
        if !self.has_pending.load(Ordering::Acquire) {
            self.dirty_free_gap(ahead, from, to, prev, &mut out);
            return out;
        }
        let mut busy: Vec<(usize, usize)> = Vec::new();
        self.push_effective_pending(from, to, &mut busy);
        if busy.is_empty() {
            self.dirty_free_gap(ahead, from, to, prev, &mut out);
            return out;
        }
        busy.sort_unstable();
        let mut at = from;
        for (a, e) in busy {
            if a > at {
                self.dirty_free_gap(ahead, at, a, prev, &mut out);
            }
            at = at.max(e);
        }
        if at < to {
            self.dirty_free_gap(ahead, at, to, prev, &mut out);
        }
        out
    }

    /// Commits write-watch epochs for a [`DirtyRuns`] plan whose bytes have
    /// been snapshotted into a GPU-ordered transient upload buffer, preventing
    /// subsequent submissions from re-uploading unchanged pages.
    pub(crate) fn commit_dirty_runs(&self, plan: &DirtyRuns) {
        if plan.stamp.is_empty() && plan.ranged_gaps.is_empty() {
            return;
        }
        if !plan.runs.is_empty() && has_gpu_resident() {
            let (mut min_lo, mut max_hi) = (usize::MAX, 0usize);
            for &(r_lo, r_hi) in &plan.runs {
                min_lo = min_lo.min(r_lo);
                max_hi = max_hi.max(r_hi);
            }
            gpu_resident_invalidate_runs(min_lo, max_hi, |out| {
                out.extend_from_slice(&plan.runs);
            });
        }
        for &(idx, now) in &plan.stamp {
            self.copied[idx].fetch_max(now, Ordering::Release);
        }
        if plan.ranged_gaps.is_empty() {
            return;
        }
        let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
        for &(from, to, now) in &plan.ranged_gaps {
            let prev1_len = self.ranged[1].1.load(Ordering::Relaxed).saturating_sub(self.ranged[1].0.load(Ordering::Relaxed));
            let update_longest = to - from >= prev1_len;
            let seq = self.ranged_seq.load(Ordering::Relaxed);
            self.ranged_seq.store(seq + 1, Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Release);
            self.ranged[0].0.store(from, Ordering::Relaxed);
            self.ranged[0].1.store(to, Ordering::Relaxed);
            self.ranged[0].2.store(now, Ordering::Relaxed);
            if update_longest {
                self.ranged[1].0.store(from, Ordering::Relaxed);
                self.ranged[1].1.store(to, Ordering::Relaxed);
                self.ranged[1].2.store(now, Ordering::Relaxed);
            }
            self.ranged_seq.store(seq + 2, Ordering::Release);
        }
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would copy
    /// nothing, and knows it without asking anything
    /// (`crate::watch::nothing_new`). `false` if it would have to ask.
    pub(crate) fn nothing_new(&self, address: usize, len: usize) -> bool {
        if self.place.is_some() {
            return true;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return true;
        }
        if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
            return false;
        }
        if self.writes_pending_in(from, to) {
            return false;
        }
        let same = crate::watch::nothing_new_single(from, to, start / PAGE, &self.copied, self.ranged_lockfree(from, to));
        #[cfg(feature = "diagnostics")]
        if same {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from) as u64);
        }
        same
    }

    /// Lock-free [`Shadow::nothing_new`] using a pre-snapshotted `ahead` list
    /// from [`crate::watch::ahead_snapshot_into`], ignoring `self.pending`.
    ///
    /// Returns `true` only when every page in `[address, address + len)` (clamped
    /// to this shadow) is covered by `ahead`/`published`/`owned` and has no CPU
    /// write newer than `self.copied`/`self.ranged`. Safe for both
    /// `merge_under_writes_shared` (which explicitly inspects `self.pending`
    /// sub-ranges) and `refresh_front` / `update_ranges` (where clean pages need
    /// no copy in any non-pending gap).
    #[inline]
    fn clear_clean_sub(&self) {
        // Fast path: nothing cached and no concurrent writer.
        if self.clean_sub[3].load(Ordering::Acquire) == 0 && (self.clean_sub[0].load(Ordering::Acquire) & 1) == 0 {
            return;
        }
        loop {
            let seq = self.clean_sub[0].load(Ordering::Acquire);
            if (seq & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            if self.clean_sub[0]
                .compare_exchange_weak(seq, seq + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.clean_sub[3].store(0, Ordering::Release);
                self.clean_sub[0].store(seq + 2, Ordering::Release);
                return;
            }
        }
    }

    #[inline]
    fn clean_sub_unchanged(&self, from: usize, to: usize, watched: u8, watch_covered: bool) -> bool {
        const WATCH_TAG: u64 = 1u64 << 63;
        const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        const ID12_MASK: u64 = 0x0FFF;
        let s1 = self.clean_sub[0].load(Ordering::Acquire);
        if (s1 & 1) != 0 {
            return false;
        }
        let sub_from = self.clean_sub[1].load(Ordering::Relaxed) as usize;
        let sub_to = self.clean_sub[2].load(Ordering::Relaxed) as usize;
        let packed = self.clean_sub[3].load(Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Acquire);
        if self.clean_sub[0].load(Ordering::Relaxed) != s1 {
            return false;
        }
        if packed == 0 || from < sub_from || to > sub_to {
            return false;
        }
        if watched == GUARDED {
            if (packed & WATCH_TAG) != 0 {
                return false;
            }
            let shard = ((packed >> 48) & 0xFF) as u8;
            let ep = packed & EP48_MASK;
            crate::watch::shard_epoch_unchanged(shard, ep)
        } else {
            if !watch_covered || (packed & WATCH_TAG) == 0 {
                return false;
            }
            let idx = ((packed >> 48) & ID12_MASK) as u16;
            let ep = packed & EP48_MASK;
            crate::watch::watch_stripe_epoch_unchanged(idx, ep)
        }
    }

    #[inline]
    fn commit_clean_sub_if_unchanged(&self, from: usize, to: usize, packed: u64) {
        const WATCH_TAG: u64 = 1u64 << 63;
        const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        const ID12_MASK: u64 = 0x0FFF;
        let still_unchanged = if (packed & WATCH_TAG) == 0 {
            crate::watch::shard_epoch_unchanged(((packed >> 48) & 0xFF) as u8, packed & EP48_MASK)
        } else {
            crate::watch::watch_stripe_epoch_unchanged(((packed >> 48) & ID12_MASK) as u16, packed & EP48_MASK)
        };
        if !still_unchanged {
            return;
        }
        let seq = self.clean_sub[0].load(Ordering::Acquire);
        if (seq & 1) != 0 {
            return;
        }
        if self.clean_sub[0]
            .compare_exchange(seq, seq + 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        // Re-verify `has_pending` after taking the SeqLock so a concurrent
        // `Shadow::writing` -> `clear_clean_stripes` can never be overwritten.
        if !self.has_pending.load(Ordering::Acquire) {
            self.clean_sub[1].store(from as u64, Ordering::Relaxed);
            self.clean_sub[2].store(to as u64, Ordering::Relaxed);
            self.clean_sub[3].store(packed, Ordering::Release);
        }
        self.clean_sub[0].store(seq + 2, Ordering::Release);
    }

    #[inline]
    fn clear_clean_stripes(&self) {
        for slot in &self.clean_stripe_epochs {
            if slot.load(Ordering::Relaxed) != 0 {
                slot.store(0, Ordering::Release);
            }
        }
        self.clear_clean_sub();
    }

    #[inline]
    fn clean_stripes_unchanged(&self, from: usize, to: usize) -> bool {
        const WATCH_TAG: u64 = 1u64 << 63;
        const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        let base_stripe = (self.start as usize) >> 20;
        let s0 = (from >> 20) - base_stripe;
        let s1 = ((to - 1) >> 20) - base_stripe;
        for s in s0..=s1 {
            let Some(cell) = self.clean_stripe_epochs.get(s) else {
                return false;
            };
            let packed = cell.load(Ordering::Acquire);
            if packed == 0 || (packed & WATCH_TAG) != 0 {
                return false;
            }
            let shard = ((packed >> 48) & 0xFF) as u8;
            let ep = packed & EP48_MASK;
            if !crate::watch::shard_epoch_unchanged(shard, ep) {
                cell.store(0, Ordering::Relaxed);
                return false;
            }
        }
        true
    }

    #[inline]
    fn snapshot_clean_stripes_before(&self, from: usize, to: usize) -> ([(usize, u8, u64); 8], usize) {
        const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let base_stripe = start >> 20;
        let s0 = (from >> 20) - base_stripe;
        let s1 = ((to - 1) >> 20) - base_stripe;
        let mut out = [(0usize, 0u8, 0u64); 8];
        let mut n = 0usize;
        for s in s0..=s1 {
            if n >= out.len() {
                break;
            }
            let va_stripe = base_stripe + s;
            let slot_lo = (va_stripe << 20).max(start);
            let slot_hi = ((va_stripe + 1) << 20).min(end);
            if from <= slot_lo
                && to >= slot_hi
                && s < self.clean_stripe_epochs.len()
                && let Some((shard, ep)) = crate::watch::clean_shard_epoch(slot_lo, slot_hi)
            {
                let masked = ep & EP48_MASK;
                if masked != 0 {
                    out[n] = (s, shard, masked);
                    n += 1;
                }
            }
        }
        (out, n)
    }

    #[inline]
    fn commit_clean_stripes_if_unchanged(&self, snaps: &[(usize, u8, u64)]) {
        for &(s, shard, ep) in snaps {
            if crate::watch::shard_epoch_unchanged(shard, ep) {
                self.clean_stripe_epochs[s].store(((shard as u64) << 48) | ep, Ordering::Release);
            }
        }
    }

    #[inline]
    fn watch_clean_stripes_enabled() -> bool {
        crate::toggled!("VICTORY_WATCH_CLEAN_STRIPES")
    }

    #[inline]
    fn watch_clean_stripes_unchanged(&self, from: usize, to: usize) -> bool {
        const WATCH_TAG: u64 = 1u64 << 63;
        const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        const ID12_MASK: u64 = 0x0FFF;
        let base_stripe = (self.start as usize) >> 20;
        let s0 = (from >> 20) - base_stripe;
        let s1 = ((to - 1) >> 20) - base_stripe;
        for s in s0..=s1 {
            let Some(cell) = self.clean_stripe_epochs.get(s) else {
                return false;
            };
            let packed = cell.load(Ordering::Acquire);
            if (packed & WATCH_TAG) == 0 {
                return false;
            }
            let idx = ((packed >> 48) & ID12_MASK) as u16;
            let ep48 = packed & EP48_MASK;
            if !crate::watch::watch_stripe_epoch_unchanged(idx, ep48) {
                cell.store(0, Ordering::Relaxed);
                return false;
            }
        }
        true
    }

    #[inline]
    fn snapshot_watch_stripes_before(&self, from: usize, to: usize) -> WatchStripeSnaps {
        const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let base_stripe = start >> 20;
        let s0 = (from >> 20) - base_stripe;
        let s1 = ((to - 1) >> 20) - base_stripe;
        let count = s1 - s0 + 1;
        if count <= 16 {
            let mut out = [(0usize, 0u16, 0u64); 16];
            let mut n = 0usize;
            for s in s0..=s1 {
                let va_stripe = base_stripe + s;
                let slot_lo = (va_stripe << 20).max(start);
                let slot_hi = ((va_stripe + 1) << 20).min(end);
                if from <= slot_lo && to >= slot_hi && s < self.clean_stripe_epochs.len() {
                    let (idx, ep) = crate::watch::watch_stripe_epoch(va_stripe);
                    let ep48 = ep & EP48_MASK;
                    if ep48 != 0 {
                        out[n] = (s, idx, ep48);
                        n += 1;
                    }
                }
            }
            WatchStripeSnaps::Inline(out, n)
        } else {
            let mut out = Vec::with_capacity(count);
            for s in s0..=s1 {
                let va_stripe = base_stripe + s;
                let slot_lo = (va_stripe << 20).max(start);
                let slot_hi = ((va_stripe + 1) << 20).min(end);
                if from <= slot_lo && to >= slot_hi && s < self.clean_stripe_epochs.len() {
                    let (idx, ep) = crate::watch::watch_stripe_epoch(va_stripe);
                    let ep48 = ep & EP48_MASK;
                    if ep48 != 0 {
                        out.push((s, idx, ep48));
                    }
                }
            }
            WatchStripeSnaps::Heap(out)
        }
    }

    #[inline]
    fn commit_watch_stripes_if_unchanged(&self, snaps: &[(usize, u16, u64)]) {
        const WATCH_TAG: u64 = 1u64 << 63;
        const ID12_MASK: u64 = 0x0FFF;
        for &(s, idx, ep48) in snaps {
            if crate::watch::watch_stripe_epoch_unchanged(idx, ep48) {
                self.clean_stripe_epochs[s].store(
                    WATCH_TAG | (((idx as u64) & ID12_MASK) << 48) | ep48,
                    Ordering::Release,
                );
            }
        }
    }

    pub(crate) fn nothing_new_raw(&self, ahead: &[(usize, usize)], address: usize, len: usize) -> bool {
        if self.place.is_some() {
            return true;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return true;
        }
        let watched = self.watched.load(Ordering::Relaxed);
        if !matches!(watched, 1 | GUARDED) {
            return false;
        }
        let single_stripe = (from >> 20) == ((to - 1) >> 20);
        if watched == GUARDED
            && (self.clean_stripes_unchanged(from, to)
                || (single_stripe && self.clean_sub_unchanged(from, to, GUARDED, false)))
        {
            // writing() publishes the pending range before it clears these
            // stamps. Apply the same overlap check as nothing_new_with even
            // on a cache hit. Disjoint ranges can still use the stamp.
            if self.writes_pending_in(from, to) {
                return false;
            }
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::Checked, (to - from) as u64);
                add(C::Unchanged, (to - from) as u64);
            }
            return true;
        }
        let watch_stripes_on = watched == 1 && Self::watch_clean_stripes_enabled();
        let watch_covered = watch_stripes_on
            && !self.has_pending.load(Ordering::Acquire)
            && crate::watch::is_covered_by_ahead_lockfree(ahead, from, to);
        if watch_covered
            && (self.watch_clean_stripes_unchanged(from, to)
                || (single_stripe && self.clean_sub_unchanged(from, to, 1, true)))
        {
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::Checked, (to - from) as u64);
                add(C::Unchanged, (to - from) as u64);
            }
            return true;
        }
        // Snapshot stripe epochs BEFORE `nothing_new_with` and commit only if
        // STILL unchanged AFTER `nothing_new_with == true` (100% TOCTOU-free, `#291`).
        let pre_snaps = if watched == GUARDED && !self.has_pending.load(Ordering::Acquire) {
            Some(self.snapshot_clean_stripes_before(from, to))
        } else {
            None
        };
        let pre_watch_snaps = if watch_covered {
            Some(self.snapshot_watch_stripes_before(from, to))
        } else {
            None
        };
        let pre_sub: Option<u64> = if single_stripe {
            const WATCH_TAG: u64 = 1u64 << 63;
            const EP48_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
            const ID12_MASK: u64 = 0x0FFF;
            if let Some((_, 0)) = pre_snaps {
                crate::watch::clean_shard_epoch(from, to).and_then(|(shard, ep)| {
                    let ep48 = ep & EP48_MASK;
                    (ep48 != 0).then_some(((shard as u64) << 48) | ep48)
                })
            } else if let Some(ref snaps) = pre_watch_snaps
                && snaps.as_slice().is_empty()
            {
                let (idx, ep) = crate::watch::watch_stripe_epoch(from >> 20);
                let ep48 = ep & EP48_MASK;
                (ep48 != 0).then_some(WATCH_TAG | (((idx as u64) & ID12_MASK) << 48) | ep48)
            } else {
                None
            }
        } else {
            None
        };
        let same = if watch_covered {
            crate::watch::nothing_new_covered(from, to, start / PAGE, &self.copied, self.ranged_lockfree(from, to))
        } else {
            crate::watch::nothing_new_with(ahead, from, to, start / PAGE, &self.copied, self.ranged_lockfree(from, to))
        };
        if same
            && let Some((snaps, n)) = pre_snaps
            && n > 0
            && !self.has_pending.load(Ordering::Acquire)
        {
            self.commit_clean_stripes_if_unchanged(&snaps[..n]);
        }
        if same
            && let Some(snaps) = pre_watch_snaps
            && !snaps.as_slice().is_empty()
            && !self.has_pending.load(Ordering::Acquire)
        {
            self.commit_watch_stripes_if_unchanged(snaps.as_slice());
        }
        if same
            && let Some(packed) = pre_sub
            && !self.has_pending.load(Ordering::Acquire)
        {
            self.commit_clean_sub_if_unchanged(from, to, packed);
        }
        #[cfg(feature = "diagnostics")]
        if same {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from) as u64);
        }
        same
    }

    /// Lock-free [`Shadow::nothing_new`] using a pre-snapshotted `ahead` list
    /// from [`crate::watch::ahead_snapshot_into`]. Acquires zero locks on the
    /// common (no pending shader writes) path.
    pub(crate) fn nothing_new_with(&self, ahead: &[(usize, usize)], address: usize, len: usize) -> bool {
        if self.place.is_some() {
            return true;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return true;
        }
        if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
            return false;
        }
        // Around ranges shaders are writing the refresh asks gap by gap.
        if self.writes_pending_in(from, to) {
            return false;
        }
        let same = crate::watch::nothing_new_with(ahead, from, to, start / PAGE, &self.copied, self.ranged_lockfree(from, to));
        #[cfg(feature = "diagnostics")]
        if same {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from) as u64);
        }
        same
    }

    /// Lock-free SeqLock read of `ranged` for [`Shadow::nothing_new_with`].
    #[inline]
    fn ranged_lockfree(&self, from: usize, to: usize) -> u64 {
        loop {
            let s1 = self.ranged_seq.load(Ordering::Acquire);
            if s1 == 0 {
                return 0;
            }
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let mut best = 0u64;
            for slot in &self.ranged {
                let a = slot.0.load(Ordering::Relaxed);
                let b = slot.1.load(Ordering::Relaxed);
                let t = slot.2.load(Ordering::Relaxed);
                if a <= from && to <= b && t > best {
                    best = t;
                }
            }
            std::sync::atomic::fence(Ordering::Acquire);
            if self.ranged_seq.load(Ordering::Relaxed) == s1 {
                return best;
            }
        }
    }
}

/// Lightweight release-mode breakdown when `VICTORY_PROF_REFRESH=1`:
/// 0: update_free calls, 1: watch::writes ns, 2: copy_stale ns,
/// 3: not_watched copy ns, 4: not_watched calls, 5: not_watched bytes,
/// 6: take copy_mapped ns, 7: take word_runs ns, 8: take_landed ns,
/// 9: Shadow::copy plain ns, 10: parts_written ns, 11: take_all bytes.
static REF_PROF: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
/// Extra `VICTORY_PROF_REFRESH=1` counters: copy_lock wait ns, sub_workers fallback count.
static COPY_LOCK_WAIT_NS: AtomicU64 = AtomicU64::new(0);
static WIDE_SUB_FALLBACK: AtomicU64 = AtomicU64::new(0);
/// `merge_under_writes_shared` sub-stage ns when `VICTORY_PROF_REFRESH=1`:
/// 0=ask/guard, 1=stale_scan+parts, 2=merging_lock, 3=merge_pages, 4=dirty+stamp.
static UNDER_PROF: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(crate) fn ref_prof_take() -> [u64; 12] {
    std::array::from_fn(|i| REF_PROF[i].swap(0, Ordering::Relaxed))
}

pub(crate) fn ref_extra_take() -> [u64; 2] {
    [
        COPY_LOCK_WAIT_NS.swap(0, Ordering::Relaxed),
        WIDE_SUB_FALLBACK.swap(0, Ordering::Relaxed),
    ]
}

pub(crate) fn under_prof_take() -> [u64; 5] {
    std::array::from_fn(|i| UNDER_PROF[i].swap(0, Ordering::Relaxed))
}

impl Shadow {
    /// [`Shadow::update`] of `[from, to)` (inside the buffer) where no
    /// shader writes.
    fn update_free(
        &self,
        ahead: &[(usize, usize)],
        from: usize,
        to: usize,
    ) -> usize {
        let prof = crate::watch::prof_refresh();
        if prof {
            REF_PROF[0].fetch_add(1, Ordering::Relaxed);
        }
        let prev = self.watched.load(Ordering::Relaxed);
        if prev == GUARDED {
            crate::watch::note_shadow_diff_guarded(from, to, self.can_diff_guarded());
        }
        if prev != NOT_WATCHED {
            let t0 = prof.then(std::time::Instant::now);
            let fast = crate::watch::lockfree_known_epoch(ahead, from, to);
            if let Some((now, was_guarded)) = fast {
                if let Some(t) = t0 {
                    REF_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                let next = if prev == GUARDED || was_guarded { GUARDED } else { 1 };
                if next != prev {
                    self.watched.store(next, Ordering::Relaxed);
                    if next == GUARDED {
                        crate::watch::note_shadow_diff_guarded(from, to, self.can_diff_guarded());
                    }
                }
                let t1 = prof.then(std::time::Instant::now);
                let copied = self.copy_stale_lockfree(from, to, now);
                if let Some(t) = t1 {
                    REF_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
                }
                return copied;
            }
            let res = crate::watch::ensure_asked(from, to, true);
            if let Some(t) = t0 {
                REF_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            if let Some((now, was_guarded)) = res {
                let next = if prev == GUARDED || was_guarded { GUARDED } else { 1 };
                if next != prev {
                    self.watched.store(next, Ordering::Relaxed);
                    if next == GUARDED {
                        crate::watch::note_shadow_diff_guarded(from, to, self.can_diff_guarded());
                    }
                }
                let t1 = prof.then(std::time::Instant::now);
                let copied = self.copy_stale_lockfree(from, to, now);
                if let Some(t) = t1 {
                    REF_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
                }
                return copied;
            }
            self.watched.store(NOT_WATCHED, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            say_not_watched(from, to);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::WholeBytes, (to - from) as u64);
        let t_nw = prof.then(std::time::Instant::now);
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        self.copy(from, to);
        if has_gpu_resident() {
            gpu_resident_invalidate_range(from, to);
        }
        if let Some(t) = t_nw {
            REF_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            REF_PROF[4].fetch_add(1, Ordering::Relaxed);
            REF_PROF[5].fetch_add((to - from) as u64, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::whole(from, to - from, started.elapsed().as_micros() as u64);
        to - from
    }
}

/// Diagnostics: what Windows says of memory a copy found not write-watched
/// (copied whole at every refresh), once for each of its first 16
/// allocations: where the allocation starts, its region, kind and
/// protections, to find who made it without write watching.
#[cfg(feature = "diagnostics")]
fn say_not_watched(from: usize, to: usize) {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    // SAFETY: plain data the query fills in.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    if unsafe { VirtualQuery(from as *const std::ffi::c_void, &mut info, size_of_val(&info)) } == 0 {
        return;
    }
    let base = info.AllocationBase as usize;
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= 16 || seen.contains(&base) {
            return;
        }
        seen.push(base);
    }
    tracing::info!(
        range = format_args!("{from:#x}+{:#x}", to - from),
        allocation = format_args!("{base:#x}"),
        region = format_args!("{:#x}+{:#x}", info.BaseAddress as usize, info.RegionSize),
        kind = format_args!("{:#x}", info.Type),
        state = format_args!("{:#x}", info.State),
        protect = format_args!("{:#x}", info.Protect),
        allocation_protect = format_args!("{:#x}", info.AllocationProtect),
        "memory a copy found not write-watched (copied whole at every refresh)"
    );
}

impl Shadow {
    /// Copies the pages of `[from, to)` written after their last copy
    /// (`written`: last writes by page, in page order; `now`: this
    /// asking), whole pages within the buffer.
    #[allow(dead_code)]
    fn copy_stale(&self, from: usize, to: usize, now: u64, written: &[(usize, u64)]) -> usize {
        let base = self.start as usize / PAGE;
        let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut writes = written.iter().peekable();
        // Pages the range holds in part are never noted in `copied`, and
        // were copied again at every refresh of the range, written or not:
        // of the heap's buffer views alone two ends for each of 4,400
        // copies, every frame. A range that was taken whole, and not written
        // since, is as it was.
        let ranged = self.ranged_lockfree(from, to);
        let (mut runs, mut run) = (Vec::new(), None::<(usize, bool)>);
        // Pages taken before and written since: in the order of their runs.
        let mut again_at: Vec<(usize, u64)> = Vec::new();
        // Whole pages whose copied epoch becomes `now` once `take_all` finishes:
        // lock-free `nothing_new_with` / `nothing_new_single` readers load `copied`
        // without `copy_lock`, so stamps must be published only after their bytes land.
        let mut stamp: Vec<usize> = Vec::new();
        let last = (to - 1) / PAGE;
        let lazy_on = lazy_back() && self.card.is_some();
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        for page in from / PAGE..=last {
            let write = match writes.peek() {
                Some(&&(p, w)) if p == page => {
                    writes.next();
                    w
                }
                _ => 0,
            };
            let cur = self.copied[page - base].load(Ordering::Relaxed);
            let taken = cur.max(ranged);
            if taken == 0 || write > taken {
                // Wave 11B-1: on any carded shadow, skip reading a `PAGE_NOACCESS`
                // GPU-resident 64 KiB block (even on `taken == 0` recycled sub-views),
                // because `GPU_RESIDENT_MAP` + `cross::plan` already forwards live GPU
                // bytes GPU->GPU without triggering synchronous `LAZY_FETCH` stalls.
                if lazy_on && crate::watch::is_gpu_resident(page * PAGE) {
                    if let Some((first, known)) = run.take() {
                        runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    }
                    if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                        stamp.push(page - base);
                    }
                    continue;
                }
                // A page only partly in the range is copied in part: it
                // stays stale for the rest.
                if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                    stamp.push(page - base);
                }
                // Cut where pages taken before meet pages never taken.
                let again = taken != 0;
                if again {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = run
                    && known != again
                {
                    runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    run = None;
                }
                run.get_or_insert((page, again));
            } else if let Some((first, known)) = run.take() {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
            }
        }
        // Cut to the range: next to it shaders may be writing the copy.
        if let Some((first, known)) = run {
            runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
        }
        let bytes = if runs.is_empty() {
            0
        } else {
            let runs = if again_at.is_empty() {
                runs
            } else {
                let tp = crate::watch::prof_refresh().then(std::time::Instant::now);
                let parts = crate::watch::parts_written(&again_at);
                if let Some(t) = tp {
                    REF_PROF[10].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                by_parts(runs, &again_at, &parts)
            };
            let b = self.take_all(&runs);
            if crate::watch::prof_refresh() {
                REF_PROF[11].fetch_add(b as u64, Ordering::Relaxed);
            }
            if b > 0 && has_gpu_resident() && runs.iter().any(|&(_, _, known)| known) {
                gpu_resident_invalidate_runs(from, to, |out| {
                    out.reserve(runs.len());
                    for &(r_lo, r_hi, known) in &runs {
                        if known {
                            out.push((r_lo, r_hi));
                        }
                    }
                });
            }
            b
        };
        for i in stamp {
            self.copied[i].store(now, Ordering::Release);
        }
        // All of the range is in the copy as of this asking.
        let prev1_len = self.ranged[1].1.load(Ordering::Relaxed).saturating_sub(self.ranged[1].0.load(Ordering::Relaxed));
        let update_longest = to - from >= prev1_len;
        let seq = self.ranged_seq.load(Ordering::Relaxed);
        self.ranged_seq.store(seq + 1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.ranged[0].0.store(from, Ordering::Relaxed);
        self.ranged[0].1.store(to, Ordering::Relaxed);
        self.ranged[0].2.store(now, Ordering::Relaxed);
        if update_longest {
            self.ranged[1].0.store(from, Ordering::Relaxed);
            self.ranged[1].1.store(to, Ordering::Relaxed);
            self.ranged[1].2.store(now, Ordering::Relaxed);
        }
        self.ranged_seq.store(seq + 2, Ordering::Release);
        bytes
    }

    /// Lock-free counterpart of [`Shadow::copy_stale`]: reads per-page write
    /// epochs directly from [`crate::watch::for_each_written_epoch`] without
    /// locking `JOURNAL` or allocating a `written` `Vec`, and runs `take_all`
    /// without holding `copy_lock` so disjoint 4 MiB stripe chunks of a giant
    /// shadow refresh in parallel across `victory-wide`.
    fn copy_stale_lockfree(&self, from: usize, to: usize, now: u64) -> usize {
        thread_local! {
            static STALE_RUNS: std::cell::RefCell<Vec<(usize, usize, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
            static STALE_AGAIN: std::cell::RefCell<Vec<(usize, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
            static STALE_STAMP: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let base = self.start as usize / PAGE;
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let ranged = self.ranged_lockfree(from, to);
        let mut runs = STALE_RUNS.with_borrow_mut(std::mem::take);
        let mut again_at = STALE_AGAIN.with_borrow_mut(std::mem::take);
        let mut stamp = STALE_STAMP.with_borrow_mut(std::mem::take);
        runs.clear();
        again_at.clear();
        stamp.clear();
        let mut run = None::<(usize, bool)>;
        let is_guarded = self.watched.load(Ordering::Relaxed) == GUARDED;
        let first_page = from / PAGE;
        let last = (to - 1) / PAGE;
        let lazy_on = lazy_back() && self.card.is_some();
        crate::watch::for_each_written_epoch(first_page, last + 1, |page, write| {
            let cur = self.copied[page - base].load(Ordering::Acquire);
            let taken = cur.max(ranged);
            if taken == 0 || write > taken {
                // Wave 11B-1: on any carded shadow, skip reading a `PAGE_NOACCESS`
                // GPU-resident 64 KiB block (even on `taken == 0` recycled sub-views),
                // because `GPU_RESIDENT_MAP` + `cross::plan` already forwards live GPU
                // bytes GPU->GPU without triggering synchronous `LAZY_FETCH` stalls.
                if lazy_on && crate::watch::is_gpu_resident(page * PAGE) {
                    if let Some((first, known)) = run.take() {
                        runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    }
                    if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                        stamp.push(page - base);
                    }
                    return;
                }
                if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                    stamp.push(page - base);
                }
                let again = taken != 0;
                if again && !is_guarded {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = run
                    && known != again
                {
                    runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    run = None;
                }
                run.get_or_insert((page, again));
            } else if let Some((first, known)) = run.take() {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
            }
        });
        if let Some((first, known)) = run {
            runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
        }
        let bytes = if runs.is_empty() {
            0
        } else {
            let b = if again_at.is_empty() {
                self.take_all(&runs)
            } else {
                let tp = crate::watch::prof_refresh().then(std::time::Instant::now);
                let parts = crate::watch::parts_written(&again_at);
                if let Some(t) = tp {
                    REF_PROF[10].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                let split = by_parts(std::mem::take(&mut runs), &again_at, &parts);
                let b = self.take_all(&split);
                runs = split;
                b
            };
            if crate::watch::prof_refresh() {
                REF_PROF[11].fetch_add(b as u64, Ordering::Relaxed);
            }
            if b > 0 && has_gpu_resident() && runs.iter().any(|&(_, _, known)| known) {
                gpu_resident_invalidate_runs(from, to, |out| {
                    out.reserve(runs.len());
                    for &(r_lo, r_hi, known) in &runs {
                        if known {
                            out.push((r_lo, r_hi));
                        }
                    }
                });
            }
            b
        };
        for &i in &stamp {
            self.copied[i].fetch_max(now, Ordering::Release);
        }
        STALE_RUNS.with_borrow_mut(|v| *v = runs);
        STALE_AGAIN.with_borrow_mut(|v| *v = again_at);
        STALE_STAMP.with_borrow_mut(|v| *v = stamp);
        let all_whole_pages =
            (from == start || from.is_multiple_of(PAGE)) && (to == end || to.is_multiple_of(PAGE));
        if !all_whole_pages {
            let t_cl = crate::watch::prof_refresh().then(std::time::Instant::now);
            let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = t_cl {
                COPY_LOCK_WAIT_NS.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let prev1_len = self.ranged[1]
                .1
                .load(Ordering::Relaxed)
                .saturating_sub(self.ranged[1].0.load(Ordering::Relaxed));
            let update_longest = to - from >= prev1_len;
            let seq = self.ranged_seq.load(Ordering::Relaxed);
            self.ranged_seq.store(seq + 1, Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Release);
            self.ranged[0].0.store(from, Ordering::Relaxed);
            self.ranged[0].1.store(to, Ordering::Relaxed);
            self.ranged[0].2.store(now, Ordering::Relaxed);
            if update_longest {
                self.ranged[1].0.store(from, Ordering::Relaxed);
                self.ranged[1].1.store(to, Ordering::Relaxed);
                self.ranged[1].2.store(now, Ordering::Relaxed);
            }
            self.ranged_seq.store(seq + 2, Ordering::Release);
        }
        bytes
    }
}

#[cfg(test)]
static WC_WIDE_FLUSHES: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// `(active, wc_dirty)` on `victory-wide` workers while inside a batched
    /// refresh (`Batch::refresh_front`, `Batch::flush_all`, `Shadow::copy`):
    /// - `active`: lets nested `Shadow::take_all` use its zero-`DirtySlots`
    ///   serial fast-path and lets `Shadow::copy_bytes_only` stream BAR WC
    ///   copies via `copy_mapped_wc_nofence` without per-chunk `sfence`.
    /// - `wc_dirty`: set when any `copy_mapped_wc_nofence` ran in this scope so
    ///   the outermost [`RefreshWideGuard`] issues one `_mm_sfence()` on drop.
    static IN_REFRESH_WIDE: std::cell::Cell<(bool, bool)> = const { std::cell::Cell::new((false, false)) };
}

pub(crate) struct RefreshWideGuard(bool);

impl Drop for RefreshWideGuard {
    fn drop(&mut self) {
        let (_, wc_dirty) = IN_REFRESH_WIDE.get();
        if !self.0 {
            IN_REFRESH_WIDE.set((false, false));
            if wc_dirty {
                #[cfg(target_arch = "x86_64")]
                // SAFETY: flush all batched non-temporal `vmovntdq` WC stores
                // performed on this thread inside the outermost refresh scope.
                unsafe {
                    std::arch::x86_64::_mm_sfence();
                }
                #[cfg(test)]
                WC_WIDE_FLUSHES.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            IN_REFRESH_WIDE.set((true, wc_dirty));
        }
    }
}

pub(crate) fn enter_refresh_wide() -> RefreshWideGuard {
    let (was_active, wc_dirty) = IN_REFRESH_WIDE.get();
    IN_REFRESH_WIDE.set((true, wc_dirty));
    RefreshWideGuard(was_active)
}

#[inline]
fn in_refresh_wide() -> bool {
    IN_REFRESH_WIDE.get().0
}

#[inline]
fn mark_refresh_wide_wc_dirty() {
    let (active, _) = IN_REFRESH_WIDE.get();
    IN_REFRESH_WIDE.set((active, true));
}

/// [`Shadow::take`] of `runs` (from, to, known), on several threads if
/// they are long: the big heap's copy has some 4 MB of them in each of
/// 14 refreshes a frame, on one thread while the others had nothing.
impl Shadow {
    fn take_all(&self, runs: &[(usize, usize, bool)]) -> usize {
        thread_local! {
            static DIRTY_TLS: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        const LONG: usize = 128 << 10;
        const PART: usize = 128 << 10;
        let bytes = runs.iter().map(|r| r.1 - r.0).sum();
        let diff_guarded = self.can_diff_guarded();
        if bytes < LONG || in_refresh_wide() {
            let landed_bulk = !self.changes_only.load(Ordering::Relaxed)
                && self.card.is_some()
                && self.landing.load(Ordering::Acquire)
                && land_echo()
                && !crate::host::upcheck::on();
            if landed_bulk {
                DIRTY_TLS.with_borrow_mut(|dirty| {
                    dirty.clear();
                    let mut cleared_any = false;
                    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
                    for &(from, to, known) in runs {
                        if known {
                            if self.take_landed_into(from, to, dirty) {
                                cleared_any = true;
                            }
                        } else {
                            self.copy_bytes_only(from, to);
                            let (lo, hi) = (from.max(start), to.min(end));
                            if lo < hi {
                                dirty.push((lo - start, hi - start));
                            }
                        }
                    }
                    if cleared_any {
                        self.maybe_clear_landing();
                    }
                    self.card_changed_runs(dirty.drain(..));
                });
            } else if diff_guarded {
                DIRTY_TLS.with_borrow_mut(|dirty| {
                    dirty.clear();
                    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
                    for &(from, to, known) in runs {
                        if known {
                            self.diff_copy_into(from, to, dirty);
                        } else {
                            self.copy_bytes_only(from, to);
                            let (lo, hi) = (from.max(start), to.min(end));
                            if lo < hi {
                                dirty.push((lo - start, hi - start));
                            }
                        }
                    }
                    self.card_changed_runs(dirty.drain(..));
                });
            } else if !self.changes_only.load(Ordering::Relaxed)
                && self.card.is_some()
                && !crate::host::upcheck::on()
            {
                DIRTY_TLS.with_borrow_mut(|dirty| {
                    dirty.clear();
                    let (start, end) = (self.start as usize, (self.start + self.len) as usize);
                    const LONG_COPY: usize = 256 << 10;
                    const PART_COPY: usize = 128 << 10;
                    for &(from, to, _) in runs {
                        let (lo, hi) = (from.max(start), to.min(end));
                        if lo >= hi {
                            continue;
                        }
                        let len = hi - lo;
                        if len >= LONG_COPY {
                            let chunks = len.div_ceil(PART_COPY);
                            wide_each_scoped(chunks, 1, &|c_lo, c_hi| {
                                let _in_wide = enter_refresh_wide();
                                for idx in c_lo..c_hi {
                                    let cf = lo + idx * PART_COPY;
                                    let ct = (cf + PART_COPY).min(hi);
                                    self.copy_bytes_only(cf, ct);
                                }
                            });
                        } else {
                            self.copy_bytes_only(lo, hi);
                        }
                        dirty.push((lo - start, hi - start));
                    }
                    self.card_changed_runs(dirty.drain(..));
                });
            } else {
                for &(from, to, known) in runs {
                    self.take(from, to, known);
                }
            }
            return bytes;
        }
        let landed_bulk = !self.changes_only.load(Ordering::Relaxed)
            && self.card.is_some()
            && self.landing.load(Ordering::Acquire)
            && land_echo()
            && !crate::host::upcheck::on();
        let plain_bulk = !self.changes_only.load(Ordering::Relaxed) && !landed_bulk;
        let mut parts = Vec::with_capacity(bytes / PART + runs.len());
        for &(from, to, known) in runs {
            let mut at = from;
            while at < to {
                // Whole pages to a part.
                let next = ((at / PAGE) * PAGE + PART).min(to);
                parts.push((at, next, known));
                at = next;
            }
        }
        if plain_bulk {
            let prof = crate::watch::prof_refresh();
            if diff_guarded {
                struct DirtySlots(Vec<std::cell::UnsafeCell<Vec<(usize, usize)>>>);
                // SAFETY: each part index `i` is claimed exclusively by one worker
                // in `wide_each_scoped(parts.len(), 1, ...)`.
                unsafe impl Sync for DirtySlots {}
                impl DirtySlots {
                    #[allow(clippy::mut_from_ref)]
                    unsafe fn slot_mut(&self, index: usize) -> &mut Vec<(usize, usize)> {
                        // SAFETY: caller guarantees exclusive access to `index`.
                        unsafe { &mut *self.0[index].get() }
                    }
                }
                let slots = DirtySlots((0..parts.len()).map(|_| std::cell::UnsafeCell::new(Vec::new())).collect());
                let slots_ref = &slots;
                let (start, end) = (self.start as usize, (self.start + self.len) as usize);
                wide_each_scoped(parts.len(), 1, &|lo, hi| {
                    let _in_wide = enter_refresh_wide();
                    for (i, &(from, to, known)) in parts[lo..hi].iter().enumerate() {
                        // SAFETY: `lo + i` is exclusively owned by this worker.
                        let out = unsafe { slots_ref.slot_mut(lo + i) };
                        let t = prof.then(std::time::Instant::now);
                        if known {
                            self.diff_copy_into(from, to, out);
                        } else {
                            self.copy_bytes_only(from, to);
                            let (clo, chi) = (from.max(start), to.min(end));
                            if clo < chi {
                                out.push((clo - start, chi - start));
                            }
                        }
                        if let Some(t) = t {
                            REF_PROF[9].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                    }
                });
                let merged_runs = slots.0.into_iter().flat_map(|cell| cell.into_inner());
                self.card_changed_runs(merged_runs);
                return bytes;
            }
            wide_each_scoped(parts.len(), 1, &|lo, hi| {
                let _in_wide = enter_refresh_wide();
                for &(from, to, _) in &parts[lo..hi] {
                    let t = prof.then(std::time::Instant::now);
                    self.copy_bytes_only(from, to);
                    if let Some(t) = t {
                        REF_PROF[9].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                }
            });
            let (start, end) = (self.start as usize, (self.start + self.len) as usize);
            self.card_changed_runs(runs.iter().filter_map(|&(from, to, _)| {
                let (lo, hi) = (from.max(start), to.min(end));
                (lo < hi).then_some((lo - start, hi - start))
            }));
            return bytes;
        }
        if landed_bulk {
            struct DirtySlots(Vec<std::cell::UnsafeCell<Vec<(usize, usize)>>>);
            // SAFETY: each part index `i` is claimed exclusively by one worker
            // in `wide_each_scoped(parts.len(), 1, ...)`.
            unsafe impl Sync for DirtySlots {}
            impl DirtySlots {
                #[allow(clippy::mut_from_ref)]
                unsafe fn slot_mut(&self, index: usize) -> &mut Vec<(usize, usize)> {
                    // SAFETY: caller guarantees exclusive access to `index`.
                    unsafe { &mut *self.0[index].get() }
                }
            }
            let slots = DirtySlots((0..parts.len()).map(|_| std::cell::UnsafeCell::new(Vec::new())).collect());
            let slots_ref = &slots;
            let prof = crate::watch::prof_refresh();
            let cleared_any = std::sync::atomic::AtomicBool::new(false);
            let (start, end) = (self.start as usize, (self.start + self.len) as usize);
            wide_each_scoped(parts.len(), 1, &|lo, hi| {
                let _in_wide = enter_refresh_wide();
                for (i, &(from, to, known)) in parts[lo..hi].iter().enumerate() {
                    // SAFETY: `lo + i` is exclusively owned by this worker.
                    let out = unsafe { slots_ref.slot_mut(lo + i) };
                    if known {
                        let t = prof.then(std::time::Instant::now);
                        if self.take_landed_into(from, to, out) {
                            cleared_any.store(true, Ordering::Relaxed);
                        }
                        if let Some(t) = t {
                            REF_PROF[8].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                    } else {
                        let t = prof.then(std::time::Instant::now);
                        self.copy_bytes_only(from, to);
                        let (clo, chi) = (from.max(start), to.min(end));
                        if clo < chi {
                            out.push((clo - start, chi - start));
                        }
                        if let Some(t) = t {
                            REF_PROF[9].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                    }
                }
            });
            if cleared_any.load(Ordering::Relaxed) {
                self.maybe_clear_landing();
            }
            let merged_runs = slots.0.into_iter().flat_map(|cell| cell.into_inner());
            self.card_changed_runs(merged_runs);
            return bytes;
        }
        struct DirtySlots(Vec<std::cell::UnsafeCell<Vec<(usize, usize)>>>);
        // SAFETY: each part index `i` is claimed exclusively by one worker
        // in `wide_each_scoped(parts.len(), 1, ...)`.
        unsafe impl Sync for DirtySlots {}
        impl DirtySlots {
            #[allow(clippy::mut_from_ref)]
            unsafe fn slot_mut(&self, index: usize) -> &mut Vec<(usize, usize)> {
                // SAFETY: caller guarantees exclusive access to `index`.
                unsafe { &mut *self.0[index].get() }
            }
        }
        let slots = DirtySlots((0..parts.len()).map(|_| std::cell::UnsafeCell::new(Vec::new())).collect());
        let slots_ref = &slots;
        wide_each_scoped(parts.len(), 1, &|lo, hi| {
            let _in_wide = enter_refresh_wide();
            for (i, &(from, to, known)) in parts[lo..hi].iter().enumerate() {
                // SAFETY: `lo + i` is exclusively owned by this worker.
                let out = unsafe { slots_ref.slot_mut(lo + i) };
                self.take_into(from, to, known, Some(out));
            }
        });
        let merged_runs = slots.0.into_iter().flat_map(|cell| cell.into_inner());
        self.card_changed_runs(merged_runs);
        bytes
    }

    fn landing_bits(&self) -> &[AtomicU64] {
        self.landings.get_or_init(|| {
            let first = self.start as usize / KERNEL_PAGE;
            let all = (self.start + self.len).div_ceil(KERNEL_PAGE as u64) as usize - first;
            (0..all.div_ceil(64)).map(|_| AtomicU64::new(0)).collect()
        })
    }

    fn maybe_clear_landing(&self) {
        let Some(bits) = self.landings.get() else {
            return;
        };
        let g1 = self.landing_gen.load(Ordering::Acquire);
        if g1 & 1 != 0 {
            return;
        }
        if bits.iter().any(|w| w.load(Ordering::Acquire) != 0) {
            return;
        }
        if self.landing_gen.load(Ordering::Acquire) != g1 {
            return;
        }
        self.landing.store(false, Ordering::Release);
        // Re-check in case a concurrent `note_landing` began after our `g1` check.
        if self.landing_gen.load(Ordering::Acquire) != g1 {
            self.landing.store(true, Ordering::Release);
        }
    }

    /// What shaders wrote in `[from, to)` (offsets) was put into title memory.
    fn note_landing(&self, from: usize, to: usize) {
        let first = self.start as usize / KERNEL_PAGE;
        let pages = (self.start as usize + from) / KERNEL_PAGE - first..(self.start as usize + to).div_ceil(KERNEL_PAGE) - first;
        if pages.is_empty() {
            return;
        }
        let bits = self.landing_bits();
        self.landing_gen.fetch_add(1, Ordering::AcqRel);
        let mut p = pages.start;
        while p < pages.end {
            let w = p / 64;
            let lo = p % 64;
            let hi = (pages.end - w * 64).min(64);
            let mask = (u64::MAX >> (64 - (hi - lo))) << lo;
            if let Some(slot) = bits.get(w) {
                slot.fetch_or(mask, Ordering::Release);
            }
            p = (w + 1) * 64;
        }
        self.landing.store(true, Ordering::Release);
        self.landing_gen.fetch_add(1, Ordering::Release);
    }

    /// [`Shadow::take`] of `[from, to)`, which the copy held before and which
    /// is written since: where it may be only the landing that wrote it, the
    /// 4 KiB that title memory and the CPU's side have alike are left as they
    /// are, and nothing of them is sent ([`land_echo`]).
    fn take_landed(&self, from: usize, to: usize) -> usize {
        let mut dirty_runs = Vec::new();
        if self.take_landed_into(from, to, &mut dirty_runs) {
            self.maybe_clear_landing();
        }
        if !dirty_runs.is_empty() {
            self.card_changed_runs(dirty_runs.into_iter());
        }
        to - from
    }

    /// Lock-free body of [`Shadow::take_landed`] that appends changed relative
    /// ranges into `dirty_runs` instead of locking `card.dirty` per slice.
    /// Returns whether any landing bitmap bit was cleared.
    fn take_landed_into(&self, from: usize, to: usize, dirty_runs: &mut Vec<(usize, usize)>) -> bool {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let start = self.start as usize;
        let end = (self.start + self.len) as usize;
        let first = start / KERNEL_PAGE;
        let first_p = from / KERNEL_PAGE - first;
        let last_p = to.div_ceil(KERNEL_PAGE) - first;
        // Runs of pages noted, and not noted (any more).
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        let mut any_noted = false;
        let mut cleared_any = false;
        if let Some(bits) = self.landings.get()
            && first_p < last_p
        {
            let w0 = first_p / 64;
            let w1 = ((last_p - 1) / 64).min(bits.len().saturating_sub(1));
            for w in w0..=w1 {
                let lo_bit = if w == w0 { first_p % 64 } else { 0 };
                let hi_bit = if w == (last_p - 1) / 64 { (last_p - 1) % 64 } else { 63 };
                let mask = (u64::MAX >> (63 - (hi_bit - lo_bit))) << lo_bit;
                if bits[w].load(Ordering::Acquire) & mask != 0 {
                    any_noted = true;
                    break;
                }
            }
            if any_noted {
                let push_run = |runs: &mut Vec<(usize, usize, bool)>, r_from: usize, r_to: usize, noted: bool| {
                    if !noted {
                        match runs.last_mut() {
                            Some(last) if !last.2 && last.1 == r_from => last.1 = r_to,
                            _ => runs.push((r_from, r_to, false)),
                        }
                    } else {
                        // Keep `noted` runs bounded to `PAGE` (64 KiB) for mapping locality.
                        let mut a = r_from;
                        while a < r_to {
                            let step = if let Some(last) = runs.last_mut()
                                && last.2
                                && last.1 == a
                                && last.1 - last.0 < PAGE
                            {
                                let take = (PAGE - (last.1 - last.0)).min(r_to - a);
                                last.1 += take;
                                take
                            } else {
                                let take = PAGE.min(r_to - a);
                                runs.push((a, a + take, true));
                                take
                            };
                            a += step;
                        }
                    }
                };
                // Word-level scan & atomic clear: 1 `fetch_and` per 64 × 4 KiB
                // pages (256 KiB) instead of up to 256 per-page RMWs per MiB.
                let first_partial = !from.is_multiple_of(KERNEL_PAGE);
                let last_partial = !to.is_multiple_of(KERNEL_PAGE);
                let last_page_idx = last_p - 1;
                for w in w0..=w1 {
                    let lo_bit = if w == w0 { first_p % 64 } else { 0 };
                    let hi_bit = if w == last_page_idx / 64 { last_page_idx % 64 } else { 63 };
                    let range_mask = (u64::MAX >> (63 - (hi_bit - lo_bit))) << lo_bit;
                    let mut clear_mask = range_mask;
                    if first_partial && w == w0 {
                        clear_mask &= !(1u64 << (first_p % 64));
                    }
                    if last_partial && w == last_page_idx / 64 {
                        clear_mask &= !(1u64 << (last_page_idx % 64));
                    }
                    let cur = bits[w].load(Ordering::Acquire);
                    let word_lo_addr = ((first + w * 64 + lo_bit) * KERNEL_PAGE).max(from);
                    let word_hi_addr = ((first + w * 64 + hi_bit + 1) * KERNEL_PAGE).min(to);
                    if cur & range_mask == 0 {
                        push_run(&mut runs, word_lo_addr, word_hi_addr, false);
                        continue;
                    }
                    let prev = if (cur & clear_mask) != 0 {
                        let p = bits[w].fetch_and(!clear_mask, Ordering::AcqRel);
                        if (p & clear_mask) != 0 {
                            cleared_any = true;
                        }
                        p
                    } else {
                        cur
                    };
                    let mut bit = lo_bit;
                    while bit <= hi_bit {
                        let rem = prev >> bit;
                        let is_noted = (rem & 1) != 0;
                        let run_bits = if is_noted {
                            rem.trailing_ones() as usize
                        } else {
                            rem.trailing_zeros() as usize
                        };
                        let end_bit = (bit + run_bits).min(hi_bit + 1);
                        let r_from = ((first + w * 64 + bit) * KERNEL_PAGE).max(from);
                        let r_to = ((first + w * 64 + end_bit) * KERNEL_PAGE).min(to);
                        push_run(&mut runs, r_from, r_to, is_noted);
                        bit = end_bit;
                    }
                }
            }
        }
        if !any_noted {
            if self.can_diff_guarded() {
                self.diff_copy_into(from, to, dirty_runs);
                return false;
            }
            self.copy_bytes_only(from, to);
            let (clo, chi) = (from.max(start), to.min(end));
            if clo < chi {
                match dirty_runs.last_mut() {
                    Some((_, d_end)) if *d_end == clo - start => *d_end = chi - start,
                    _ => dirty_runs.push((clo - start, chi - start)),
                }
            }
            return false;
        }
        let (mut echo_same, mut echo_diff) = (0u64, 0u64);
        let mut mapping: Option<CpuMapping<'_>> = None;
        let diff_guarded = self.can_diff_guarded();
        #[cfg(feature = "diagnostics")]
        let safe_changed = crate::safecopy::on() && crate::copystat::mode() == 0;
        #[cfg(not(feature = "diagnostics"))]
        let safe_changed = crate::safecopy::on();
        for (from, to, noted) in runs {
            if !noted {
                if diff_guarded {
                    self.diff_copy_into(from, to, dirty_runs);
                    continue;
                }
                self.copy_bytes_only(from, to);
                let (clo, chi) = (from.max(start), to.min(end));
                if clo < chi {
                    match dirty_runs.last_mut() {
                        Some((_, d_end)) if *d_end == clo - start => *d_end = chi - start,
                        _ => dirty_runs.push((clo - start, chi - start)),
                    }
                }
                continue;
            }
            let mut at = from;
            while at < to {
                let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                let len = next - at;
                let held_ptr = match &mut mapping {
                    Some(m) if m.covers(at - start, len) => m.ptr_at(at - start),
                    slot => slot.insert(self.card_data_range(at - start, to - at)).ptr_at(at - start),
                };
                let mut already_changed = false;
                if safe_changed && len == KERNEL_PAGE {
                    // SAFETY: `held_ptr` covers `KERNEL_PAGE` (a multiple of 128)
                    // bytes of our CPU-side mirror with exclusive access for this
                    // slice; `at` is title memory whose faults exit via
                    // `safecopy::failing_exit`, and `safecopy::on()` was called above.
                    let (ok, changed) = unsafe { crate::safecopy::page_diff_copy(at as *const u8, held_ptr, KERNEL_PAGE) };
                    already_changed = changed;
                    if ok {
                        if !already_changed {
                            echo_same += len as u64;
                        } else {
                            echo_diff += len as u64;
                            let (lo, hi) = (at - start, next - start);
                            match dirty_runs.last_mut() {
                                Some((_, end)) if *end == lo => *end = hi,
                                _ => dirty_runs.push((lo, hi)),
                            }
                        }
                        at = next;
                        continue;
                    }
                }
                TITLE.with_borrow_mut(|title| {
                    if title.len() < len {
                        title.resize(len, 0);
                    }
                    let buf = &mut title[..len];
                    Self::read_refresh_page(at, buf);
                    // SAFETY: inside the mapping of the copy's CPU side, which
                    // nothing else reads or writes there: no shader's range
                    // holds it, and the parts of a refresh lie apart.
                    let held = unsafe { std::slice::from_raw_parts_mut(held_ptr, len) };
                    if !already_changed && buf == held {
                        echo_same += len as u64;
                    } else {
                        echo_diff += len as u64;
                        held.copy_from_slice(buf);
                        let (lo, hi) = (at - start, next - start);
                        match dirty_runs.last_mut() {
                            Some((_, end)) if *end == lo => *end = hi,
                            _ => dirty_runs.push((lo, hi)),
                        }
                    }
                });
                at = next;
            }
        }
        if echo_same != 0 {
            ECHO[0].fetch_add(echo_same, Ordering::Relaxed);
        }
        if echo_diff != 0 {
            ECHO[1].fetch_add(echo_diff, Ordering::Relaxed);
        }
        cleared_any
    }

    /// Copies title memory `[from, to)` (inside the buffer) into the copy;
    /// `known`: the copy held it before.
    fn take(&self, from: usize, to: usize, known: bool) -> usize {
        self.take_into(from, to, known, None)
    }

    fn take_into(&self, from: usize, to: usize, known: bool, mut dirty_out: Option<&mut Vec<(usize, usize)>>) -> usize {
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let prof = crate::watch::prof_refresh();
        let Some(card) = self.card.as_ref().filter(|_| self.changes_only.load(Ordering::Relaxed)) else {
            if known && self.card.is_some() && self.landing.load(Ordering::Acquire) && land_echo() && !crate::host::upcheck::on() {
                let t = prof.then(std::time::Instant::now);
                let r = if let Some(out) = dirty_out {
                    if self.take_landed_into(from, to, out) {
                        self.maybe_clear_landing();
                    }
                    to - from
                } else {
                    self.take_landed(from, to)
                };
                if let Some(t) = t { REF_PROF[8].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed); }
                return r;
            }
            let t = prof.then(std::time::Instant::now);
            let r = if let Some(out) = dirty_out {
                let (start, end) = (self.start as usize, (self.start + self.len) as usize);
                let (lo, hi) = (from.max(start), to.min(end));
                let copied = self.copy_bytes_only(lo, hi);
                if copied > 0 {
                    out.push((lo - start, hi - start));
                }
                copied
            } else {
                self.copy(from, to)
            };
            if let Some(t) = t { REF_PROF[9].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed); }
            return r;
        };
        let mut mapping: Option<CpuMapping<'_>> = None;
        let whole = !known && card.before.get().is_none();
        let start = self.start as usize;
        let upcheck = crate::host::upcheck::on();
        // C2b: direct 1-pass cached copy for `whole && !upcheck` (eliminates
        // `TITLE_TLS` double-copy without using 256B WC streaming stores).
        if whole && !upcheck {
            let mut pos = from;
            let tc = prof.then(std::time::Instant::now);
            while pos < to {
                let off = pos - start;
                let next_chunk = (off / file_cpu::CHUNK_BYTES + 1) * file_cpu::CHUNK_BYTES;
                let step_end = (start + next_chunk).min(to);
                let step_len = step_end - pos;
                let m = self.card_data_range(off, step_len);
                crate::host::copy_mapped(m.ptr_at(off), pos as *const u8, step_len, false);
                pos = step_end;
            }
            if let Some(t) = tc {
                REF_PROF[6].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            if let Some(out) = dirty_out.as_mut() {
                out.push((from - start, to - start));
            } else {
                self.card_changed(from - start, to - start);
            }
            let n = (to - from) as u64;
            SEND[0].fetch_add(n, Ordering::Relaxed);
            SEND[2].fetch_add(n, Ordering::Relaxed);
            SEND[3].fetch_add(1, Ordering::Relaxed);
            return to - from;
        }
        thread_local! {
            static PAGE_RUNS: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
            static ALL_RUNS: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let (mut send_total, mut send_unchanged, mut send_bytes, mut send_runs) = (0u64, 0u64, 0u64, 0u64);
        let mut all_runs = ALL_RUNS.with_borrow_mut(std::mem::take);
        all_runs.clear();
        let mut page_runs = PAGE_RUNS.with_borrow_mut(std::mem::take);
        let use_safecopy = crate::safecopy::on();
        TITLE.with_borrow_mut(|title| {
            // C2b: L1d-resident 16 KiB staging tile (`16 KiB title + 16 KiB held
            // = 32 KiB`, fits in Zen 4 L1d) via VEH-safe `safecopy::copy`,
            // eliminating L3 bounce-backs of the previous 1 MiB `BULK` buffer.
            const TILE: usize = 16 << 10;
            let cap = (to - from).min(TILE);
            if title.len() < cap {
                title.resize(cap, 0);
            }
            let mut at = from;
            while at < to {
                let n = (PAGE - at % PAGE).min(TILE).min(to - at);
                let tc = prof.then(std::time::Instant::now);
                // SAFETY: `title` has capacity >= `n`; `at` is title memory
                // protected by `safecopy`'s VEH handler, falling back to
                // `copy_mapped` if any page in `[at, at + n)` is unmapped.
                let fast_ok = use_safecopy && unsafe { crate::safecopy::copy(title.as_mut_ptr(), at as *const u8, n) };
                if !fast_ok {
                    title[..n].fill(0);
                    crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
                }
                if let Some(t) = tc {
                    REF_PROF[6].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                let page_title = &title[..n];
                if !mapping.as_ref().is_some_and(|m| m.covers(at - start, n)) {
                    mapping = Some(self.card_data_range(at - start, (to - at).min(file_cpu::CHUNK_BYTES)));
                }
                // SAFETY: inside the mapping of the copy's CPU side, which
                // nothing else reads or writes there (the card copies from
                // it): no shader's range holds it, and the parts of a
                // refresh lie apart.
                let held = unsafe { std::slice::from_raw_parts_mut(mapping.as_ref().unwrap().ptr_at(at - start), n) };
                let was = upcheck.then(|| held.to_vec());
                if whole {
                    held.copy_from_slice(page_title);
                    send_bytes += n as u64;
                    send_runs += 1;
                } else {
                    let tw = prof.then(std::time::Instant::now);
                    page_runs.clear();
                    word_runs_and_update_into(at, page_title, held, 0, &mut page_runs);
                    if let Some(t) = tw { REF_PROF[7].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed); }
                    if page_runs.is_empty() {
                        send_unchanged += n as u64;
                    } else {
                        send_runs += page_runs.len() as u64;
                        let base = at - start;
                        for &(a, len) in &page_runs {
                            send_bytes += len as u64;
                            all_runs.push((base + a, base + a + len));
                        }
                    }
                }
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at - start, &was, held);
                }
                send_total += n as u64;
                at += n;
            }
        });
        if let Some(out) = dirty_out.as_mut() {
            if whole {
                out.push((from - start, to - start));
            } else if !all_runs.is_empty() {
                out.append(&mut all_runs);
            }
        } else if whole {
            self.card_changed(from - start, to - start);
        } else if !all_runs.is_empty() {
            self.card_changed_runs(all_runs.drain(..));
        }
        PAGE_RUNS.with_borrow_mut(|v| *v = page_runs);
        ALL_RUNS.with_borrow_mut(|v| *v = all_runs);
        if send_total != 0 {
            SEND[0].fetch_add(send_total, Ordering::Relaxed);
        }
        if send_unchanged != 0 {
            SEND[1].fetch_add(send_unchanged, Ordering::Relaxed);
        }
        if send_bytes != 0 {
            SEND[2].fetch_add(send_bytes, Ordering::Relaxed);
        }
        if send_runs != 0 {
            SEND[3].fetch_add(send_runs, Ordering::Relaxed);
        }
        to - from
    }

    /// Whether 4 KiB AVX2 diff-copy is enabled for guarded carded shadows
    /// (`VICTORY_GUARD_DIFF_COPY`, default on via `toggled!`).
    ///
    /// Guarded (`ww=0`) mapped-view shadows have 64 KiB `VirtualProtect` block
    /// granularity. Scanning `known` blocks via `safecopy::page_diff_copy`
    /// narrows `card.dirty` and PCIe BAR uploads down to only the 4 KiB pages
    /// that actually changed, and allows hot-alias blocks to rest without
    /// causing redundant PCIe uploads across intra-frame submissions.
    pub(crate) fn can_diff_guarded(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == GUARDED
            && !self.changes_only.load(Ordering::Relaxed)
            && self.card.is_some()
            && !crate::host::upcheck::on()
            && crate::safecopy::on()
            && !(self.write_combined()
                && self.written.load(Ordering::Acquire)
                && wc_no_back_cutoff().is_some_and(|min| self.len >= min))
            && guard_diff_copy()
    }

    /// A fallback fragment never crosses a kernel page. Splitting a failed
    /// read into 64 KiB and then 4 KiB pieces would fault on the same address
    /// twice more. Retry only across remaps, and discard any partial read.
    fn read_refresh_page(at: usize, buf: &mut [u8]) {
        debug_assert!(!buf.is_empty() && at % KERNEL_PAGE + buf.len() <= KERNEL_PAGE);
        if cfg!(feature = "diagnostics") || crate::watch::soft().is_some() {
            buf.fill(0);
            crate::host::copy_mapped(buf.as_mut_ptr(), at as *const u8, buf.len(), false);
            return;
        }
        Self::read_refresh_fragment(buf, crate::watch::changes, |dst| crate::host::read_into(at as *const u8, dst));
    }

    // A source hole reads as zeros. Never wait for the global mapping
    // transaction here: the remapper may itself need the refresh to finish.
    // One immediate retry covers a mapping in progress or just replaced.
    #[inline]
    fn read_refresh_fragment(buf: &mut [u8], mut epoch: impl FnMut() -> u64, mut read: impl FnMut(&mut [u8]) -> bool) {
        let before = epoch();
        if read(buf) {
            return;
        }
        if (before.is_multiple_of(2) && epoch() == before) || !read(buf) {
            buf.fill(0);
        }
    }

    /// Scans `[from, to)` of a previously-copied guarded carded shadow in 4 KiB
    /// pages via AVX2 `safecopy::page_diff_copy`, updating the CPU mirror and
    /// appending only actually-changed 4 KiB sub-ranges into `dirty_runs`.
    fn diff_copy_into(&self, from: usize, to: usize, dirty_runs: &mut Vec<(usize, usize)>) {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        if from >= to {
            return;
        }
        let mut mapping: Option<CpuMapping<'_>> = None;
        let mut at = from;
        while at < to {
            let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
            let len = next - at;
            let off = at - start;
            let held_ptr = match &mut mapping {
                Some(m) if m.covers(off, len) => m.ptr_at(off),
                slot => {
                    let chunk_end = (off / file_cpu::CHUNK_BYTES + 1) * file_cpu::CHUNK_BYTES;
                    let map_len = (to - at).min(chunk_end.saturating_sub(off).max(len));
                    slot.insert(self.card_data_range(off, map_len)).ptr_at(off)
                }
            };
            let mut already_changed = false;
            if len == KERNEL_PAGE {
                // SAFETY: `held_ptr` covers `KERNEL_PAGE` (4096, multiple of 128)
                // bytes of our CPU mirror with exclusive access for this slice;
                // `at` is title memory whose faults exit via `safecopy::failing_exit`.
                let (ok, changed) = unsafe { crate::safecopy::page_diff_copy(at as *const u8, held_ptr, KERNEL_PAGE) };
                already_changed = changed;
                if ok {
                    if changed {
                        let (lo, hi) = (off, next - start);
                        // Bridge one unchanged page only if this scan checked
                        // it. A prior run may lie across a pending GPU write,
                        // or even start after this page.
                        match dirty_runs.last_mut() {
                            Some((_, d_end))
                                if *d_end == lo
                                    || (*d_end > from - start
                                        && *d_end + KERNEL_PAGE == lo
                                        && (*d_end - 1) / PAGE == lo / PAGE) =>
                            {
                                *d_end = hi;
                            }
                            _ => dirty_runs.push((lo, hi)),
                        }
                    }
                    at = next;
                    continue;
                }
            }
            // Partial page or unmapped hole fallback: read safely (zeros for holes)
            // and diff against `held`.
            TITLE.with_borrow_mut(|title| {
                if title.len() < len {
                    title.resize(len, 0);
                }
                let buf = &mut title[..len];
                Self::read_refresh_page(at, buf);
                // SAFETY: `held_ptr` covers `len` bytes inside `mapping` with
                // exclusive slice ownership during this refresh.
                let held = unsafe { std::slice::from_raw_parts_mut(held_ptr, len) };
                if already_changed || buf != held {
                    held.copy_from_slice(buf);
                    let (lo, hi) = (off, next - start);
                    match dirty_runs.last_mut() {
                        Some((_, d_end)) if *d_end == lo => *d_end = hi,
                        _ => dirty_runs.push((lo, hi)),
                    }
                }
            });
            at = next;
        }
    }

    /// Copies title memory `[from, to)` into the CPU mirror without marking
    /// `card.dirty` (caller batches `card_changed_runs` once after parallel copies).
    fn copy_bytes_only(&self, from: usize, to: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        if from >= to {
            return 0;
        }
        let mut pos = from;
        while pos < to {
            let off = pos - start;
            // Align step end to a file-view chunk boundary so large copies
            // stay inside cached 4 MiB sub-windows instead of bypassing cache.
            let next_chunk = (off / file_cpu::CHUNK_BYTES + 1) * file_cpu::CHUNK_BYTES;
            let step_end = (start + next_chunk).min(to);
            let step_len = step_end - pos;
            let mapping = self.card_data_range(off, step_len);
            if self.card.is_some() && crate::host::upcheck::on() {
                for_pieces_of(off, off + step_len, |a, b| {
                    let was = self.card_held(a, b - a);
                    crate::host::copy_mapped(mapping.ptr_at(a), (start + a) as *const u8, b - a, false);
                    crate::host::upcheck::note(self.id, a, &was, &self.card_held(a, b - a));
                });
            } else if self.mapped && step_len >= 4096 {
                if in_refresh_wide() {
                    crate::host::copy_mapped_wc_nofence(mapping.ptr_at(off), pos as *const u8, step_len);
                    mark_refresh_wide_wc_dirty();
                } else {
                    crate::host::copy_mapped_wc(mapping.ptr_at(off), pos as *const u8, step_len);
                }
            } else {
                crate::host::copy_mapped(mapping.ptr_at(off), pos as *const u8, step_len, false);
            }
            pos = step_end;
        }
        to - from
    }

    /// Copies title memory `[from, to)`, cut to the buffer, into the copy.
    /// Splits large spans (`>= 256 KiB`) across `wide_each_scoped` so a single
    /// unwatched multi-MB buffer never straggles on one `FRONT wide` worker.
    fn copy(&self, from: usize, to: usize) -> usize {
        const LONG: usize = 256 << 10;
        const PART: usize = 128 << 10;
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        if from >= to {
            return 0;
        }
        let len = to - from;
        let copied = if len >= LONG && !(self.card.is_some() && crate::host::upcheck::on()) {
            let chunks = len.div_ceil(PART);
            wide_each_scoped(chunks, 1, &|lo, hi| {
                let _in_wide = enter_refresh_wide();
                for idx in lo..hi {
                    let c_from = from + idx * PART;
                    let c_to = (c_from + PART).min(to);
                    self.copy_bytes_only(c_from, c_to);
                }
            });
            len
        } else {
            self.copy_bytes_only(from, to)
        };
        if copied > 0 {
            self.card_changed(from - start, to - start);
        }
        copied
    }

    /// Whether shaders read and write this copy in the card's own memory
    /// ([`cards`]).
    pub(crate) fn carded(&self) -> bool {
        self.card.is_some()
    }

    /// Shaders store in it what is not declared: from here on only the dwords
    /// the title changes go up ([`by_address`]).
    pub(crate) fn keep_stores(&self) {
        self.changes_only.store(true, Ordering::Relaxed);
    }

    /// Whether shaders store in it by address what is not declared
    /// ([`Shadow::keep_stores`], a window by address).
    pub(crate) fn stores_kept(&self) -> bool {
        self.changes_only.load(Ordering::Relaxed)
    }

    /// Offsets `[from, to)` go up again whole, as the CPU's side has them.
    pub(crate) fn resend(&self, from: usize, to: usize) {
        self.card_changed(from, to);
    }

    /// The CPU side's bytes at offsets `[from, to)` changed: they go to the
    /// card's side before the next submission.
    fn card_changed(&self, from: usize, to: usize) {
        self.card_changed_runs(std::iter::once((from, to)));
    }

    /// [`Shadow::card_changed`] of each of `runs`.
    fn card_changed_runs(&self, runs: impl Iterator<Item = (usize, usize)>) {
        let Some(card) = &self.card else {
            return;
        };
        let mut runs = runs.filter(|r| r.0 < r.1).peekable();
        if runs.peek().is_none() {
            return;
        }
        let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
        push_dirty_runs(&mut dirty, runs);
        // (Under the lock: what takes the list sees it or finds it set.)
        if !card.touched.swap(true, Ordering::AcqRel)
            && let Some(me) = card.me.get()
        {
            TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
        }
    }

    /// Whether shaders were ever declared to write it.
    pub(crate) fn written(&self) -> bool {
        self.written.load(Ordering::Relaxed)
    }

    /// `bytes` were put into title memory at `address`, and the submission
    /// being prepared copies the same to the copy at that copy's place in its
    /// list: the reference (the CPU's side of a copy in the card's memory, the
    /// snapshot) takes them and nothing is sent. What the card makes of them
    /// is then what differs from them when the submission has run. The range
    /// is declared written by it, and its sends are taken.
    pub(crate) fn placed_copy(&self, address: usize, bytes: &[u8]) {
        let (from, to) = self.inside(address, bytes.len());
        if from >= to || self.place.is_some() {
            return;
        }
        let len = to - from;
        let _merging = self.lock_merging_write(merge_stripe_mask(from, to));
        let bytes = &bytes[self.start as usize + from - address..][..len];
        if self.card.is_some() {
            let mapping = self.card_data_range(from, bytes.len());
            // SAFETY: inside the mapping of the CPU's side, in a range no
            // refresh writes; the lock keeps the landing out.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.ptr_at(from), bytes.len()) };
        } else if let Some(snapshot) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            snapshot.write_existing(from, bytes);
        }
        if has_gpu_resident() {
            gpu_resident_invalidate_range(self.start as usize + from, self.start as usize + to);
        }
    }

    #[cfg(any(test, feature = "diagnostics"))]
    pub(crate) fn card_data(&self) -> CpuMapping<'_> {
        match self.card.as_ref().map(|card| &card.staging) {
            Some(CardCpu::File { _view: view }) => {
                if let Some((data, len)) = view.pinned_ptr() {
                    return CpuMapping { data, base: 0, len, file: None, shadow: std::marker::PhantomData };
                }
                let lease = view.lease();
                CpuMapping {
                    data: lease.data() as usize,
                    base: lease.base(),
                    len: lease.len(),
                    file: Some(lease),
                    shadow: std::marker::PhantomData,
                }
            }
            _ => CpuMapping { data: self.data as usize, base: 0, len: self.len as usize, file: None, shadow: std::marker::PhantomData },
        }
    }

    /// Maps at least `[offset, offset + len)` of the copy's CPU side, using a
    /// cached 4 MiB chunk for file-backed mirrors so large shadows never bypass
    /// the view cache. When the view is pinned (`VICTORY_SHADOW_VIEW_CACHE_MB=0`),
    /// borrows directly from `&self` with zero locking and zero refcount traffic.
    pub(crate) fn card_data_range(&self, offset: usize, len: usize) -> CpuMapping<'_> {
        match self.card.as_ref().map(|card| &card.staging) {
            Some(CardCpu::File { _view: view }) => {
                if let Some((data, mapped_len)) = view.pinned_ptr() {
                    return CpuMapping { data, base: 0, len: mapped_len, file: None, shadow: std::marker::PhantomData };
                }
                let lease = view.lease_range(offset as u64, len as u64);
                CpuMapping {
                    data: lease.data() as usize,
                    base: lease.base(),
                    len: lease.len(),
                    file: Some(lease),
                    shadow: std::marker::PhantomData,
                }
            }
            _ => CpuMapping { data: self.data as usize, base: 0, len: self.len as usize, file: None, shadow: std::marker::PhantomData },
        }
    }

    /// Diagnostics: of a copy in the card's memory, what its CPU side holds
    /// at offsets `[at, at + len)` (cut to the copy).
    pub(crate) fn card_held(&self, at: usize, len: usize) -> Vec<u8> {
        let to = (at + len).min(self.len as usize);
        if self.card.is_none() || at >= to {
            return Vec::new();
        }
        let mapping = self.card_data_range(at, to - at);
        // SAFETY: inside the mapping; the caller holds the submission lock,
        // under which it is written but for what is being landed.
        unsafe { std::slice::from_raw_parts(mapping.ptr_at(at).cast_const(), to - at) }.to_vec()
    }

    /// Diagnostics: the offsets whose bytes have not gone to the card's side
    /// yet.
    pub(crate) fn card_dirty_now(&self) -> Vec<(usize, usize)> {
        self.card.as_ref().map_or_else(Vec::new, |c| c.dirty.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Of a copy in the card's memory: the CPU's side (PC memory), the
    /// card side's bytes from before if made yet, and their size.
    pub(crate) fn card_sides(&self) -> Option<(Option<&ID3D12Resource>, Option<&ID3D12Resource>, u64)> {
        let card = self.card.as_ref()?;
        let before = card.before.get().map(|(b, _)| b);
        Some((card.staging.shared(), before, card.size))
    }

    /// Lock-free check for whether this card copy has its hash-comparison
    /// `before` buffer created.
    #[inline]
    pub(crate) fn card_has_before(&self) -> bool {
        self.card.as_ref().is_some_and(|c| c.before.get().is_some())
    }

    /// Lock-free cached GPU virtual address of this card copy's `before`
    /// hash buffer, if created.
    #[inline]
    pub(crate) fn card_before_gpu(&self) -> Option<u64> {
        self.card.as_ref()?.before.get().map(|&(_, gpu)| gpu)
    }

    /// Host D3D12 resource holding this carded shadow's "before" piece hashes, if allocated.
    pub(crate) fn card_before_buffer(&self) -> Option<&ID3D12Resource> {
        self.card.as_ref()?.before.get().map(|(buf, _)| buf)
    }

    /// Shader writes are declared for a copy in the card's memory: makes
    /// its "before" twin with `make` (bytes to buffer) if it has none.
    /// Whether one was made now: the caller fills it, whole, from the
    /// card's side before the submission's lists run. Without one (no
    /// memory) every piece of a declared range is fetched.
    pub(crate) fn card_make_before(&self, make: impl FnOnce(u64) -> Option<ID3D12Resource>) -> bool {
        let Some(card) = &self.card else {
            return false;
        };
        if card.before.get().is_some() {
            return false;
        }
        // Defensive double-check lock (the sole current caller already holds `CARD_WORK`;
        // does not add reader-side ordering beyond `OnceLock`'s acquire/release).
        let _lock = card.before_lock.lock().unwrap_or_else(|e| e.into_inner());
        if card.before.get().is_some() {
            return false;
        }
        let Some(buf) = make(card.size) else {
            return false;
        };
        // SAFETY: `buf` is a live D3D12 buffer created by `make`.
        let gpu = unsafe { buf.GetGPUVirtualAddress() };
        let set = card.before.set((buf, gpu));
        debug_assert!(set.is_ok());
        CARD_BYTES[1].fetch_add(card_hash_bytes(card.size), Ordering::Relaxed);
        true
    }

    /// The declared range `[address, end)` as the compare on the card
    /// takes it; `None` if none of it lies in the copy.
    pub(crate) fn card_span(&self, address: usize, end: usize) -> Option<CardSpan> {
        let (from, to) = self.inside(address, end.saturating_sub(address));
        (from < to).then(|| card_span_of(self.start as usize, from, to))
    }

    /// The pieces that hold offsets `[from, to)` of the copy (cut to it),
    /// as the card's hashing takes them.
    pub(crate) fn card_run(&self, from: usize, to: usize) -> CardSpan {
        let to = to.min(self.len as usize);
        card_span_of(self.start as usize, from.min(to.saturating_sub(1)), to)
    }

    /// Pieces of `ranges` as sorted disjoint runs.
    pub(crate) fn card_piece_runs(&self, ranges: &[(usize, usize)]) -> Vec<CardSpan> {
        card_piece_runs_of(self.start as usize, self.len as usize, ranges)
    }

    /// The offsets of piece `i` of `span` that lie in the span.
    pub(crate) fn card_piece(&self, span: &CardSpan, i: u32) -> (usize, usize) {
        card_piece_of(self.start as usize, self.len as usize, span, i)
    }

    /// The piece that holds offset `at`.
    pub(crate) fn card_piece_of(&self, at: usize) -> u32 {
        self.pieces(at, at + 1).start as u32
    }

    /// The offsets the compare on the card hashes of a piece: what lies of
    /// it in the card's buffer (which may be longer than the copy), widened
    /// to 16 bytes.
    pub(crate) fn card_hashed(&self, piece: u32) -> (usize, usize) {
        let size = self.card_hash_size() as usize;
        card_hashed_of(self.start as usize, size, piece as usize)
    }

    /// The bytes of the copy the card's hashes cover: the title buffer's own,
    /// rounded up to the hash's 16-byte step. The card's buffer is the title
    /// buffer rounded up to 64 KiB, of which a title buffer of 288 bytes can
    /// give nothing back but those (after fxceless c36971b2).
    /// `VICTORY_CARD_HASH_LEN=0`: the whole buffer.
    pub(crate) fn card_hash_size(&self) -> u64 {
        let size = self.card.as_ref().map_or(self.len, |c| c.size);
        self.len.next_multiple_of(16).min(size)
    }

    /// The walls trace (`crate::host::walls_trace`): a piece of `fetched`
    /// bytes of this copy came back from the card and `written` of them
    /// went into title memory. Summed per buffer and logged once a frame:
    /// which shader-written buffers the title's CPU could see fresh in
    /// that frame, and how much of each changed.
    pub(crate) fn walls_merged(&self, fetched: usize, written: usize) {
        if !crate::host::walls_trace() {
            return;
        }
        static SEEN: Mutex<(u64, BTreeMap<u64, (u64, u32, u64, u64)>)> = Mutex::new((0, BTreeMap::new()));
        let frame = crate::frame::current();
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.0 != frame {
            let buffers: Vec<String> = seen
                .1
                .iter()
                .map(|(at, v)| format!("{at:#x}+{:#x}: {} pieces, {} fetched, {} written", v.0, v.1, v.2, v.3))
                .take(32)
                .collect();
            if !buffers.is_empty() {
                tracing::info!(
                    frame = seen.0,
                    count = seen.1.len(),
                    buffers = ?buffers,
                    "walls trace: shader-written card buffers merged into title memory in this frame"
                );
            }
            seen.1.clear();
            seen.0 = frame;
        }
        let entry = seen.1.entry(self.start).or_insert((self.len, 0, 0, 0));
        entry.1 += 1;
        entry.2 += fetched as u64;
        entry.3 += written as u64;
    }

    /// After a submission, for a copy in the card's memory: `gpu` is what
    /// the card's side holds at offset `at` on, in a piece the compare
    /// found differing. The bytes shaders wrote (those that differ from the
    /// CPU's side, which is what the card's side held when they started)
    /// go into title memory, from the first to the last of them, as
    /// [`Shadow::copy_back`] puts them; the CPU's side takes the result and
    /// sends it up before the next submission. `title` is scratch memory.
    /// Returns the bytes written to title memory.
    pub(crate) fn card_merge(&self, at: usize, gpu: &[u8], title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_none() || at + gpu.len() > self.len as usize {
            return 0;
        }
        // SAFETY: inside the mapping (checked above); only the submitting
        // thread writes it.
        let mapping = self.card_data_range(at, gpu.len());
        let old = unsafe { std::slice::from_raw_parts_mut(mapping.ptr_at(at), gpu.len()) };
        let Some(first) = first_difference(gpu, old) else {
            return 0;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackDiffer, 1);
        let last = last_difference(gpu, old).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, old) = (&gpu[first..=last], &mut old[first..=last]);
        title.clear();
        title.resize(n, 0);
        let mut written = 0;
        if crate::host::read_into((start + at) as *const u8, title) {
            // The stretch as read: what the card did not change is the
            // title's, and may have been written again since.
            // As in `copy_back`: the card's byte where it is not what it
            // was before the submission, else the title's.
            let mut differs = 0u8;
            let was = title.clone();
            for ((t, g), o) in title.iter_mut().zip(gpu).zip(old.iter_mut()) {
                let wrote = if *g != *o { 0xffu8 } else { 0 };
                let merged = (*t & !wrote) | (*g & wrote);
                differs |= merged ^ *t;
                *t = merged;
                *o = merged;
            }
            if differs != 0 {
                written = put_changed(start + at, &was, title);
            }
        } else {
            // Title memory is not mapped there: the copy keeps what the
            // card wrote, as before.
            old.copy_from_slice(gpu);
        }
        // The card's side and its "before" take the result.
        self.card_changed(at, at + n);
        written
    }

    /// [`relay`], for a copy in the card's memory: `gpu` is what the
    /// card's side held at offset `at` on when a fetch sent after send
    /// `fetched_after` (`crate::host`'s order of the queue) ran, in a piece
    /// the compare found differing. The bytes that differ from the CPU's
    /// side are what shaders wrote; they go into title memory, from the
    /// first to the last of them, and into the CPU's side. Nothing is sent
    /// up afterwards (the card holds these bytes or newer ones: sending
    /// them up could undo a later flight's write), and the title's other
    /// bytes are left to the refresh.
    ///
    /// Left out: bytes of the CPU's side that hold title bytes the card
    /// had not received when the fetch ran, those still to go up and those
    /// that went up with a later send. There the card's side is the older
    /// one, and taking it for a shader's write would put it over what the
    /// title wrote. Under the CPU side's lock (the snapshot's, which such
    /// a copy has no other use for), as [`Shadow::merge_under_writes`].
    /// `title` is scratch memory. Returns the bytes written to title
    /// memory.
    pub(crate) fn card_merge_relay(&self, at: usize, gpu: &[u8], fetched_after: u64, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        let Some(card) = &self.card else {
            return 0;
        };
        if at + gpu.len() > self.len as usize {
            return 0;
        }
        let _side = self.before.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: inside the mapping (checked above). The offsets are in a
        // range declared and not done with, which no refresh writes; what
        // does write it (the title's bytes put in under shader writes)
        // holds the lock held here.
        let mapping = self.card_data_range(at, gpu.len());
        let held = unsafe { std::slice::from_raw_parts_mut(mapping.ptr_at(at), gpu.len()) };
        let Some(first) = first_difference(gpu, held) else {
            return 0;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackDiffer, 1);
        let last = last_difference(gpu, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, held) = (&gpu[first..=last], &mut held[first..=last]);
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < at + n && b > at).collect();
            sent.near(fetched_after, at, at + n, &mut skip);
            skip
        };
        title.clear();
        title.resize(n, 0);
        let mapped = crate::host::read_into((start + at) as *const u8, title);
        let was = title.clone();
        let mut changed = false;
        for (a, b) in outside(at, at + n, skip) {
            let (a, b) = (a - at, b - at);
            // Title memory that is not mapped: the CPU's side keeps what
            // the card wrote, as before; `title` is scratch then.
            changed |= merge_piece(&gpu[a..b], &mut held[a..b], &mut title[a..b]);
        }
        if !mapped || !changed {
            return 0;
        }
        put_changed(start + at, &was, title)
    }

    /// Layer 2 VEH materialization: merges `gpu` bytes (DMA'd from `self.buffer`
    /// at offset `at`) into both `self`'s CPU mirror (`card.data`) and the
    /// private writable `beside_page` alias of the physical 64 KiB block while
    /// the title's VA remains `PAGE_NOACCESS` (zero torn reads for sibling threads).
    ///
    /// # Safety
    /// `beside_block` must point to a writable 64 KiB `inplace::beside_page`
    /// mapping with `block_off + gpu.len() <= PIECE`, and the caller must hold
    /// `watch`'s per-shard `LAZY_LOCK` keeping `title_addr` `PAGE_NOACCESS`.
    pub(crate) unsafe fn lazy_merge_into_beside(
        &self,
        at: usize,
        gpu: &[u8],
        beside_block: *mut u8,
        block_off: usize,
    ) -> usize {
        if self.card.is_none() || at + gpu.len() > self.len as usize || block_off + gpu.len() > PIECE {
            return 0;
        }
        let mapping = self.card_data_range(at, gpu.len());
        // SAFETY: `mapping` covers `[at, at + gpu.len())` and `beside_block`
        // covers `[block_off, block_off + gpu.len())` under `LAZY_LOCK`.
        let held = unsafe { std::slice::from_raw_parts_mut(mapping.ptr_at(at), gpu.len()) };
        // SAFETY: `beside_block` is valid writable 64 KiB memory per contract.
        let beside = unsafe { std::slice::from_raw_parts_mut(beside_block.add(block_off), gpu.len()) };
        if merge_piece(gpu, held, beside) {
            gpu.len()
        } else {
            0
        }
    }
}

/// For tests: copies with no host buffer behind them, or backed by a caller-supplied D3D12 buffer.
#[cfg(test)]
impl Shadow {
    /// A test shadow backed by a real host D3D12 buffer (satisfies `is_backed()`).
    pub(crate) fn test_backed(buffer: ID3D12Resource, start: u64, len: u64) -> Arc<Shadow> {
        // SAFETY: live D3D12 buffer owned by the returned `Shadow`.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        Arc::new(Shadow::new(buffer, std::ptr::null_mut(), gpu, start, len))
    }

    /// A copy at `data` of title memory `[start, start + len)`, with a card
    /// side if `card`. It is never let go: there is no buffer to release.
    pub(crate) fn unbacked(start: u64, data: *mut u8, len: u64, card: bool) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none(), data, 0, start, len);
        if card {
            shadow.gpu_written_pieces = (len >= (16 << 20)).then(|| LearnedPieces::new(start, len));
            shadow.card = Some(Card {
                staging: CardCpu::Shared(none()),
                before: std::sync::OnceLock::new(),
                before_lock: Mutex::new(()),
                dirty: Mutex::default(),
                sent: Mutex::default(),
                touched: Default::default(),
                me: std::sync::OnceLock::new(),
                size: len.next_multiple_of(PIECE as u64),
                arena: Arena::No,
            });
        }
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// A `VICTORY_WC_BAR`-shaped test shadow (`mapped == true`, `window == false`,
    /// `card == None`) with no backing D3D12 resource. Never let go.
    pub(crate) fn unbacked_wc_bar(start: u64, data: *mut u8, len: u64) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none(), data, 0, start, len);
        shadow.mapped = true;
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// What shaders wrote goes into title memory ([`put_changed`]).
    pub(crate) fn put(at: usize, title: &[u8], merged: &[u8]) {
        put_changed(at, title, merged);
    }

    /// What is to go up to the card, noted as sent with `number`, as
    /// [`card_dirty`] does; notes of sends up to `merged` go.
    pub(crate) fn send_up(&self, number: u64, merged: u64) -> Vec<(usize, usize)> {
        let card = self.card.as_ref().unwrap();
        let mut dirty = card.dirty.lock().unwrap();
        let ranges = std::mem::take(&mut *dirty);
        let mut sent = card.sent.lock().unwrap();
        sent.forget(merged);
        sent.note(number, ranges.clone());
        ranges
    }

    /// What is to go up to the card, taken.
    pub(crate) fn take_dirty(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut *self.card.as_ref().unwrap().dirty.lock().unwrap())
    }
}

impl Shadow {
    /// [`Shadow::card_merge_relay`] of several pieces, each within one
    /// 64 KiB block of title memory: from and to (offsets in the copy), and
    /// where the fetched bytes are. On any thread: several may land pieces
    /// of one copy, no two the same bytes. Returns the bytes put into title
    /// memory.
    ///
    /// What is left out is as there, asked once for all of them: the notes
    /// of bytes that went up (or are to go up) behind the fetch only move
    /// from `dirty` to `sent`, with a later number, and grow only by
    /// [`Shadow::merge_under_writes`], which the lock held here keeps out.
    ///
    /// # Safety
    /// The third of each piece is the address of its bytes, which stay as
    /// they are during the call.
    pub(crate) unsafe fn land_card(&self, pieces: &[(usize, usize, usize)], fetched_after: u64, notes: &mut crate::land::Notes) -> u64 {
        let Some(card) = &self.card else {
            return 0;
        };
        let mut merge_mask = 0u64;
        for &(lo, hi, _) in pieces {
            if lo < hi && hi <= self.len as usize {
                merge_mask |= merge_stripe_mask(lo, hi);
            }
        }
        let waiting = std::time::Instant::now();
        let _merging = self.lock_merging_read(merge_mask);
        crate::land::spent(crate::land::stat::LOCK, waiting);
        let (from, to) = pieces.iter().fold((usize::MAX, 0), |(a, b), p| (a.min(p.0), b.max(p.1)));
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < to && b > from).collect();
            sent.near(fetched_after, from, to, &mut skip);
            skip
        };
        let skip = if skip.is_empty() { skip } else { joined(skip) };
        let mut parts: Vec<(usize, usize)> = Vec::new();
        let mut put = 0;
        let mut mapping: Option<CpuMapping<'_>> = None;
        for &(lo, hi, now) in pieces {
            if lo >= hi || hi > self.len as usize {
                continue;
            }
            if !mapping.as_ref().is_some_and(|m| m.covers(lo, hi - lo)) {
                mapping = Some(self.card_data_range(lo, hi - lo));
            }
            let slice: &[(usize, usize)] = if skip.is_empty() {
                &[(0, hi - lo)]
            } else {
                outside_sorted_into(lo, hi, &skip, &mut parts);
                &parts
            };
            // SAFETY: inside the mapping (checked above), in a range
            // declared and not done with, which no refresh writes; the
            // title's bytes are kept out by the lock; the caller's.
            // Where title memory is not mapped the CPU's side keeps what
            // the card wrote, as before.
            let merged =
                unsafe { crate::land::piece(self.start as usize + lo, now as *const u8, mapping.as_ref().unwrap().ptr_at(lo), slice, true, notes, self) };
            self.walls_merged(hi - lo, merged as usize);
            if merged > 0 {
                self.note_landing(lo, hi);
            }
            put += merged;
        }
        put
    }

    /// [`Shadow::relay_merge`] of a piece `[at, at + n)` (within one 64 KiB
    /// block of title memory) of a copy in the PC's memory; on any thread,
    /// as [`Shadow::land_card`]. The copy is read once and never written.
    /// Returns the bytes put into title memory.
    pub(crate) fn land_back(&self, at: usize, n: usize, notes: &mut crate::land::Notes) -> u64 {
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let waiting = std::time::Instant::now();
        let _merging = self.lock_merging_read(merge_stripe_mask(at, at + n));
        crate::land::spent(crate::land::stat::LOCK, waiting);
        // The snapshot's `Chunk64K` stays at its heap address until
        // `copy_back_done`, which comes after this.
        let Some(held) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|s| s.ptr_mut_at(at, n)) else {
            return 0;
        };
        // SAFETY: inside the copy's mapping (checked above), which only the
        // card writes there, and `held` points directly to offset `at` inside
        // this piece's title-aligned `Chunk64K` with at least `n` bytes; the
        // lock keeps out what else writes them. Title memory that is not there
        // is looked at again when the next flight that declared the range lands.
        unsafe { crate::land::piece(self.start as usize + at, self.data.add(at), held, &[(0, n)], false, notes, self) }
    }

    /// What shaders wrote in 64 KiB block `block` (of title memory) of this
    /// copy was put into title memory beside the guard, which was noted as a
    /// write with number `now`, `before` the number of the block's last write
    /// before. If the copy held title memory's bytes of the block ahead of
    /// that it holds them still, and is noted to ([`crate::land`] says why);
    /// whether it was.
    ///
    /// That it did: it took the whole block after that write, and no other
    /// came that is not noted yet. Looked at after the note, whatever comes
    /// later has a number above it: a write of the title's takes the block's
    /// bit, until an asking has noted it.
    pub(crate) fn landed(&self, block: usize, before: u64, now: u64) -> bool {
        let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
            return false;
        };
        let _lock = self.copy_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = self.copied.get(page) else {
            return false;
        };
        let cur = slot.load(Ordering::Acquire);
        let held = cur != 0 && cur >= before && crate::watch::block_published(block);
        if held {
            slot.fetch_max(now, Ordering::Release);
        }
        held
    }
}

#[cfg(test)]
#[path = "../tests/unit/shadow/land_tests.rs"]
mod land_tests;

struct Entry {
    end: u64,
    shadow: Option<Arc<Shadow>>,
}

/// Title buffers by (start address, resource), with their copy once made.
///
/// Read by every view a draw names, on all recording threads at once, and
/// written when a buffer comes, goes or gets its copy: readers share it.
static BUFFERS: std::sync::RwLock<BTreeMap<(u64, usize), Entry>> = std::sync::RwLock::new(BTreeMap::new());

fn buffers() -> std::sync::RwLockWriteGuard<'static, BTreeMap<(u64, usize), Entry>> {
    let map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
    // What threads remember of it ([`FOUND`]) is of before.
    BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
    map
}

/// How often [`BUFFERS`] was taken to be changed.
static BUFFERS_CHANGED: AtomicU64 = AtomicU64::new(1);

/// How often the address layout of [`BUFFERS`] changed (buffer registered,
/// unregistered, or `in_place_let_go` dropped a shadow). Lazy first-use shadow
/// creation for an already-registered buffer bumps [`BUFFERS_CHANGED`] for RCU
/// snapshot refresh, but never changes which buffer owns any address that
/// already resolved to a live placed-buffer [`Shadow`].
static BUFFERS_LAYOUT_CHANGED: AtomicU64 = AtomicU64::new(1);

/// How often an existing registered title buffer in [`BUFFERS`] could have been
/// invalidated or shadowed (buffer unregistered, `in_place_let_go` dropped an
/// in-place shadow, or a newly registered buffer overlapped an existing entry).
/// Disjoint streaming allocations bump [`BUFFERS_LAYOUT_CHANGED`] (so loose
/// windows revalidate) without bumping this counter, keeping live placed-buffer
/// root-SRV and shared placed-view caches hot across streaming frames.
static BUFFERS_EXIST_CHANGED: AtomicU64 = AtomicU64::new(1);

/// How often [`LOOSE`] was mutated (window inserted, moved, grown, or evicted).
static LOOSE_CHANGED: AtomicU64 = AtomicU64::new(1);

/// On x86-64 (TSO), `Weak::upgrade()` executes `lock cmpxchg`, which is already
/// a full hardware memory barrier draining the store buffer; a compiler fence
/// suffices to order the subsequent `BUFFERS_CHANGED`/`LOOSE_CHANGED` re-check
/// without emitting a redundant `mfence` on every `shadow::find` call.
#[inline]
fn fence_after_upgrade() {
    #[cfg(target_arch = "x86_64")]
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
    #[cfg(not(target_arch = "x86_64"))]
    std::sync::atomic::fence(Ordering::SeqCst);
}

#[inline]
fn load_changed(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Acquire)
}

/// Answers a thread remembers.
const FOUND_MOST: usize = 1024;

/// High bit of `Found::loose_gen` tagging a `find_any` (`holder`) answer so it
/// never aliases a strict `find` (`named`) lookup when `fine() || take_longer()`.
const ANY_BIT: u64 = 1u64 << 63;

/// An ask `(address, bytes, buffers_gen, loose_gen, shadow)`. `loose_gen == 0`
/// means the entry came from `BUFFERS` (does not need `note_loose_use`).
type Found = (u64, u64, u64, u64, std::sync::Weak<Shadow>);

/// Flat sorted RCU snapshot entry of [`BUFFERS`], ordered identically to
/// `BTreeMap<(u64, usize), Entry>`. Stores `Weak<Shadow>` so snapshots never
/// pin released or idle shadows.
#[derive(Clone)]
struct BufSnapEntry {
    start: u64,
    #[allow(dead_code)]
    res: usize,
    end: u64,
    /// Prefix maximum of `end` over `0..=self_idx`: lets `snap_buf_find_or_gap`
    /// short-circuit misses in O(1) and compute the exact globally-sound
    /// buffer-free gap `[buf_lo, buf_hi)` for [`TlsLooseSnap`]'s interval MRU.
    prefix_max_end: u64,
    shadow: Option<std::sync::Weak<Shadow>>,
}

/// Flat sorted RCU snapshot entry of [`LOOSE`], ordered identically to
/// `BTreeMap<(u64, u64), Arc<Shadow>>`. Stores `Weak<Shadow>` so snapshots
/// never inflate `Arc::strong_count` for [`let_go_idle`].
#[derive(Clone)]
struct LooseSnapEntry {
    start: u64,
    len: u64,
    shadow: std::sync::Weak<Shadow>,
}

/// Lazily published flat RCU snapshots of [`BUFFERS`] and [`LOOSE`]. Workers
/// clone the `Arc` once per generation change (`~5/frame` for `BUFFERS`,
/// `< 1/s` for `LOOSE`) instead of taking cross-CCD `SRWLOCK`s ~150k/frame.
static BUFFERS_SNAP: Mutex<Option<(u64, Arc<[BufSnapEntry]>)>> = Mutex::new(None);
static LOOSE_SNAP: Mutex<Option<(u64, Arc<[LooseSnapEntry]>)>> = Mutex::new(None);

/// Small per-thread MRU (`HOT_BUFS`) + direct-mapped 256 KiB-chunk cache
/// (`BUF_DM`) of exact validity intervals `(lo, hi, buf_end, idx)` inside
/// [`TlsBufSnap::snap`]. Any query `(address, end)` with
/// `lo <= address < hi && end <= buf_end` is guaranteed to resolve to
/// `snap[idx]` identically to `snap_buf_find`, avoiding binary search,
/// `FOUND` pollution, and cross-CCD `Arc::downgrade`/`Weak::drop` bounces on
/// hot ring-buffer heaps while cutting the miss scan before `TLS_LSNAP` from
/// 16 iterations to 4 + 1.
const HOT_BUFS: usize = 4;
const BUF_DM: usize = 256;
const HOT_EMPTY: (u64, u64, u64, usize) = (u64::MAX, 0, 0, 0);

#[inline]
fn buf_dm_slot(address: u64) -> usize {
    let chunk = address >> 18;
    ((chunk ^ (chunk >> 8)) as usize) & (BUF_DM - 1)
}

/// Direct-mapped per-thread cache of exact validity intervals inside
/// [`TlsLooseSnap::snap`] indexed by 4 MiB cell (`address >> 22`). Covers up
/// to 8 GiB of active loose mesh windows in O(1) without a linear MRU scan
/// (previously `HOT_LOOSE = 16` and `LOOSE_DM = 256` thrashed on 5+ GiB /
/// 1,300+ active streamed mesh windows, forcing `root_srv_table` and cold
/// `ListViews` lookups into dual binary searches).
const LOOSE_DM: usize = 2048;

#[inline]
fn loose_dm_slot(address: u64) -> usize {
    let cell = address >> 22;
    ((cell ^ (cell >> 11)) as usize) & (LOOSE_DM - 1)
}

#[derive(Clone, Copy)]
struct LooseHot {
    bgen: u64,
    lo: u64,
    hi: u64,
    win_end: u64,
    mode: u8,
    idx: usize,
}

const LOOSE_HOT_EMPTY: LooseHot = LooseHot {
    bgen: 0,
    lo: u64::MAX,
    hi: 0,
    win_end: 0,
    mode: 0,
    idx: 0,
};

struct TlsBufSnap {
    bgen: u64,
    snap: Arc<[BufSnapEntry]>,
    hot: [(u64, u64, u64, usize); HOT_BUFS],
    dm: Box<[(u64, u64, u64, usize); BUF_DM]>,
}

impl TlsBufSnap {
    fn refresh(slot: &mut Option<Self>, bgen: u64) -> &mut Self {
        if slot.as_ref().is_none_or(|s| s.bgen != bgen) {
            let (sg, snap) = buffers_snap(bgen);
            match slot {
                Some(s) => {
                    s.bgen = sg;
                    s.snap = snap;
                    s.hot.fill(HOT_EMPTY);
                    s.dm.fill(HOT_EMPTY);
                }
                None => {
                    *slot = Some(Self {
                        bgen: sg,
                        snap,
                        hot: [HOT_EMPTY; HOT_BUFS],
                        dm: Box::new([HOT_EMPTY; BUF_DM]),
                    });
                }
            }
        }
        slot.as_mut().expect("refreshed above")
    }
}

struct TlsLooseSnap {
    lgen: u64,
    snap: Arc<[LooseSnapEntry]>,
    cells: Box<[LooseHot; LOOSE_DM]>,
}

impl TlsLooseSnap {
    fn refresh(slot: &mut Option<Self>, lgen: u64) -> &mut Self {
        if slot.as_ref().is_none_or(|s| s.lgen != lgen) {
            let (sg, snap) = loose_snap(lgen);
            match slot {
                Some(s) => {
                    s.lgen = sg;
                    s.snap = snap;
                    s.cells.fill(LOOSE_HOT_EMPTY);
                }
                None => {
                    *slot = Some(Self {
                        lgen: sg,
                        snap,
                        cells: Box::new([LOOSE_HOT_EMPTY; LOOSE_DM]),
                    });
                }
            }
        }
        slot.as_mut().expect("refreshed above")
    }
}

thread_local! {
    /// The last answers of [`lookup`] out of [`LOOSE`], by a hash of the ask:
    /// the same loose windows and root views are asked about draw after draw
    /// across recording threads (`BUFFERS` hits stay in [`TLS_BSNAP`]).
    static FOUND: std::cell::RefCell<Vec<Found>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Thread-local handle to the latest [`BUFFERS_SNAP`] generation and its
    /// [`HOT_BUFS`] validity-interval MRU.
    static TLS_BSNAP: std::cell::RefCell<Option<TlsBufSnap>> = const { std::cell::RefCell::new(None) };
    /// Thread-local handle to the latest [`LOOSE_SNAP`] generation and its
    /// [`HOT_LOOSE`] validity-interval MRU.
    static TLS_LSNAP: std::cell::RefCell<Option<TlsLooseSnap>> = const { std::cell::RefCell::new(None) };
}

fn found_at(address: u64, len: u64) -> usize {
    let h = (address ^ len.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 54) as usize % FOUND_MOST
}

fn buffers_snap(want_bgen: u64) -> (u64, Arc<[BufSnapEntry]>) {
    let mut guard = BUFFERS_SNAP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((g, ref snap)) = *guard
        && g == want_bgen
    {
        return (g, snap.clone());
    }
    let map = buffers_read();
    let cur_gen = BUFFERS_CHANGED.load(Ordering::SeqCst);
    if let Some((g, ref snap)) = *guard
        && g == cur_gen
    {
        return (g, snap.clone());
    }
    let mut running_max = 0u64;
    let vec: Vec<BufSnapEntry> = map
        .iter()
        .map(|(&(start, res), e)| {
            running_max = running_max.max(e.end);
            BufSnapEntry {
                start,
                res,
                end: e.end,
                prefix_max_end: running_max,
                shadow: e.shadow.as_ref().map(Arc::downgrade),
            }
        })
        .collect();
    drop(map);
    let snap: Arc<[BufSnapEntry]> = vec.into();
    *guard = Some((cur_gen, snap.clone()));
    (cur_gen, snap)
}

fn loose_snap(want_lgen: u64) -> (u64, Arc<[LooseSnapEntry]>) {
    let mut guard = LOOSE_SNAP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((g, ref snap)) = *guard
        && g == want_lgen
    {
        return (g, snap.clone());
    }
    let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    let cur_gen = LOOSE_CHANGED.load(Ordering::SeqCst);
    if let Some((g, ref snap)) = *guard
        && g == cur_gen
    {
        return (g, snap.clone());
    }
    let vec: Vec<LooseSnapEntry> = map
        .iter()
        .map(|(&(start, len), s)| LooseSnapEntry {
            start,
            len,
            shadow: Arc::downgrade(s),
        })
        .collect();
    drop(map);
    let snap: Arc<[LooseSnapEntry]> = vec.into();
    *guard = Some((cur_gen, snap.clone()));
    (cur_gen, snap)
}

/// Finds the innermost covering entry in `snap` identically to
/// `BTreeMap::range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end)`.
/// - `Ok((idx, lo, hi))`: any future query `(q_addr, q_end)` with `q_end > q_addr`,
///   `lo <= q_addr < hi`, and `q_end <= snap[idx].end` resolves to the same `idx`.
/// - `Err((buf_lo, buf_hi))`: no entry in `snap` covers `[address, end)`, and no entry
///   in `snap` overlaps any query `(q_addr, q_end)` with `buf_lo <= q_addr < buf_hi`.
#[inline]
fn snap_buf_find_or_gap(
    snap: &[BufSnapEntry],
    address: u64,
    end: u64,
) -> Result<(usize, u64, u64), (u64, u64)> {
    let pos = snap.partition_point(|e| e.start <= address);
    let hi = snap.get(pos).map_or(u64::MAX, |n| n.start);
    if pos == 0 {
        return Err((0, hi));
    }
    let prefix_end = snap[pos - 1].prefix_max_end;
    if prefix_end < end {
        return Err((prefix_end, hi));
    }
    let lo_idx = pos.saturating_sub(64);
    let mut max_inner_end = 0u64;
    for i in (lo_idx..pos).rev() {
        let e = &snap[i];
        if e.end >= end {
            let last_start = snap[pos - 1].start;
            let lo = e.start.max(max_inner_end).max(last_start);
            return Ok((i, lo, hi));
        }
        if e.end > max_inner_end {
            max_inner_end = e.end;
        }
    }
    Err((prefix_end, hi))
}

#[cfg(test)]
#[inline]
fn snap_buf_find_with_bounds(snap: &[BufSnapEntry], address: u64, end: u64) -> Option<(usize, u64, u64)> {
    snap_buf_find_or_gap(snap, address, end).ok()
}

#[cfg(test)]
#[inline]
fn snap_buf_find(snap: &[BufSnapEntry], address: u64, end: u64) -> Option<&BufSnapEntry> {
    let (idx, _, _) = snap_buf_find_with_bounds(snap, address, end)?;
    Some(&snap[idx])
}

#[allow(clippy::too_many_arguments)]
fn snap_loose_find_with_bounds(
    snap: &[LooseSnapEntry],
    address: u64,
    end: u64,
    unsized_ask: bool,
    any: bool,
    win: u64,
    reach_bytes: u64,
    use_tails: bool,
    is_fine: bool,
) -> Option<(usize, u64, u64, u64)> {
    let (cell, _) = window_of(address, end, WINDOW);
    let named = named_window(address, end, unsized_ask, win, reach_bytes);
    let (key, bounds) = if unsized_ask && use_tails {
        let lo = snap.partition_point(|e| e.start < cell);
        let hi = lo + snap[lo..].partition_point(|e| e.start <= address);
        let there = snap[lo..hi].iter().map(|e| (e.start, e.len));
        let key = longest_tail(there, address, end, reach_bytes)
            .unwrap_or_else(|| tail_of(address, end, reach_bytes));
        let b = if key.0 >= cell && key.0 + key.1 == cell + WINDOW + reach_bytes && end <= cell + WINDOW {
            (key.0, cell + WINDOW, cell + WINDOW)
        } else {
            (u64::MAX, 0, 0)
        };
        (key, b)
    } else if any && is_fine && !unsized_ask {
        let lo = snap.partition_point(|e| e.start < cell);
        let hi = lo + snap[lo..].partition_point(|e| e.start <= address);
        let there = snap[lo..hi].iter().map(|e| (e.start, e.len));
        (holder(there, address, end).unwrap_or(named), (u64::MAX, 0, 0))
    } else if unsized_ask {
        (named, (cell, cell + WINDOW, named.0 + named.1))
    } else {
        let cell_g = address & !(win - 1);
        let b = if end <= cell_g + win {
            (cell_g, cell_g + win, cell_g + win)
        } else {
            (u64::MAX, 0, 0)
        };
        (named, b)
    };
    let idx = snap.binary_search_by_key(&key, |e| (e.start, e.len)).ok()?;
    Some((idx, bounds.0, bounds.1, bounds.2))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn snap_loose_find(
    snap: &[LooseSnapEntry],
    address: u64,
    end: u64,
    unsized_ask: bool,
    any: bool,
    win: u64,
    reach_bytes: u64,
    use_tails: bool,
    is_fine: bool,
) -> Option<&LooseSnapEntry> {
    let (idx, _, _, _) = snap_loose_find_with_bounds(
        snap,
        address,
        end,
        unsized_ask,
        any,
        win,
        reach_bytes,
        use_tails,
        is_fine,
    )?;
    Some(&snap[idx])
}

#[inline]
pub(crate) fn buf_layout_generation() -> u64 {
    load_changed(&BUFFERS_LAYOUT_CHANGED)
}

#[inline]
pub(crate) fn buf_exist_generation() -> u64 {
    load_changed(&BUFFERS_EXIST_CHANGED)
}

#[inline]
pub(crate) fn loose_generation() -> u64 {
    load_changed(&LOOSE_CHANGED)
}

#[inline]
pub(crate) fn all_layout_generations() -> (u64, u64, u64) {
    (buf_layout_generation(), buf_exist_generation(), loose_generation())
}

#[inline]
pub(crate) fn shadow_generations() -> (u64, u64) {
    (load_changed(&BUFFERS_CHANGED), load_changed(&LOOSE_CHANGED))
}

#[inline]
pub(crate) fn note_loose_hit(shadow: &Shadow, address: u64, end: u64) {
    if shadow.window {
        note_loose_use(shadow, address, end, false);
    }
}

#[inline]
pub(crate) fn note_loose_root_use(shadow: &Shadow, address: u64) {
    if shadow.window {
        note_loose_use(shadow, address, address.saturating_add(1), true);
    }
}

#[inline]
fn note_loose_use(shadow: &Shadow, address: u64, end: u64, unsized_ask: bool) {
    // (Read first: the lines are shared by all recording threads.)
    let now = crate::host::moment();
    let was = shadow.used.load(Ordering::Relaxed);
    if was != now {
        shadow.used.store(now, Ordering::Relaxed);
        if was >> 32 != now >> 32 {
            shadow.frames.fetch_add(1, Ordering::Relaxed);
        }
    }
    if shadow.asked[0].load(Ordering::Relaxed) > address {
        shadow.asked[0].fetch_min(address, Ordering::Relaxed);
    }
    if shadow.asked[1].load(Ordering::Relaxed) < end {
        shadow.asked[1].fetch_max(end, Ordering::Relaxed);
    }
    if unsized_ask && shadow.unsized_asks.load(Ordering::Relaxed) == 0 {
        shadow.unsized_asks.store(1, Ordering::Relaxed);
    }
}

/// What this thread remembers of an ask, if nothing changed since, or via the
/// lock-free flat RCU snapshots of `BUFFERS` and `LOOSE`.
///
/// Hot `BUFFERS` hits resolve directly from [`TLS_BSNAP`]'s [`HOT_BUFS`]
/// validity-interval MRU without touching `LOOSE_CHANGED`, `FOUND`, or
/// `remember()` (avoiding cross-CCD `Arc::downgrade`/`Weak::drop` bounces on
/// shared ring-buffer heaps). `FOUND` caches `LOOSE` hits before falling back
/// to binary searching `TLS_BSNAP` and `TLS_LSNAP`.
/// Valid lookup interval `(lo, hi, backing_end, (bgen, lgen))` under which any
/// sized (`len > 1`) lookup with the same `any` mode and
/// `lo <= addr < hi && addr + len <= backing_end` resolves to the exact same
/// [`Shadow`] as long as [`shadow_generations`] matches.
pub(crate) type ShadowValidSpan = (u64, u64, u64, (u64, u64));

fn found_lockfree(address: u64, len: u64, end: u64, any: bool) -> Option<Arc<Shadow>> {
    found_lockfree_with_span(address, len, end, any).map(|(s, _)| s)
}

fn found_lockfree_with_span(
    address: u64,
    len: u64,
    end: u64,
    any: bool,
) -> Option<(Arc<Shadow>, Option<ShadowValidSpan>)> {
    enum BufRes {
        Hit(u64, Arc<Shadow>, u64, u64, u64),
        Unmade,
        Miss(u64),
    }
    let bgen = load_changed(&BUFFERS_CHANGED);
    let lgen_for_span = load_changed(&LOOSE_CHANGED);
    // 1. O(1) hot-interval + direct-mapped check inside `TLS_BSNAP` (covers
    //    dynamic ring buffers even when every draw passes a unique offset).
    let hot_res = TLS_BSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let s = TlsBufSnap::refresh(&mut slot, bgen);
        for i in 0..HOT_BUFS {
            let (lo, hi, buf_end, idx) = s.hot[i];
            if address >= lo && address < hi && end <= buf_end {
                if i != 0 {
                    s.hot[..=i].rotate_right(1);
                }
                return match s.snap[idx].shadow.as_ref().and_then(std::sync::Weak::upgrade) {
                    Some(shadow) => BufRes::Hit(s.bgen, shadow, lo, hi, buf_end),
                    None => BufRes::Unmade,
                };
            }
        }
        let (lo, hi, buf_end, idx) = s.dm[buf_dm_slot(address)];
        if address >= lo && address < hi && end <= buf_end {
            s.hot.rotate_right(1);
            s.hot[0] = (lo, hi, buf_end, idx);
            return match s.snap[idx].shadow.as_ref().and_then(std::sync::Weak::upgrade) {
                Some(shadow) => BufRes::Hit(s.bgen, shadow, lo, hi, buf_end),
                None => BufRes::Unmade,
            };
        }
        BufRes::Miss(s.bgen)
    });
    let snap_bgen = match hot_res {
        BufRes::Hit(sg, shadow, lo, hi, buf_end) => {
            // Whoever takes the map to let a copy go finds it held now, or had
            // counted before: then it is not handed out.
            fence_after_upgrade();
            if load_changed(&BUFFERS_CHANGED) == sg {
                let span = (len > 1).then_some((lo, hi, buf_end, (sg, lgen_for_span)));
                return Some((shadow, span));
            }
            return None;
        }
        BufRes::Unmade => return None,
        BufRes::Miss(sg) => sg,
    };

    // 1.5. O(1) direct-mapped 4 MiB cell lookup inside `TLS_LSNAP` (covers
    //      mesh vertex streams and placed buffers across ~1 GiB of loose
    //      windows without linear scanning or binary searching `BUFFERS`/`LOOSE`).
    let lgen = load_changed(&LOOSE_CHANGED);
    let unsized_ask = len <= 1;
    let want_any_loose = any && fine() && !unsized_ask;
    let loose_mode = u8::from(unsized_ask) | (u8::from(want_any_loose) << 1);
    let hot_loose = TLS_LSNAP.with(|cell| {
        let slot = cell.borrow();
        let s = slot.as_ref().filter(|s| s.lgen == lgen)?;
        let h = s.cells[loose_dm_slot(address)];
        if h.bgen == snap_bgen
            && h.mode == loose_mode
            && address >= h.lo
            && address < h.hi
            && end <= h.win_end
        {
            s.snap[h.idx]
                .shadow
                .upgrade()
                .map(|sh| (sh, h.lo, h.hi, h.win_end))
        } else {
            None
        }
    });
    if let Some((shadow, lo, hi, win_end)) = hot_loose {
        fence_after_upgrade();
        if load_changed(&BUFFERS_CHANGED) == snap_bgen
            && load_changed(&LOOSE_CHANGED) == lgen
        {
            note_loose_use(&shadow, address, end, unsized_ask);
            let span = (len > 1).then_some((lo, hi, win_end, (snap_bgen, lgen)));
            return Some((shadow, span));
        }
        return None;
    }

    // 2. Per-thread `FOUND` cache for non-interval-cached `LOOSE` lookups.
    let lg_want = if want_any_loose { lgen | ANY_BIT } else { lgen };
    let hit = FOUND.with(|f| {
        let f = f.borrow();
        let (a, n, bg, lg, shadow) = f.get(found_at(address, len))?;
        if *a == address && *n == len && *bg == snap_bgen && *lg == lg_want {
            shadow.upgrade()
        } else {
            None
        }
    });
    if let Some(shadow) = hit {
        fence_after_upgrade();
        if load_changed(&BUFFERS_CHANGED) == snap_bgen
            && load_changed(&LOOSE_CHANGED) == lgen
        {
            note_loose_use(&shadow, address, end, unsized_ask);
            return Some((shadow, None));
        }
    }

    // 3. Binary search flat RCU snapshot of `BUFFERS` and record either its
    //    exact validity interval in `hot` or the buffer-free gap `[buf_lo, buf_hi)`.
    enum BufSearch {
        Hit(u64, Arc<Shadow>, Option<(u64, u64, u64)>),
        Unmade,
        Gap(u64, u64, u64),
    }
    let bres = TLS_BSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(s) = slot.as_mut() else {
            return BufSearch::Gap(snap_bgen, u64::MAX, 0);
        };
        match snap_buf_find_or_gap(&s.snap, address, end) {
            Ok((idx, lo, hi)) => {
                let buf_end = s.snap[idx].end;
                let valid = if lo < hi && lo < buf_end {
                    let entry = (lo, hi, buf_end, idx);
                    s.hot.rotate_right(1);
                    s.hot[0] = entry;
                    s.dm[buf_dm_slot(address)] = entry;
                    Some((lo, hi, buf_end))
                } else {
                    None
                };
                match s.snap[idx].shadow.as_ref().and_then(std::sync::Weak::upgrade) {
                    Some(shadow) => BufSearch::Hit(s.bgen, shadow, valid),
                    None => BufSearch::Unmade,
                }
            }
            Err((buf_lo, buf_hi)) => BufSearch::Gap(s.bgen, buf_lo, buf_hi),
        }
    });
    let (snap_bgen, buf_lo, buf_hi) = match bres {
        BufSearch::Hit(sg, shadow, valid) => {
            fence_after_upgrade();
            if load_changed(&BUFFERS_CHANGED) == sg {
                let span = if len > 1 {
                    valid.map(|(lo, hi, buf_end)| (lo, hi, buf_end, (sg, lgen)))
                } else {
                    None
                };
                return Some((shadow, span));
            }
            return None;
        }
        BufSearch::Unmade => return None,
        BufSearch::Gap(sg, blo, bhi) => (sg, blo, bhi),
    };
    // 4. Check lock-free flat RCU snapshot of `LOOSE` and populate `TLS_LSNAP::cells`.
    let lres = TLS_LSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let cur_lgen = load_changed(&LOOSE_CHANGED);
        let s = TlsLooseSnap::refresh(&mut slot, cur_lgen);
        let (idx, l_lo, l_hi, win_end) = snap_loose_find_with_bounds(
            &s.snap,
            address,
            end,
            unsized_ask,
            any,
            window(),
            reach(),
            tails(),
            fine(),
        )?;
        let lo = l_lo.max(buf_lo);
        let hi = l_hi.min(buf_hi);
        let cached_hot = lo < hi && address >= lo && address < hi && end <= win_end;
        if cached_hot {
            s.cells[loose_dm_slot(address)] = LooseHot {
                bgen: snap_bgen,
                lo,
                hi,
                win_end,
                mode: loose_mode,
                idx,
            };
        }
        s.snap[idx]
            .shadow
            .upgrade()
            .map(|sh| (s.lgen, sh, cached_hot.then_some((lo, hi, win_end))))
    });
    if let Some((snap_lgen, shadow, valid)) = lres {
        fence_after_upgrade();
        if load_changed(&BUFFERS_CHANGED) == snap_bgen
            && load_changed(&LOOSE_CHANGED) == snap_lgen
        {
            note_loose_use(&shadow, address, end, unsized_ask);
            if valid.is_none() {
                let lg_store = if want_any_loose { snap_lgen | ANY_BIT } else { snap_lgen };
                remember(address, len, snap_bgen, lg_store, &shadow);
            }
            let span = if len > 1 {
                valid.map(|(lo, hi, win_end)| (lo, hi, win_end, (snap_bgen, snap_lgen)))
            } else {
                None
            };
            return Some((shadow, span));
        }
    }
    None
}

/// Remembers an answer given while `(bgen, lgen)` were the counts (`lgen == 0`
/// for a `BUFFERS` entry).
fn remember(address: u64, len: u64, bgen: u64, lgen: u64, shadow: &Arc<Shadow>) {
    FOUND.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            f.resize_with(FOUND_MOST, || (0, 0, 0, 0, std::sync::Weak::new()));
        }
        f[found_at(address, len)] = (address, len, bgen, lgen, Arc::downgrade(shadow));
    });
}

fn buffers_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<(u64, usize), Entry>> {
    BUFFERS.read().unwrap_or_else(|e| e.into_inner())
}

/// A title buffer exists at `start` (`len` bytes).
pub(crate) fn register(resource: usize, start: u64, len: u64) {
    let mut map = buffers();
    let end = start.saturating_add(len);
    let overlaps = len > 0
        && (map.range((start, 0)..(end, 0)).next().is_some()
            || map
                .range(..=(start, usize::MAX))
                .rev()
                .take(64)
                .any(|(_, e)| e.end > start));
    BUFFERS_LAYOUT_CHANGED.fetch_add(1, Ordering::SeqCst);
    if overlaps {
        BUFFERS_EXIST_CHANGED.fetch_add(1, Ordering::SeqCst);
    }
    map.insert(
        (start, resource),
        Entry {
            end: start + len,
            shadow: None,
        },
    );
}

/// The title released it; lists that still hold its copy keep it alive.
pub(crate) fn unregister(resource: usize, start: u64) {
    let mut map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
    if map.remove(&(start, resource)).is_some() {
        BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
        BUFFERS_LAYOUT_CHANGED.fetch_add(1, Ordering::SeqCst);
        BUFFERS_EXIST_CHANGED.fetch_add(1, Ordering::SeqCst);
    }
}

/// The title buffer holding `address`, as (start, length), without making
/// its copy (which buffer a dropped program's root view names, and what a dispatch's root views touch for `VICTORY_BARRIER_STATS`).
pub(crate) fn extent(address: u64) -> Option<(u64, u64)> {
    buffers_read()
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end > address)
        .map(|(k, e)| (k.0, e.end - k.0))
}

/// Title memory `[at, at + len)` is about to show something else or be
/// given up: what is in place there (`crate::inplace`) is taken out of the
/// tables, so that the next ask makes a copy or opens the memory anew, and
/// goes when no list and no slot holds it any more. Returns how many.
pub(crate) fn in_place_let_go(at: u64, len: u64) -> u64 {
    let end = at.saturating_add(len);
    let mut gone: Vec<Arc<Shadow>> = Vec::new();
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(u64, u64)> = map
            .range((at.saturating_sub(WINDOW + reach()), 0)..(end, 0))
            .filter(|(key, shadow)| shadow.place.is_some() && key.0 + key.1 > at)
            .map(|(key, _)| *key)
            .collect();
        if !keys.is_empty() {
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
        }
        gone.extend(keys.into_iter().filter_map(|key| map.remove(&key)));
    }
    {
        // As `lookup` finds a buffer: among the 256 that start below.
        let mut map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
        let mut bumped = false;
        for (_, entry) in map.range_mut(..(end, 0)).rev().take(256) {
            if entry.end > at && entry.shadow.as_ref().is_some_and(|s| s.place.is_some()) {
                if !bumped {
                    BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
                    BUFFERS_LAYOUT_CHANGED.fetch_add(1, Ordering::SeqCst);
                    BUFFERS_EXIST_CHANGED.fetch_add(1, Ordering::SeqCst);
                    bumped = true;
                }
                gone.extend(entry.shadow.take());
            }
        }
    }
    let n = gone.len() as u64;
    for shadow in gone {
        crate::host::retire(shadow);
    }
    n
}

/// For the in-place census (`crate::inplace`): the title buffers (start,
/// bytes, false) and the windows outside buffers that have a copy (start,
/// bytes, true).
pub(crate) fn spans() -> Vec<(u64, u64, bool)> {
    let mut spans: Vec<(u64, u64, bool)> = buffers_read().iter().map(|(key, entry)| (key.0, entry.end - key.0, false)).collect();
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    spans.extend(loose.keys().map(|&(start, len)| (start, len, true)));
    spans
}

/// The copy of the innermost title buffer holding `[address, address +
/// len)`, made on first use. A `len` of 0 or 1 is an ask without a length
/// (a root view: the caller reads on to the copy's end).
pub(crate) fn find(address: u64, len: u64) -> Option<Arc<Shadow>> {
    lookup(address, len, false)
}

/// As [`find`], additionally returning the exact validity span `(lo, hi, end, (bgen, lgen))`
/// when resolved through the lock-free RCU snapshots so per-thread caches (such as
/// `ListViews`) can reuse a locally pooled strong `Arc<Shadow>` with zero `Weak::upgrade`,
/// `SeqCst` fence, or cross-core refcount traffic while `(bgen, lgen)` stay unchanged.
pub(crate) fn find_with_span(address: u64, len: u64) -> Option<(Arc<Shadow>, Option<ShadowValidSpan>)> {
    if len > 1
        && let Some(end) = address.checked_add(len)
        && let Some(hit) = found_lockfree_with_span(address, len, end, false)
    {
        return Some(hit);
    }
    lookup(address, len, false).map(|s| (s, None))
}

/// As [`find`], for an ask that is done with the copy when its list has
/// run (a draw's vertex and index buffers, indirect arguments): outside
/// buffer objects it takes a window that is there already and holds the
/// range ([`holder`]), and makes one of its own only if none does.
///
/// [`find`] names a window by the ask alone, which a descriptor slot needs
/// (the slot shows the window its view found when it was made, and the
/// pass that brings it up to date must find the same one). A draw needs no
/// such thing: it binds the copy it found and brings that copy up to date.
/// Named by the ask alone, every draw's range was a window of its own
/// wherever the windows are cut finer than 4 MiB: draws that bind
/// different ranges of the same memory then each copied their range, and
/// windows nothing asked for again for ten seconds were let go and made
/// (and copied) anew. Run 71, on a 256 KiB grid: 350 MB copied per frame
/// against 120 MB, 7,087 write-watch askings against 2,600, and 5,263
/// windows (4.5 GB) let go in two minutes against 393 in a whole run.
///
/// With whole windows (the default) there is one window to a cell and
/// this is exactly `find`. With `VICTORY_WINDOW_TAKE=1` the cell's own
/// window is taken when it is there; when it is not, a window that begins
/// in the cell and holds the range (made for an ask over more than one
/// cell) is taken over making the cell's own ([`TAKEN`]).
pub(crate) fn find_any(address: u64, len: u64) -> Option<Arc<Shadow>> {
    if !fine() {
        return find(address, len);
    }
    lookup(address, len, true)
}

/// As [`find_any`], additionally returning the exact validity span
/// `(lo, hi, end, (bgen, lgen))` when resolved through the lock-free RCU
/// snapshots so per-list caches (such as `draw::State::indirect_args_cache`)
/// can borrow a strong `&Arc<Shadow>` with zero `Weak::upgrade`, `SeqCst`
/// fence, or cross-core refcount traffic while `(bgen, lgen)` stay unchanged.
pub(crate) fn find_any_with_span(
    address: u64,
    len: u64,
) -> Option<(Arc<Shadow>, Option<ShadowValidSpan>)> {
    let any = fine();
    if len > 1
        && let Some(end) = address.checked_add(len)
        && let Some(hit) = found_lockfree_with_span(address, len, end, any)
    {
        return Some(hit);
    }
    lookup(address, len, any).map(|s| (s, None))
}

/// The copy [`find`] gives for a range inside a title buffer, if it was made.
pub(crate) fn peek(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let end = address.checked_add(len.max(1))?;
    buffers_read().range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end).and_then(|(_, e)| e.shadow.clone())
}

/// All live host copies (title buffer shadows and loose windows) whose title
/// address range overlaps `[address, address + len)`.
#[allow(dead_code)]
pub(crate) fn peek_overlapping(address: u64, len: u64) -> Vec<Arc<Shadow>> {
    peek_overlapping_capped(address, len, usize::MAX).unwrap_or_default()
}

/// Lock-free RCU variant of [`peek_overlapping`] backed by [`TLS_BSNAP`] and
/// [`TLS_LSNAP`], stopping early and returning `None` when more than `limit`
/// live copies overlap `[address, address + len)` (e.g. a barrier covering a
/// large placed heap where a stage/access-scoped global enhanced barrier is
/// cheaper on both CPU and GPU than hundreds of per-buffer barriers).
pub(crate) fn peek_overlapping_capped(address: u64, len: u64, limit: usize) -> Option<Vec<Arc<Shadow>>> {
    let end = address.checked_add(len.max(1))?;
    let mut out = Vec::new();
    let bgen = load_changed(&BUFFERS_CHANGED);
    let b_ok = TLS_BSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let s = TlsBufSnap::refresh(&mut slot, bgen);
        let pos = s.snap.partition_point(|e| e.start < address);
        for e in &s.snap[pos..] {
            if e.start >= end {
                break;
            }
            if let Some(shadow) = e.shadow.as_ref().and_then(std::sync::Weak::upgrade) {
                if out.len() >= limit {
                    return false;
                }
                out.push(shadow);
            }
        }
        for e in s.snap[..pos].iter().rev().take(64) {
            if e.end > address
                && let Some(shadow) = e.shadow.as_ref().and_then(std::sync::Weak::upgrade)
            {
                if out.len() >= limit {
                    return false;
                }
                out.push(shadow);
            }
        }
        true
    });
    if !b_ok {
        return None;
    }
    let lgen = LOOSE_CHANGED.load(Ordering::SeqCst);
    let l_ok = TLS_LSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let s = TlsLooseSnap::refresh(&mut slot, lgen);
        let snap = &s.snap;
        let pos = snap.partition_point(|e| e.start < address);
        for e in &snap[pos..] {
            if e.start >= end {
                break;
            }
            if let Some(shadow) = e.shadow.upgrade() {
                if out.len() >= limit {
                    return false;
                }
                out.push(shadow);
            }
        }
        for e in snap[..pos].iter().rev().take(32) {
            if e.start.saturating_add(e.len) > address
                && let Some(shadow) = e.shadow.upgrade()
            {
                if out.len() >= limit {
                    return false;
                }
                out.push(shadow);
            }
        }
        true
    });
    l_ok.then_some(out)
}

/// Visits up to `limit` live shadows whose title address span overlaps
/// `[address, address + len)` without allocating a `Vec<Arc<Shadow>>`.
/// Returns `None` if `address + len` overflows or more than `limit` shadows
/// overlap (signalling the caller to fall back to a scoped global barrier).
pub(crate) fn for_each_overlapping_capped(
    address: u64,
    len: u64,
    limit: usize,
    mut f: impl FnMut(&Shadow),
) -> Option<usize> {
    let end = address.checked_add(len.max(1))?;
    let mut count = 0usize;
    let bgen = load_changed(&BUFFERS_CHANGED);
    let b_ok = TLS_BSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let s = TlsBufSnap::refresh(&mut slot, bgen);
        let pos = s.snap.partition_point(|e| e.start < address);
        for e in &s.snap[pos..] {
            if e.start >= end {
                break;
            }
            if let Some(shadow) = e.shadow.as_ref().and_then(std::sync::Weak::upgrade) {
                if count >= limit {
                    return false;
                }
                count += 1;
                f(&shadow);
            }
        }
        for e in s.snap[..pos].iter().rev().take(64) {
            if e.end > address
                && let Some(shadow) = e.shadow.as_ref().and_then(std::sync::Weak::upgrade)
            {
                if count >= limit {
                    return false;
                }
                count += 1;
                f(&shadow);
            }
        }
        true
    });
    if !b_ok {
        return None;
    }
    let lgen = LOOSE_CHANGED.load(Ordering::SeqCst);
    let l_ok = TLS_LSNAP.with(|cell| {
        let mut slot = cell.borrow_mut();
        let s = TlsLooseSnap::refresh(&mut slot, lgen);
        let snap = &s.snap;
        let pos = snap.partition_point(|e| e.start < address);
        for e in &snap[pos..] {
            if e.start >= end {
                break;
            }
            if let Some(shadow) = e.shadow.upgrade() {
                if count >= limit {
                    return false;
                }
                count += 1;
                f(&shadow);
            }
        }
        for e in snap[..pos].iter().rev().take(32) {
            if e.start.saturating_add(e.len) > address
                && let Some(shadow) = e.shadow.upgrade()
            {
                if count >= limit {
                    return false;
                }
                count += 1;
                f(&shadow);
            }
        }
        true
    });
    l_ok.then_some(count)
}

/// Per-key single-flight gate so [`lookup`] and [`loose_cached`] never hold
/// `BUFFERS.write()` or `LOOSE.write()` across `ID3D12Device::CreateCommittedResource`
/// / `Map` / `Commit` calls, eliminating 60-100 thread-ms/f reader convoys on
/// `victory-list` barrier and draw workers while still deduplicating concurrent
/// allocations of the same key.
struct InFlightGate {
    state: Mutex<Option<Option<Arc<Shadow>>>>,
    done: std::sync::Condvar,
}

enum InFlightClaim<K: Eq + std::hash::Hash + Copy + 'static> {
    Owner(InFlightGuard<K>),
    Wait(Arc<InFlightGate>),
}

struct InFlightGuard<K: Eq + std::hash::Hash + Copy + 'static> {
    map: &'static Mutex<std::collections::HashMap<K, Arc<InFlightGate>>>,
    key: K,
    gate: Arc<InFlightGate>,
    published: bool,
}

impl<K: Eq + std::hash::Hash + Copy + 'static> InFlightGuard<K> {
    fn finish(mut self, result: Option<Arc<Shadow>>) -> Option<Arc<Shadow>> {
        self.published = true;
        {
            let mut st = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            *st = Some(result.clone());
        }
        self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        self.gate.done.notify_all();
        result
    }
}

impl<K: Eq + std::hash::Hash + Copy + 'static> Drop for InFlightGuard<K> {
    fn drop(&mut self) {
        if !self.published {
            {
                let mut st = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
                *st = Some(None);
            }
            self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
            self.gate.done.notify_all();
        }
    }
}

fn claim_in_flight<K: Eq + std::hash::Hash + Copy + 'static>(
    map: &'static Mutex<std::collections::HashMap<K, Arc<InFlightGate>>>,
    key: K,
) -> InFlightClaim<K> {
    let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = g.get(&key) {
        return InFlightClaim::Wait(existing.clone());
    }
    let gate = Arc::new(InFlightGate {
        state: Mutex::new(None),
        done: std::sync::Condvar::new(),
    });
    g.insert(key, gate.clone());
    InFlightClaim::Owner(InFlightGuard {
        map,
        key,
        gate,
        published: false,
    })
}

fn wait_in_flight(gate: &InFlightGate) -> Option<Arc<Shadow>> {
    let mut st = gate.state.lock().unwrap_or_else(|e| e.into_inner());
    while st.is_none() {
        st = gate.done.wait(st).unwrap_or_else(|e| e.into_inner());
    }
    st.as_ref().and_then(Clone::clone)
}

fn build_buffer_shadow(start: u64, len: u64) -> Option<Arc<Shadow>> {
    // Rounded up so that views ending in the buffer's last 256 bytes fit.
    // Shaders write some buffers (unordered access), so not upload memory.
    let size = len.next_multiple_of(1 << 16);
    // In place, if asked for and the memory can be opened
    // (`crate::inplace::place_for`): the buffer is the title's own
    // memory. Not the big ones `cards` puts in the card's memory: those
    // are read too often to stay in the PC's.
    let big = cards() && size >= card_limits().0;
    // Renderer port 1 (`crate::port`, `VICTORY_PORT_CONSTANTS=1`): the
    // title's 32-bit graphics heap in place, big or not.
    if let Some(placed) = crate::port::place_for(start, len, false) {
        return Some(Arc::new(Shadow::placed(placed, start, len, false)));
    }
    if !big && let Some(placed) = crate::inplace::place_for(start, len, false) {
        return Some(Arc::new(Shadow::placed(placed, start, len, false)));
    }
    // Write-combined memory with `VICTORY_WC_BAR`: one buffer in the card's
    // memory that the CPU maps, no CPU's side, nothing sent, and what
    // shaders write stays there ([`wc_bar`]).
    if wc_bar(len)
        && is_write_combined(start, len)
        && let Some((buffer, data)) = wc_mapped_for(size)
    {
        crate::host::name(&buffer, || {
            format!("title buffer {start:#x}+{len:#x} mapped on the card")
        });
        tracing::info!(
            start = format_args!("{start:#x}"),
            len,
            "a write-combined buffer's host copy is in card memory the CPU maps"
        );
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(buffer, data, gpu, start, len);
        shadow.mapped = true;
        return Some(Arc::new(shadow));
    }
    let (buffer, data, cpu) = buffer_sides(size, card_for, &CARD_BYTES[0])?;
    let card = cpu.map(|staging| {
        crate::host::name(&buffer, || format!("title buffer {start:#x}+{len:#x} on the card"));
        if let Some(cpu) = staging.shared() {
            crate::host::name(cpu, || format!("title buffer {start:#x}+{len:#x}"));
        }
        tracing::info!(start = format_args!("{start:#x}"), len, "a buffer's host copy is in the card's memory");
        Card {
            staging,
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::new(()),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size,
            arena: Arena::No,
        }
    });
    if card.is_none() {
        crate::host::name(&buffer, || format!("title buffer {start:#x}+{len:#x}"));
    }
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    if len >= 16 << 20 {
        tracing::info!(
            start = format_args!("{start:#x}"),
            len,
            "large buffer copied to the host"
        );
    } else {
        tracing::debug!(
            start = format_args!("{start:#x}"),
            len,
            "buffer copied to the host"
        );
    }
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.card = card;
    let shadow = Arc::new(shadow);
    if shadow.card.is_some() {
        carded(&shadow);
    }
    Some(shadow)
}

fn lookup(address: u64, len: u64, any: bool) -> Option<Arc<Shadow>> {
    static IN_FLIGHT_BUF: std::sync::LazyLock<Mutex<std::collections::HashMap<(u64, usize), Arc<InFlightGate>>>> =
        std::sync::LazyLock::new(Mutex::default);
    let end = address.checked_add(len.max(1))?;
    if let Some(shadow) = found_lockfree(address, len, end, any) {
        return Some(shadow);
    }
    let pending_key: ((u64, usize), u64) = {
        let map = buffers_read();
        match map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end) {
            // The copy is made already (nearly always).
            Some((_, Entry { shadow: Some(shadow), .. })) => {
                return Some(shadow.clone());
            }
            Some((&key, entry)) => (key, entry.end),
            None => {
                let loose_bgen = BUFFERS_CHANGED.load(Ordering::SeqCst);
                drop(map);
                return loose_cached(address, len, end, len <= 1, any, loose_bgen);
            }
        }
    };
    let (key, entry_end) = pending_key;
    let guard = match claim_in_flight(&IN_FLIGHT_BUF, key) {
        InFlightClaim::Wait(gate) => return wait_in_flight(&gate),
        InFlightClaim::Owner(guard) => guard,
    };
    // Re-check under read lock in case another creator just published `key`.
    {
        let map = buffers_read();
        match map.get(&key) {
            Some(Entry { shadow: Some(shadow), .. }) => return guard.finish(Some(shadow.clone())),
            None => return guard.finish(None),
            Some(_) => {}
        }
    }
    // Allocate the host buffer outside `BUFFERS.write()` so concurrent barrier
    // and draw readers never stall behind `CreateCommittedResource`.
    let created = build_buffer_shadow(key.0, entry_end - key.0);
    let Some(created) = created else {
        return guard.finish(None);
    };
    let (result, surplus) = {
        let mut map = buffers();
        match map.get_mut(&key) {
            Some(entry) if entry.shadow.is_none() => {
                entry.shadow = Some(created.clone());
                (Some(created), None)
            }
            Some(entry) => (entry.shadow.clone(), Some(created)),
            None => (None, Some(created)),
        }
    };
    drop(surplus);
    guard.finish(result)
}

/// Titles also use memory outside any buffer object as GPU memory (
/// the title's interface vertices, from its own allocator). Such memory
/// gets copies of the aligned windows it touches.
/// A window nothing names any more is let go ([`let_go_idle`]).
/// shortcut: a window is 4 MiB however little of it is read (the memory
/// line says how much was ever asked for, and how much was ever copied);
/// [`window`] cuts the windows of asks that give a length on a finer grid.
const WINDOW: u64 = 4 << 20;

/// The grid the windows of asks with a length are cut on, in bytes: 4 MiB
/// unless `VICTORY_WINDOW_KB` names a smaller power of two (64 at least).
/// A window is the PC's memory, all of it, however little of it is read:
/// 803 windows held 3.3 GB in run 60's gameplay, and all that was ever
/// asked for in them lay within 1.6 GB. On a grid of 1 MiB or 256 KiB a
/// window ends nearer to what is read. An ask without a length keeps the
/// 4 MiB grid whatever is set: a root view reads from its address to its
/// window's end ([`reach`] past the cell), and mesh streams bound that way reach megabytes.
/// shortcut: the default stays 4 MiB until a run with the memory line's
/// window counts has shown what the finer grids give; the same memory
/// asked for with different ranges then lies in more than one window.
fn window() -> u64 {
    static GRID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| {
        let kb = std::env::var("VICTORY_WINDOW_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .or_else(|| (!cfg!(test) && wc_bar_env().is_some_and(|v| v != "0")).then_some(1024));
        grid(kb)
    })
}

/// The window grid in bytes for a setting in KiB: a power of two from
/// 64 KiB to 4 MiB, 4 MiB for anything else.
fn grid(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb.is_power_of_two() && (64..=4096).contains(&kb) => kb << 10,
        _ => WINDOW,
    }
}

/// What an ask without a length can read past the end of its 4 MiB cell,
/// in bytes: 2 MiB unless `VICTORY_WINDOW_REACH_KB` says otherwise (a
/// multiple of 64, 4096 at the most; 0: nothing, as before).
/// A root view has no length: the console reads from its address as far as
/// the program goes. The title binds each mesh's vertex block that way, and
/// the block's streams lie megabytes apart (positions, then normals, texture
/// coordinates, part numbers). A window that ended with the cell cut off
/// every block that began near the cell's end: what lay past it read zeros,
/// so a vehicle's body came out with triangles drawn to its origin and no
/// normals or texture coordinates. (One captured frame: 3,613 such views, 4
/// with a stream that began past its window; a van's block of 1.1 MB began
/// 128 KiB below the line.)
/// shortcut: a block longer than this that begins nearer than its length to
/// the line is still cut off; the longest stream offset seen is 2.4 MB. The
/// whole next cell would hold them all and makes every such window 8 MiB.
fn reach() -> u64 {
    static REACH: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *REACH.get_or_init(|| {
        let kb = std::env::var("VICTORY_WINDOW_REACH_KB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        reach_of(kb)
    })
}

/// The reach in bytes for a setting in KiB: a multiple of 64 KiB up to
/// 4 MiB, 2 MiB for anything else.
fn reach_of(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb % 64 == 0 && kb <= 4096 => kb << 10,
        _ => 2 << 20,
    }
}

/// The window (start, bytes) of an ask without a length at `address`: its
/// 4 MiB cell and `reach` bytes of the next ([`reach`]).
fn unsized_window(address: u64, reach: u64) -> (u64, u64) {
    (address & !(WINDOW - 1), WINDOW + reach)
}

/// The window an ask names. An ask without a length names its cell's long
/// window ([`unsized_window`]); so does an ask with a length whose window on
/// `grid` is that very cell, so that a cell's memory is held once whoever
/// asks (two windows of one cell are two copies of its memory). Other asks
/// with a length (cut finer than a cell, or over more than one) name the
/// window they did.
fn named_window(address: u64, end: u64, unsized_ask: bool, grid: u64, reach: u64) -> (u64, u64) {
    let long = unsized_window(address, reach);
    if unsized_ask {
        return long;
    }
    let sized = window_of(address, end, grid);
    if sized == (long.0, WINDOW) { long } else { sized }
}

/// The window (start, bytes) of title memory for an ask of `[address,
/// end)` on a grid of `grid` bytes.
fn window_of(address: u64, end: u64, grid: u64) -> (u64, u64) {
    let start = address & !(grid - 1);
    (start, end.next_multiple_of(grid) - start)
}

/// Whether the window of an ask without a length begins at the ask instead
/// of at the 4 MiB line below it. Such an ask (a root view) reads from its
/// address to the end of its 4 MiB cell and [`reach`] on; what lies below the lowest
/// address ever asked for in the cell is memory the host zeroed and nothing
/// reads (513 of run 65's 782 windows were asked for that way, 2,052 MB;
/// of all windows' 3,236 MB, 1,988 MB were ever copied). With this on, the
/// window is the cell's tail from the ask's step on ([`TAIL_STEP`]); an ask
/// lower in the cell later makes a longer tail, which every ask from then
/// on takes, and the shorter one goes when nothing holds it any more.
/// shortcut: off unless `VICTORY_WINDOW_TAILS=1`. A longer tail is another
/// host buffer than the shorter one: what was bound to the shorter stays
/// right only because every list brings up to date the copy it bound
/// (`draw.rs` keeps a root view's copy with its slot). It pays only
/// together with `VICTORY_WINDOW_KB` below 4096: on the 4 MiB grid an ask
/// with a length in the same cell makes the whole cell's window, and the
/// tail is that.
fn tails() -> bool {
    crate::prod_default!("VICTORY_WINDOW_TAILS")
}

/// Tails begin on multiples of this. A longer tail is a new host buffer,
/// filled from title memory from its first byte to its last: begun on the
/// 64 KiB page of each ask, a cell whose asks came from the top down made
/// up to 63 of them, one after the other (part of run 71's copies). On
/// this step it is 15 at most, and a tail holds up to 192 KiB it did not
/// need.
const TAIL_STEP: u64 = 256 << 10;

/// The window (start, bytes) a tail ask at `address` makes: from the ask's
/// step ([`TAIL_STEP`]) to the end of its 4 MiB cell and `reach` bytes on
/// ([`reach`]).
fn tail_of(address: u64, end: u64, reach: u64) -> (u64, u64) {
    let (cell, len) = window_of(address, end, WINDOW);
    let start = address & !(TAIL_STEP - 1);
    (start, cell + len + reach - start)
}

/// Of `windows` (start, bytes), the one an ask of `[address, end)` that
/// may take any window takes ([`find_any`]): the longest that holds the
/// whole range.
fn holder(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    windows
        .filter(|&(start, bytes)| start <= address && start + bytes >= end)
        .max_by_key(|&(start, bytes)| (bytes, std::cmp::Reverse(start)))
}

/// Whether windows may be smaller than their 4 MiB cell (a finer grid, or
/// tails): only then is there more than one window to choose from.
fn fine() -> bool {
    tails() || window() < WINDOW
}

/// For the memory line: the bytes of title memory the windows alive lie
/// over (each byte once), beside the windows' own bytes in
/// [`memory`]: the difference is memory that is in more than one window,
/// which is copied once for each.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_cover() -> u64 {
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    cover(loose.keys().copied())
}

/// The bytes `windows` (start, bytes; in order of start) lie over, each
/// byte once.
#[cfg_attr(not(any(test, feature = "diagnostics")), allow(dead_code))]
fn cover(windows: impl Iterator<Item = (u64, u64)>) -> u64 {
    let (mut covered, mut reached) = (0, 0);
    for (start, bytes) in windows {
        let end = start + bytes;
        if end > reached {
            covered += end - start.max(reached);
            reached = end;
        }
    }
    covered
}

/// Of `windows` (start, bytes; in order), the longest tail a tail ask at
/// `address` can take: the first that begins in the ask's cell at or below
/// the ask's page and ends where the cell ends.
fn longest_tail(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64, reach: u64) -> Option<(u64, u64)> {
    let (cell, len) = window_of(address, end, WINDOW);
    let step = address & !(TAIL_STEP - 1);
    windows
        .filter(|&(start, bytes)| start >= cell && start <= step && start + bytes == cell + len + reach)
        .min()
}

/// Whether `[address, address + len)` lies in one title buffer.
pub(crate) fn in_buffer(address: u64, len: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(len)?;
    let map = buffers_read();
    let found = map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end);
    found.map(|(k, e)| (k.0, e.end - k.0))
}

/// Whether a title buffer of at most `most` bytes lies in `[address, address
/// + len)`, all of it or in part.
pub(crate) fn small_buffer_in(address: u64, len: u64, most: u64) -> bool {
    let map = buffers_read();
    map.range((address.saturating_sub(most), 0)..(address + len, 0))
        .any(|(key, entry)| entry.end > address && entry.end - key.0 <= most)
}

/// A copy of the memory `[start, start + len)` (an arena of
/// [`crate::memory`]'s, its directory, title memory around a small buffer)
/// for the programs that find memory by address, on the card: the structures
/// rays are traced through, read with every step of every ray.
///
/// What shaders write there by address is not brought back, so the copy is
/// the only place that has it. The CPU's side holds the bytes as they were
/// last taken, and only dwords that changed since go up.
pub(crate) fn by_address(start: u64, len: u64) -> Option<Arc<Shadow>> {
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    // At most `arena_card_most` on the card's own memory, and while the card has room for it
    // ([`crate::resource::card_copy_fits`]); past that the side shaders see is in the PC's memory.
    let room = host.video_memory().is_none_or(|[budget, used, ..]| crate::resource::card_copy_fits(budget, used, len));
    let (staging, data) = CardCpu::allocate(len)?;
    let on_card = if room && take_under(&ARENA_CARD_BYTES, len, arena_card_most()) {
        let made = host.uav_buffer(len);
        if made.is_none() {
            ARENA_CARD_BYTES.fetch_sub(len, Ordering::Relaxed);
        }
        made
    } else {
        None
    };
    let (buffer, arena) = match on_card {
        Some(buffer) => (buffer, Arena::OnCard),
        None => {
            let buffer = host.shared_buffer(len)?.0;
            ARENA_SPILLED_BYTES.fetch_add(len, Ordering::Relaxed);
            (buffer, Arena::Spilled)
        }
    };
    if let Some(cpu) = staging.shared() { crate::host::name(cpu, || format!("title memory {start:#x}+{len:#x} by address, the CPU's side")); }
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} by address"));
    // (Counted down in [`ARENA_CARD_BYTES`] when it goes.)
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.changes_only.store(true, Ordering::Relaxed);
    shadow.gpu_written_pieces = (shadow.len >= (16 << 20)).then(|| LearnedPieces::new(shadow.start, shadow.len));
    shadow.card = Some(Card {
        staging,
        before: std::sync::OnceLock::new(),
        before_lock: Mutex::new(()),
        dirty: Mutex::default(),
        sent: Mutex::default(),
        touched: Default::default(),
        me: std::sync::OnceLock::new(),
        size: len,
        arena,
    });
    let shadow = Arc::new(shadow);
    carded(&shadow);
    Some(shadow)
}

/// Copies of title memory outside buffers, by (start, length).
static LOOSE: std::sync::RwLock<BTreeMap<(u64, u64), Arc<Shadow>>> = std::sync::RwLock::new(BTreeMap::new());

fn loose_cached(
    address: u64,
    ask_len: u64,
    end: u64,
    unsized_ask: bool,
    any: bool,
    bgen: u64,
) -> Option<Arc<Shadow>> {
    static IN_FLIGHT_LOOSE: std::sync::LazyLock<Mutex<std::collections::HashMap<(u64, u64), Arc<InFlightGate>>>> =
        std::sync::LazyLock::new(Mutex::default);
    let (cell, _) = window_of(address, end, WINDOW);
    let named = named_window(address, end, unsized_ask, window(), reach());
    // Under the lock, with the handing out: see `let_go_idle`.
    let note = |shadow: &Shadow| note_loose_use(shadow, address, end, unsized_ask);
    let want_any_loose = any && fine() && !unsized_ask;
    let pick_key = |map: &BTreeMap<(u64, u64), Arc<Shadow>>| -> (u64, u64) {
        if unsized_ask && tails() {
            let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
            longest_tail(there, address, end, reach()).unwrap_or_else(|| tail_of(address, end, reach()))
        } else if want_any_loose {
            // The windows that begin in the ask's cell at or below the ask (one
            // that begins in a cell below and reaches this far is passed over:
            // the ask then makes its own).
            let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
            holder(there, address, end).unwrap_or(named)
        } else {
            named
        }
    };
    // The window is there already (nearly always): readers share the lock.
    let (start, len) = {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        let key = pick_key(&map);
        if let Some(shadow) = map.get(&key) {
            note(shadow);
            if bgen != 0 {
                let lgen = LOOSE_CHANGED.load(Ordering::SeqCst);
                let lg = if want_any_loose { lgen | ANY_BIT } else { lgen };
                remember(address, ask_len, bgen, lg, shadow);
            }
            return Some(shadow.clone());
        }
        key
    };
    let guard = match claim_in_flight(&IN_FLIGHT_LOOSE, (start, len)) {
        InFlightClaim::Wait(gate) => {
            let shadow = wait_in_flight(&gate)?;
            note(&shadow);
            return Some(shadow);
        }
        InFlightClaim::Owner(guard) => guard,
    };
    // Re-check under read lock before allocating in case another thread created
    // an exact or covering window right before we claimed `(start, len)`.
    {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        let key = pick_key(&map);
        if let Some(shadow) = map.get(&key) {
            note(shadow);
            if bgen != 0 {
                let lgen = LOOSE_CHANGED.load(Ordering::SeqCst);
                let lg = if want_any_loose { lgen | ANY_BIT } else { lgen };
                remember(address, ask_len, bgen, lg, shadow);
            }
            return guard.finish(Some(shadow.clone()));
        }
    }
    // Allocate the loose window outside `LOOSE.write()` so concurrent barrier
    // and draw readers never stall behind `CreateCommittedResource`.
    let Some(created) = made_window(start, len) else {
        return guard.finish(None);
    };
    let (result, surplus, superseded) = {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let key = pick_key(&map);
        if let Some(existing) = map.get(&key) {
            note(existing);
            (existing.clone(), Some(created), Vec::new())
        } else {
            note(&created);
            LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
            map.insert((start, len), created.clone());
            // When `VICTORY_WINDOW_TAILS` is active, a longer tail `[start, start+len)`
            // supersedes any strictly shorter tail `[s2, start+len)` (`s2 > start`).
            // Evict idle superseded tails immediately under the same write lock (after
            // bumping `LOOSE_CHANGED`) so they do not pin BAR/shared heaps for 15-60s.
            let mut dropped_tails = Vec::new();
            if tails() && len > 0 {
                let end = start.saturating_add(len);
                let candidates = superseded_tail_keys(
                    map.range((start.saturating_add(1), 0)..(end, 0)).map(|(&k, _)| k),
                    start,
                    len,
                );
                for old_key in candidates {
                    let Some(old) = map.get(&old_key) else { continue };
                    let can_evict_now = crate::host::long_ago(old.used.load(Ordering::Relaxed), 0, 4)
                        && !old.written.load(Ordering::Relaxed)
                        && Arc::strong_count(old) == 1
                        && crate::host::references(&old.buffer) == 1
                        && !old.card.as_ref().is_some_and(|c| {
                            c.staging.shared().is_some_and(|b| crate::host::references(b) != 1)
                        });
                    if can_evict_now {
                        if let Some(old) = map.remove(&old_key) {
                            dropped_tails.push(old);
                        }
                    } else {
                        old.superseded.store(true, Ordering::Relaxed);
                    }
                }
            }
            (created, None, dropped_tails)
        }
    };
    drop(surplus);
    if !superseded.is_empty() {
        recycle_loose_windows(superseded, false);
    }
    guard.finish(Some(result))
}

/// A new copy of the window `[start, start + len)` of title memory outside
/// buffers (not yet in [`LOOSE`]).
fn made_window(start: u64, len: u64) -> Option<Arc<Shadow>> {
    // In place, if asked for and the window's memory can be opened: the
    // window is the title's own memory, with nothing to copy.
    if let Some(placed) = crate::port::place_for(start, len, true).or_else(|| crate::inplace::place_for(start, len, true)) {
        return Some(Arc::new(Shadow::placed(placed, start, len, true)));
    }
    // One buffer in the card's memory, filled by the CPU through the bus.
    if let Some((buffer, data, bar_slot)) = window_mapped_for(start, len) {
        crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} mapped on the card"));
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(buffer, data, gpu, start, len);
        shadow.window = true;
        shadow.mapped = true;
        shadow.bar_slot = bar_slot;
        return Some(Arc::new(shadow));
    }
    // With room for windows on the card (`window_card_most`): shaders get a
    // buffer there, and the CPU's side beside it. With `card_late`, later.
    let card_side: fn(u64) -> Option<ID3D12Resource> =
        |len| if card_late() > 0 { None } else { window_card_for(len) };
    let (buffer, data, cpu) = buffer_sides(len, card_side, &WINDOW_CARD_BYTES)?;
    let card = cpu.map(|staging| {
        crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} on the card"));
        if let Some(cpu) = staging.shared() {
            crate::host::name(cpu, || format!("title memory {start:#x}+{len:#x}"));
        }
        Card {
            staging,
            before: std::sync::OnceLock::new(),
            before_lock: Mutex::new(()),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size: len,
            arena: Arena::No,
        }
    });
    if card.is_none() { crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x}")); }
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::debug!(
        start = format_args!("{start:#x}"),
        len,
        "loose memory copied to the host"
    );
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.card = card;
    let shadow = Arc::new(shadow);
    if shadow.card.is_some() {
        carded(&shadow);
    }
    Some(shadow)
}

#[cfg(test)]
#[path = "../tests/unit/shadow/write_combined_tests.rs"]
mod write_combined_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/gpu_readonly_tests.rs"]
mod gpu_readonly_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/window_tests.rs"]
mod window_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/exact_tests.rs"]
mod exact_tests;

/// For device-removed reports: the copy of title memory whose host range
/// starts closest below host GPU address `va`, and where `va` is in it.
pub(crate) fn near(va: u64) -> String {
    let mut all: Vec<(u64, u64, u64)> = buffers_read()
        .values()
        .filter_map(|e| e.shadow.as_deref().map(|s| (s.gpu, s.start, s.len)))
        .collect();
    all.extend(
        LOOSE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.gpu, s.start, s.len)),
    );
    let below = all.iter().filter(|c| c.0 <= va).max();
    let above = all.iter().filter(|c| c.0 > va).min();
    let mut text = match below {
        Some(&(gpu, start, len)) => format!(
            "; the nearest title memory copy below it: {start:#x}+{len:#x} at host {gpu:#x}, offset {:#x}",
            va - gpu
        ),
        None => "; no title memory copy below it".into(),
    };
    if let Some(&(gpu, start, len)) = above {
        text.push_str(&format!(
            "; the nearest above: {start:#x}+{len:#x} at host {gpu:#x} ({} copies in all)",
            all.len()
        ));
    }
    text
}

#[cfg(test)]
impl DirtyRuns {
    pub(crate) fn ranged_gaps_len(&self) -> usize {
        self.ranged_gaps.len()
    }

    pub(crate) fn stamp_len(&self) -> usize {
        self.stamp.len()
    }
}

#[cfg(test)]
#[path = "../tests/unit/shadow/wide_chunk_tests.rs"]
mod wide_chunk_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/arena_card_tests.rs"]
mod arena_card_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/rcu_snap_tests.rs"]
mod rcu_snap_tests;

#[cfg(test)]
#[path = "../tests/unit/shadow/file_backing_tests.rs"]
mod file_backing_tests;
