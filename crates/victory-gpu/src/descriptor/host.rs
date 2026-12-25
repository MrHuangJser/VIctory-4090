//! Host descriptor heaps behind the title's shader-visible heaps (decision
//! 0007, step 3). Translated shaders index the heaps directly at the
//! title's descriptor positions, so each host heap keeps the title heap's
//! order: slot `i` is made from what the title wrote at slot `i`, when it
//! writes it (view creation and descriptor copies) and again when a draw
//! reads it through a table and finds the slot changed.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::slots::DynamicSlots;
use super::{VIEW_TAG, View, view_at};
use crate::host::host;

mod list_views;
mod spans;
mod texture_queue;
mod translate;

pub(crate) use list_views::{
    CachedCbvHandle, LIST_COLD_KIND, Listed, ListedOutcome, PB_COLD_PROF, TableBatchContext,
    flush_thread_table_batch, invalidate_list_texture_views, is_buffer_srv_view,
    with_listed_entries,
};
#[cfg(not(test))]
pub(crate) use list_views::{defer_table_batch_active, set_defer_table_batch};
#[allow(unused_imports)]
pub(crate) use list_views::invalidate_list_views;
use list_views::*;
pub(crate) use spans::{PAGE_WRITES, STALE, Spans, page_written, remapped, remapped_ranges};
#[cfg(feature = "diagnostics")]
pub(crate) use spans::GONE_NEUTRAL;
use spans::*;
pub(crate) use texture_queue::{
    Checked, HOST_TEXTURES_LEFT_OUT, QueueBatch, QueueFlusher, QueueMarks, SERVED, TABLED_WRITES,
    TextureQueue, TextureRecheck, Told, due_index, queue_host_textures, seen_since, tabled_reread,
};
use texture_queue::*;
pub(crate) use translate::{
    Copied, KEPT_VIEWS, TWINS, buffer_copy, buffer_range, placed_texture, placed_view_address,
    uav_desc, view_address,
};
#[cfg(feature = "diagnostics")]
pub(crate) use translate::pop_causes;
#[cfg(test)]
pub(crate) use translate::move_raw;
use translate::*;

/// The stride words occupy the start of the upload buffer. The aligned tail
/// is bound as its own root SRV when a shader reads guest view addresses.
pub(crate) const VIEW_ADDRESSES_OFFSET: u64 = victory_shader::emit::SLOT_STRIDES_COUNT as u64 * 4;

/// A set of a heap's slots, a bit for each: no lock (a pass that went through
/// a set of 70,000 under its lock kept everyone who writes slots waiting for
/// 5 ms of a frame, timeline thin-6).
struct Slots(Vec<std::sync::atomic::AtomicU64>);

impl Slots {
    fn new(count: usize) -> Self {
        let mut bits = Vec::new();
        bits.resize_with(count.div_ceil(64), Default::default);
        Slots(bits)
    }

    fn put(&self, slot: u32) {
        if let Some(bits) = self.0.get(slot as usize / 64) {
            bits.fetch_or(1 << (slot % 64), std::sync::atomic::Ordering::AcqRel);
        }
    }

    fn contains(&self, slot: u32) -> bool {
        self.0.get(slot as usize / 64).is_some_and(|bits| {
            bits.load(Ordering::Acquire) & (1 << (slot % 64)) != 0
        })
    }

    /// Whether it was there.
    fn remove(&self, slot: u32) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let bit = 1 << (slot % 64);
        self.0.get(slot as usize / 64).is_some_and(|bits| {
            bits.load(Acquire) & bit != 0 && bits.fetch_and(!bit, AcqRel) & bit != 0
        })
    }

    fn of(n: usize, mut bits: u64, out: &mut Vec<u32>, which: &impl Fn(u32) -> bool) {
        while bits != 0 {
            let slot = n as u32 * 64 + bits.trailing_zeros();
            bits &= bits - 1;
            if which(slot) {
                out.push(slot);
            }
        }
    }

    /// Those selected by the word mask and predicate, in slot order.
    fn selected(&self, mask: u64, which: impl Fn(u32) -> bool) -> Vec<u32> {
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            Self::of(n, bits.load(std::sync::atomic::Ordering::Acquire) & mask, &mut out, &which);
        }
        out
    }

    fn partition(&self, part: u32, parts: u32) -> Vec<u32> {
        if parts.is_power_of_two() && parts <= 64 && part < parts {
            // The same positions belong to this partition in every 64-slot word.
            let mask = (part..64).step_by(parts as usize).fold(0, |bits, i| bits | (1u64 << i));
            return self.selected(mask, |_| true);
        }
        self.selected(u64::MAX, |slot| slot % parts == part)
    }

    fn all(&self, which: impl Fn(u32) -> bool) -> Vec<u32> {
        self.selected(u64::MAX, which)
    }

    /// All of them, and none is left.
    fn take(&self) -> Vec<u32> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            if bits.load(Acquire) != 0 {
                Self::of(n, bits.swap(0, AcqRel), &mut out, &|_| true);
            }
        }
        out
    }
}

/// The record each slot of a heap was last made from, and a lock for every
/// few hundredth of the slots: whoever makes a slot holds its lock, and no
/// other.
///
/// One lock for the heap was what everything of a frame waited for once the
/// lists were translated by threads of ours: half of what those did, two
/// thirds of the heaps' records and half of the pass over the buffer views
/// (profile thin-2).
struct Made {
    keys: Vec<std::sync::atomic::AtomicU64>,
    locks: [Mutex<()>; Self::LOCKS],
}

impl Made {
    const LOCKS: usize = 512;

    fn new(count: usize) -> Self {
        let mut keys = Vec::new();
        keys.resize_with(count, Default::default);
        Made { keys, locks: [const { Mutex::new(()) }; Self::LOCKS] }
    }

    /// The lock slot `index` is made under. Neighbours have different ones.
    fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
        self.locks[index as usize % Self::LOCKS].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`Made::lock`] if no other thread holds it now; `None` if one does.
    fn try_lock(&self, index: u32) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.locks[index as usize % Self::LOCKS].try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    fn get(&self, index: u32) -> Option<u64> {
        Some(self.keys.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Under the slot's lock.
    fn set(&self, index: u32, key: u64) {
        if let Some(k) = self.keys.get(index as usize) {
            k.store(key, std::sync::atomic::Ordering::Release);
        }
    }
}

type PinMap = std::collections::HashMap<
    usize,
    ID3D12Resource,
    std::hash::BuildHasherDefault<crate::host::AddressHash>,
>;

type FastSet<K> = std::collections::HashSet<
    K,
    std::hash::BuildHasherDefault<crate::host::AddressHash>,
>;

thread_local! {
    /// Lock-free per-thread deduplication filter for [`DynamicPinRing`]:
    /// `(host_heap_id, frame, last_raw, pinned_raw_ptrs)`. Avoids mutex
    /// acquisition, HashSet probing on repeated pointers across calls, and
    /// COM `AddRef`/`Release` cacheline bouncing on 99.5%+ of dynamic slot writes.
    static DYNAMIC_PIN_TLS: std::cell::RefCell<(u64, u64, usize, FastSet<usize>)> =
        std::cell::RefCell::new((0, u64::MAX, 0, FastSet::default()));
}

/// 4-frame deduplicated COM-resource pin ring for dynamic descriptor slots.
/// Dynamic slots rotate across 90k+ allocations/frame while referencing the
/// same ~500 distinct buffers/textures: pinning each unique `ID3D12Resource`
/// once per `(host_heap, frame)` (with a lock-free thread-local fast filter)
/// keeps every referenced resource alive for >= 3 full frames + `bury_lag`
/// without 180k/frame `kept[idx]` mutex locks or cross-CCD `AddRef`/`Release`
/// cacheline bouncing on shared COM refcounts.
struct DynamicPinRing {
    frame: u64,
    buckets: [PinMap; 4],
}

impl DynamicPinRing {
    fn new() -> Self {
        Self {
            frame: 0,
            buckets: std::array::from_fn(|_| PinMap::default()),
        }
    }

    fn pin(&mut self, frame: u64, raw: usize, resource: &ID3D12Resource, retired: &mut Vec<ID3D12Resource>) {
        if frame > self.frame {
            let delta = frame - self.frame;
            if delta >= 4 {
                for b in &mut self.buckets {
                    retired.extend(b.drain().map(|(_, r)| r));
                }
            } else {
                for f in (self.frame + 1)..=frame {
                    let slot = (f as usize) & 3;
                    retired.extend(self.buckets[slot].drain().map(|(_, r)| r));
                }
            }
            self.frame = frame;
        }
        let bucket = &mut self.buckets[(frame as usize) & 3];
        bucket.entry(raw).or_insert_with(|| resource.clone());
    }

    fn contains_any(&self, raws: &std::collections::HashSet<usize>, out: &mut Vec<usize>) {
        for b in &self.buckets {
            for &raw in b.keys() {
                if raws.contains(&raw) {
                    out.push(raw);
                }
            }
        }
    }
}

/// Whether cross-list persistent shared dynamic slots are used for read-only
/// one-view root SRV tables (`VICTORY_SHARED_ROOT_SRV`, default on).
#[inline]
pub(crate) fn shared_root_srv_enabled() -> bool {
    crate::toggled!("VICTORY_SHARED_ROOT_SRV")
}

const SHARED_ROOT_SHARDS: usize = 16;
const SHARED_ROOT_MAX_SLOTS: usize = 65_536;
const SHARED_ROOT_IDLE_FRAMES: u64 = 64;

struct SharedRootSlot {
    slot: u32,
    is_window: bool,
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    bgen: std::sync::atomic::AtomicU64,
    lgen: std::sync::atomic::AtomicU64,
    last_used_frame: std::sync::atomic::AtomicU64,
}

struct RootSrvQuarantine {
    /// Evicted entries waiting 2 frames so every in-flight recording thread
    /// that observed the slot has submitted its command list before we sample
    /// `host::submissions().0`.
    draining: std::collections::VecDeque<(u64, u32, std::sync::Arc<crate::shadow::Shadow>)>,
    /// Evicted entries waiting for GPU submission `retired_sub` to complete
    /// before releasing the dynamic slot and dropping `Arc<Shadow>`.
    gpu_wait: std::collections::VecDeque<(u64, u32, std::sync::Arc<crate::shadow::Shadow>)>,
}

/// Cross-list, cross-frame shared dynamic descriptor cache for read-only
/// bounded root SRVs (`State::root_srv_table`). Eliminates per-list
/// `shadow::find`, dynamic slot churn, and `CopyDescriptors` across the ~210
/// command lists recorded per frame while keeping GPU lifetimes airtight via
/// a two-stage frame+fence quarantine.
struct SharedRootSrvs {
    shards: [std::sync::RwLock<FastMap<u64, std::sync::Arc<SharedRootSlot>>>; SHARED_ROOT_SHARDS],
    evict_gen: std::sync::atomic::AtomicU64,
    count: std::sync::atomic::AtomicUsize,
    last_prune_frame: std::sync::atomic::AtomicU64,
    quarantine: Mutex<RootSrvQuarantine>,
}

impl SharedRootSrvs {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| std::sync::RwLock::new(FastMap::default())),
            evict_gen: std::sync::atomic::AtomicU64::new(1),
            count: std::sync::atomic::AtomicUsize::new(0),
            last_prune_frame: std::sync::atomic::AtomicU64::new(0),
            quarantine: Mutex::new(RootSrvQuarantine {
                draining: std::collections::VecDeque::new(),
                gpu_wait: std::collections::VecDeque::new(),
            }),
        }
    }

    #[inline]
    fn shard_of(key: u64) -> usize {
        let h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((h >> 60) as usize) & (SHARED_ROOT_SHARDS - 1)
    }
}

const TLS_SHARED_ROOT_L1_LEN: usize = 1024;

#[inline]
fn tls_shared_root_l1_idx(key: u64) -> usize {
    ((key.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 54) as usize
}

struct TlsSharedRootSrvs {
    heap_id: u64,
    evict_gen: u64,
    map: FastMap<u64, u32>,
    entries: Vec<std::sync::Arc<SharedRootSlot>>,
    l1: [(u64, u32); TLS_SHARED_ROOT_L1_LEN],
}

impl TlsSharedRootSrvs {
    #[inline]
    fn clear(&mut self) {
        self.map.clear();
        self.entries.clear();
        self.l1 = [(0, u32::MAX); TLS_SHARED_ROOT_L1_LEN];
    }

    #[inline]
    fn get(&mut self, key: u64) -> Option<&std::sync::Arc<SharedRootSlot>> {
        let li = tls_shared_root_l1_idx(key);
        let (k, idx) = self.l1[li];
        let idx = if idx != u32::MAX && k == key {
            idx
        } else {
            let &found = self.map.get(&key)?;
            self.l1[li] = (key, found);
            found
        };
        self.entries.get(idx as usize)
    }

    #[inline]
    fn insert(&mut self, key: u64, slot: std::sync::Arc<SharedRootSlot>) {
        if let Some(&idx) = self.map.get(&key) {
            self.entries[idx as usize] = slot;
            self.l1[tls_shared_root_l1_idx(key)] = (key, idx);
            return;
        }
        let idx = self.entries.len() as u32;
        self.entries.push(slot);
        self.map.insert(key, idx);
        self.l1[tls_shared_root_l1_idx(key)] = (key, idx);
    }
}

thread_local! {
    /// Lock-free per-thread mirror of [`SharedRootSrvs`], invalidated in O(1)
    /// when `HostHeap::shared_root_srvs.evict_gen` bumps.
    static TLS_SHARED_ROOT_SRVS: std::cell::RefCell<TlsSharedRootSrvs> =
        std::cell::RefCell::new(TlsSharedRootSrvs {
            heap_id: 0,
            evict_gen: 0,
            map: FastMap::default(),
            entries: Vec::new(),
            l1: [(0, u32::MAX); TLS_SHARED_ROOT_L1_LEN],
        });
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) struct HostHeap {
    /// Identity of this host heap instance, checked by [`release`] so a stale
    /// list resetting after a title heap was replaced at the same address does
    /// not free slots belonging to the new heap.
    id: u64,
    pub(crate) buffer_sweep: Mutex<crate::draw::BufferSweep>,
    pub(crate) buffer_frame: std::sync::atomic::AtomicU64,
    pub(crate) heap: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    /// Slots mirroring the title's; view heaps have `dynamic` more.
    count: u32,
    /// Dynamic slots past `count`: [`DYNAMIC`] in view heaps, none in
    /// sampler heaps. (Upstream falls back to 2^16 on a capped host heap;
    /// ours keeps 2^18 there: 2^16 and 2^17 both ran out in this title.)
    dynamic: u32,
    sampler: bool,
    /// Where the raw twins of the title's slots start
    /// (`victory_shader::emit::raw_views`; 0: there are none), and which of
    /// them are not null.
    raw: u32,
    twins: Vec<std::sync::atomic::AtomicBool>,
    /// When each slot was written last (with `crate::book`; else empty).
    #[cfg(feature = "diagnostics")]
    written: Vec<std::sync::atomic::AtomicU32>,
    /// The record (view index and generation) each slot was last made from.
    made: Made,
    /// The same for a slot whose descriptor is made and stays (else 0): what
    /// [`HostHeap::mirror`] asks first, without the lock. Changed under it.
    quick: Vec<std::sync::atomic::AtomicU64>,
    /// The records of the title's heap as the pass over records copied in
    /// as bytes last saw them ([`Copied::changes`]). Made on first
    /// use.
    copied: Mutex<Vec<u8>>,
    /// New ones of them that wait for a draw ([`HostHeap::copied_wait`]),
    /// by the frame they were found in.
    waiting: Mutex<std::collections::VecDeque<(u64, Vec<u32>)>>,
    /// The slots made from a texture whose memory was found away, with what
    /// they were made from and when that was
    /// ([`HostHeap::texture_slot_gone`]).
    away: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
    /// The slots [`HostHeap::texture_slot_gone`] gave up as streamed out
    /// (shown the neutral texture), until their memory is noted as mapped
    /// again: then they go first in the queue ([`HostHeap::texture_slots_remapped`]).
    gone_slots: Mutex<std::collections::HashSet<u32>>,
    /// The host resource each slot views, held while the slot does: shaders
    /// index heaps directly, so a slot the title has not rewritten since it
    /// released the resource may still be read, and a freed host resource
    /// read there is a GPU page fault (the console reads stale memory).
    ///
    /// A lock for each slot: one for the heap was what the recording threads
    /// waited for most (5.6 % of their time, profile waits-1: each descriptor
    /// made for a draw takes it, and lets go of what the slot held under it).
    kept: Box<[Mutex<Option<ID3D12Resource>>]>,
    /// Each slot's resource as a raw pointer (0: none), written under the
    /// slot's lock with it: [`HostHeap::keep_ref`] finds a slot made again
    /// with what it holds without taking the lock. (Ported from
    /// `Leslie-d-a/VIctory-NVIDIA-HWRT` `810679f6`.)
    kept_raw: Box<[std::sync::atomic::AtomicUsize]>,
    /// Deduplicated 4-frame COM pin ring for dynamic slots (`index >= count`).
    dynamic_pins: Mutex<DynamicPinRing>,
    /// Single permanent dynamic slot holding a null raw buffer SRV, shared
    /// across all lists on this heap (`u32::MAX` until lazily allocated).
    shared_null_raw: std::sync::atomic::AtomicU32,
    /// Cross-list shared dynamic descriptor cache for bounded root SRVs.
    shared_root_srvs: SharedRootSrvs,
    /// Two-level 64-bit bitmap allocator for dynamic slots (taken by lists
    /// not yet reset), with its next-fit cursor and `too_long` watermark.
    next: Mutex<DynamicSlots>,
    /// How many dynamic slots are free (mirrored from `next` under its lock
    /// so lock-free readers and tests can observe it without locking).
    free: std::sync::atomic::AtomicU32,
    /// View heaps: the bytes per element of the buffer view at each title
    /// slot, for shaders that pick a buffer by an index they compute
    /// (`victory_shader::emit::SLOT_STRIDES`): an upload buffer of
    /// `SLOT_STRIDES_COUNT` dwords followed by the guest view addresses,
    /// its GPU address and its mapping.
    strides: Option<(ID3D12Resource, u64, usize)>,
    /// CPU-cached copy of the `SLOT_STRIDES` upload buffer so [`write_stride`]
    /// skips Write-Combined stores when the slot's stride word is unchanged.
    stride_shadow: Box<[std::sync::atomic::AtomicU32]>,
    /// CPU-cached copy of the `VIEW_ADDRESSES` upload table so [`write_view_address`]
    /// skips `addressed` updates and Write-Combined stores when unchanged.
    view_address_shadow: Box<[std::sync::atomic::AtomicU64]>,
    /// Title slots with a nonzero guest address, including views whose
    /// physical host descriptor is deferred. Used to clear overwritten slots.
    addressed: Slots,
    /// Title slots holding buffer views. Such a view gets its host slot
    /// (and its memory a host copy) only when something reads it: a draw
    /// through a table, or [`HostHeap::buffer_slots`] for shaders that pick
    /// buffers from the whole heap.
    buffers: Slots,
    /// Of those and of the slots that left the set: the ones written since
    /// [`HostHeap::buffer_changes`] last took them.
    changed: Slots,
    /// Title slots holding a view of a texture the title may fill itself (a
    /// placed texture, a texture object), with the frame from which they
    /// are due: such a texture is uploaded when a draw reads it through a
    /// table; one a shader picks by a computed index is brought up to date
    /// from here ([`HostHeap::texture_slots_due`]).
    textures: Mutex<TextureQueue>,
    /// Slots whose speculative texture recheck another pass is recording.
    checking: Mutex<std::collections::HashSet<u32>>,
    /// What `textures` holds, read without its lock ([`QueueMarks`]).
    marks: std::sync::Arc<QueueMarks>,
    /// Per-slot `(seq << 1) | keeps` generation bumped under `made.lock(index)`
    /// on every `TextureQueue` state change so published [`QueueBatch`] flushes
    /// drop superseded ops and stay linearizable with lock-free `marks` skips.
    slot_state: Box<[std::sync::atomic::AtomicU32]>,
    /// Capacity hints for [`Due`] (`again`, `fresh`, `checked`), pre-allocated
    /// before taking `textures`'s lock so steady-state passes avoid reallocs
    /// inside the critical section.
    due_hints: [std::sync::atomic::AtomicUsize; 3],
    /// Per title slot, the frame (plus one; 0: never) in which a draw last
    /// read it through a table, or made a table it lies in (with
    /// [`TABLED_READ`] set if the draw read it). The draw that
    /// reads such a slot brings its texture up to date itself and the slot
    /// then leaves `textures`; a write of a slot that was a table's within
    /// the last [`TABLED_FRAMES`] frames is due only [`TABLED_GRACE`]
    /// frames later, by when its draw has read it. A title that builds a
    /// table per draw writes thousands of texture views a frame into slots
    /// only tables read (the title: some 2,500 a frame in its
    /// opening cutscene, a few hundred textures over and over), and every
    /// one of them stood in the queue of textures picked by index, ahead
    /// of or behind the ones shaders do pick by index.
    tabled: Vec<std::sync::atomic::AtomicU32>,
    /// The title memory each placed texture view of this heap describes,
    /// by slot and by address ([`Spans`]): which slots a newer view of
    /// other memory there makes stale, and which to look at again when the
    /// runtime maps, unmaps or writes memory ([`remapped`]).
    placed: std::sync::Arc<Mutex<Spans>>,
    /// The slots that may be in `placed` (a slot noted there is put here
    /// under its lock, and taken out when it is forgotten there; a slot
    /// another's view made stale stays, which says only "may"): a write of
    /// any other view needs nothing of `placed` ([`spans_quick`]).
    spanned: Slots,
    /// Last remap processed by this heap. The lock also serializes its passes.
    remap_cursor: Mutex<u64>,
    /// Hardware-RT (`VICTORY_HW_RT=1`): title slots holding an RTAS SRV, mapped
    /// to their console TLAS GPU VA so [`HostHeap::refresh_tlas`] updates them
    /// in place whenever a TLAS is first built or reallocated.
    has_tlas_slots: std::sync::atomic::AtomicBool,
    in_tlas: Slots,
    tlas_slots: Mutex<std::collections::HashMap<u32, u64>>,
    /// Suballocated `ExactSlab` shadows pinned by live slots in this heap so
    /// `ExactStore` never recycles a slab slot while a descriptor still points
    /// into it. Guarded by lock-free `has_slab_pins` + `in_slab`.
    has_slab_pins: std::sync::atomic::AtomicBool,
    in_slab: Slots,
    slab_pins: Mutex<std::collections::HashMap<u32, std::sync::Arc<crate::shadow::Shadow>>>,
}

/// Since the last frame line: writes that left `placed` alone
/// ([`spans_quick`]), writes that took its lock.
pub(crate) static SPANS_QUICK: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether a slot's write of no placed texture view leaves `placed` alone
/// when the slot is not in it ([`HostHeap::spanned`]; `VICTORY_SPANS_QUICK=1`;
/// off by default: its lock is taken for every write, as before).
///
/// Ported from Belobug/VIctory-Belobug-AMD a284ca7 (on by default there).
/// Every record the pass over records copied as bytes mirrors went by that
/// one lock of the heap, from six threads, with the title's own threads and
/// the texture passes: 4 of the 16 ms a frame the submitting thread waited
/// for that pass were its threads waiting there (their run city4, timeline
/// 113). What is done is the same: forgetting a slot that is not there does
/// nothing.
fn spans_quick() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_SPANS_QUICK") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_SPANS_QUICK").is_some_and(|v| v != "0")
        } else {
            std::env::var_os("VICTORY_SPANS_QUICK").is_none_or(|v| v != "0")
        }
    })
}

/// The spans of every view heap made ([`HostHeap::placed`]), for the
/// texture code, which has no heap at hand ([`next_start`],
/// [`first_viewed`]).
static PLACED_SPANS: Mutex<Vec<std::sync::Weak<Mutex<Spans>>>> = Mutex::new(Vec::new());

/// Where the next texture placed inside `[start, end)` starts, past the
/// first bytes of the one at `start` ([`HEAD`]): what is there of the
/// texture at `start` ends there, whatever its full size. `None`: no view
/// in a slot shaders pick by index describes memory in that range.
pub(crate) fn next_start(start: u64, end: u64) -> Option<u64> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| spans.lock().unwrap_or_else(|e| e.into_inner()).next_start(start, end))
        .min()
}

/// The lowest level that a view of the placed texture at `start` shows,
/// over the slots shaders pick by index that hold one now. The title
/// views a texture from the first level it holds. `None`: no such slot.
pub(crate) fn first_viewed(start: u64) -> Option<u32> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| spans.lock().unwrap_or_else(|e| e.into_inner()).first_viewed(start))
        .min()
}

/// Levels on demand (`crate::tiles`): where the placed textures start
/// whose first level with memory changed since a texture pass last took
/// them ([`HostHeap::texture_views_remade`]).
static RESHOWN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The first level with memory of the placed texture at `start` changed:
/// its slots are made again at the next texture pass.
pub(crate) fn levels_changed(start: u64) {
    RESHOWN.lock().unwrap_or_else(|e| e.into_inner()).push(start);
}

/// [`levels_changed`] once the submissions begun so far (that of the list
/// whose step calls this among them) have run.
pub(crate) fn levels_changed_after(start: u64) {
    let after = crate::host::submissions().0;
    RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner()).push((after, start));
}

static RESHOWN_AFTER: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Slots that show a placed texture from another level than the title's view
/// in them says now, and are made from that view when the upload it needs
/// has run ([`HostHeap::texture_slot_flip`]).
struct Flip {
    /// The submission to wait for.
    after: u64,
    /// The heap (its address), the slot, where its record is and which
    /// record it was.
    heap: usize,
    index: u32,
    handle: u64,
    key: u64,
    /// The frame it was asked in, of a slot that shows nothing of the
    /// texture until then ([`HostHeap::texture_slot_show_after`]).
    late: Option<u64>,
}

/// Whether a title slot shows a texture that is new to it only once the
/// submission with its upload has finished (`VICTORY_SHOW_AFTER=1`; off).
/// Shown at once, the lists already on the card read it by index while it is
/// made: all three losses whose report had the address book (n08, n11, n15)
/// were page faults in a texture made and shown in the last tenth of a
/// second.
pub(crate) fn show_after() -> bool {
    crate::prod_default!("VICTORY_SHOW_AFTER")
}

/// Whether a title slot that would show a texture made while submissions
/// begun before it may still run shows it only once those have finished
/// (`VICTORY_SHOW_NEW_LATER=1`; off: at once, as before). Also an A/B switch
/// in diag builds (`VICTORY_AB`).
///
/// Ported from Belobug/VIctory-Belobug-AMD 4cd2d13 and 91018a5, where it is
/// on by default: [`show_after`] leaves out slots made "at once" from a
/// draw's table, the texture pass's paths that are no upload of theirs, and
/// the heap's own look at buffer views; that fork's device losses with the
/// texture pool (steps-ab2, start-3, a user's play-1125-2107 without ray
/// tracing) were all page faults at the first byte of a texture in a block
/// made that millisecond, its slot changed "at once" while lists sent before
/// read that slot by index. `HostHeap::mirror` then holds such a slot on what
/// it showed (or the neutral texture) and flips it when every submission
/// begun before the texture was made has finished.
pub(crate) fn show_new_later() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_SHOW_NEW_LATER") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(test) {
            std::env::var_os("VICTORY_SHOW_NEW_LATER").is_some_and(|v| v == "1")
        } else {
            std::env::var_os("VICTORY_SHOW_NEW_LATER").is_none_or(|v| v != "0")
        }
    })
}

/// Slots [`show_new_later`] holds back now: heap, slot, record. (A slot
/// held back is held once, not again at each draw that reads it.)
static NEW_PENDING: std::sync::LazyLock<Mutex<std::collections::HashSet<(usize, u32, u64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Slots held back by [`show_new_later`] since the start.
pub(crate) static NEW_LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The submissions begun when the host texture `view` shows was made, if
/// one begun before that may still run (`crate::pool::begun_before`). The
/// host texture is made here if it is not yet, as [`make`] would.
fn begun_before(view: &View) -> Option<u64> {
    // (Resolved first: the texture made here, a moment ago, is the case.)
    let shader = match view {
        View::Placed(false, resource, _) if resource[0] != 1 => placed_texture(view)?,
        View::Shader(..) => view.clone(),
        _ => return None,
    };
    let View::Shader(resource, _) = shader else {
        return None;
    };
    let texture = crate::resource::host_resource(resource as crate::object::This)?;
    crate::pool::begun_before(texture)
}

/// Slots shown late ([`show_after`]), the frames they waited, the longest;
/// those that were given the neutral texture meanwhile; those not shown any
/// more when their time came.
static LATE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// What a texture slot showed before its last write: its record (0: null or
/// the neutral texture), when (ms), and the submissions begun and finished.
#[cfg(feature = "diagnostics")]
static BEFORE: Mutex<std::collections::BTreeMap<u32, (u64, u64, (u64, u64), &'static str)>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "diagnostics")]
fn note_before(index: u32, was: u64, by: &'static str) {
    if crate::book::on() {
        let entry = (was, crate::host::now_ms(), crate::host::submissions(), by);
        BEFORE.lock().unwrap_or_else(|e| e.into_inner()).insert(index, entry);
    }
}

/// A 1x1 gray texture, in the place of one that is not there yet.
fn neutral() -> Option<&'static ID3D12Resource> {
    static TEXTURE: std::sync::OnceLock<Option<ID3D12Resource>> = std::sync::OnceLock::new();
    TEXTURE
        .get_or_init(|| {
            let host = host()?;
            let device = &host.device;
            let (from, data) = host.upload_buffer(256)?;
            // SAFETY: the buffer's mapping; plain creation and recording,
            // waited for before what it names goes.
            unsafe {
                std::ptr::write_bytes(data, 0x80, 256);
                let mut made: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                            Width: 1,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut made,
                    )
                    .ok()?;
                let made = made?;
                let queue: ID3D12CommandQueue = device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() })
                    .ok()?;
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).ok()?;
                let list: ID3D12GraphicsCommandList =
                    device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None).ok()?;
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&made),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: 1,
                        Height: 1,
                        Depth: 1,
                        RowPitch: 256,
                    },
                };
                let source = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&from),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                };
                list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
                list.Close().ok()?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                crate::residency::execute_command_lists(
                    &queue,
                    &[Some(windows::core::Interface::cast(&list).ok()?)],
                );
                queue.Signal(&fence, 1).ok()?;
                // (Without an event: this waits.)
                fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).ok()?;
                Some(made)
            }
        })
        .as_ref()
}

/// Makes the descriptor of [`neutral`] for a slot of `view` at `at`, if the
/// view is a 2D texture's or an array's; else a null one of its kind.
fn neutral_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    const TEXTURE2D: u32 = 4;
    const TEXTURE2D_ARRAY: u32 = 5;
    let dimension = match view {
        View::Shader(_, Some(desc)) => desc[1],
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        _ => 0,
    };
    let desc = match dimension {
        TEXTURE2D => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        },
        TEXTURE2D_ARRAY => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() },
            },
        },
        _ => {
            null_for(view, at);
            return None;
        }
    };
    let (Some(texture), Some(host)) = (neutral(), host()) else {
        null_for(view, at);
        return None;
    };
    // SAFETY: a slot of our heap, a live texture.
    unsafe { host.device.CreateShaderResourceView(texture, Some(&desc), at) };
    Some(texture.clone())
}

static FLIPS: Mutex<Vec<Flip>> = Mutex::new(Vec::new());

/// Deferred slot flips recorded into an open or not-yet-submitted command
/// list (`HostHeap::flip`), tracked so a one-shot decoration bake draw can
/// promote them out of the `neutral()` gray stand-in before sampling them.
pub(crate) struct PendingListFlip {
    id: u64,
    pub(crate) origin: (usize, u64),
    flip: Flip,
}

impl PendingListFlip {
    pub(crate) fn index(&self) -> u32 {
        self.flip.index
    }

    pub(crate) fn handle(&self) -> u64 {
        self.flip.handle
    }

    pub(crate) fn key(&self) -> u64 {
        self.flip.key
    }
}

static NEXT_PENDING_FLIP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static PENDING_LIST_FLIPS: Mutex<Vec<PendingListFlip>> = Mutex::new(Vec::new());
static PENDING_LIST_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn take_pending_list_flip(id: u64) -> Option<Flip> {
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return None;
    }
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    let pos = pending.iter().position(|p| p.id == id)?;
    let entry = pending.swap_remove(pos);
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    Some(entry.flip)
}

fn remove_pending_list_flip(id: u64) {
    let _ = take_pending_list_flip(id);
}

/// Makes the slots whose new texture's upload has run
/// ([`HostHeap::texture_slots_flip`]); on any thread. Not if the heap is at
/// something else: the next texture pass does.
pub(crate) fn flip_now() {
    let _ = super::with_view_heap(HostHeap::texture_slots_flip);
}

/// Since the start: slots made from their new view after its upload had run,
/// and those the title had written again by then.
pub(crate) static FLIPPED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The key of the record at `handle`, a view's descriptor slot; 0: none.
fn record_key(handle: u64) -> u64 {
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    if tag == VIEW_TAG { u64::from(generation) << 32 | u64::from(i) } else { 0 }
}

/// Levels on demand (`crate::tiles`): where the placed textures start
/// whose last upload left a held level without tiles (the card had no
/// room, or no heap could be had), and when (`crate::host::moment`). A
/// texture pass makes their slots due again once the card has room
/// ([`HostHeap::texture_slots_waiting`]).
static WAITING: Mutex<std::collections::BTreeMap<u64, u64>> = Mutex::new(std::collections::BTreeMap::new());

/// The last upload of the placed texture at `start` left a held level
/// without tiles. A texture picked by index is uploaded once and then
/// only when its memory is found changed, and its staging buffer goes
/// with the upload: without this the level stayed empty (the texture
/// blurred, or black if no level had tiles) for as long as the title left
/// its memory alone, where a texture refused for want of room is tried
/// again.
pub(crate) fn levels_waiting(start: u64) {
    WAITING.lock().unwrap_or_else(|e| e.into_inner()).insert(start, crate::host::moment());
}

/// Placed textures (by the start of their memory) filled while the runtime
/// was remapping with less than was mapped of them
/// (`crate::texture::fill_unlocked`), whose slots the next texture pass
/// makes due again; and how often in a row that was, which ends it: memory
/// that is shown and cannot be read would be uploaded again every frame.
static SHORT: Mutex<(std::collections::BTreeSet<u64>, std::collections::BTreeMap<u64, u32>)> =
    Mutex::new((std::collections::BTreeSet::new(), std::collections::BTreeMap::new()));

/// Fillings in a row of one texture that got less than was mapped, after
/// which its slots wait for the next notice of its memory.
const SHORT_IN_A_ROW: u32 = 8;

/// The placed texture at `start` was filled with less than was mapped.
pub(crate) fn read_short(start: u64) {
    let mut short = SHORT.lock().unwrap_or_else(|e| e.into_inner());
    let times = short.1.entry(start).or_insert(0);
    *times += 1;
    if *times <= SHORT_IN_A_ROW {
        short.0.insert(start);
    }
}

/// The placed texture at `start` was filled with all that was mapped.
pub(crate) fn read_all(start: u64) {
    let mut short = SHORT.lock().unwrap_or_else(|e| e.into_inner());
    if !short.1.is_empty() {
        short.1.remove(&start);
    }
}

/// Whether `view` is of a texture the title may fill itself: a texture it
/// placed in memory, or a texture object.
pub(crate) fn is_texture_view(view: &View) -> bool {
    match view {
        View::Placed(false, resource, _) => resource[0] != 1,
        View::Shader(r, _) => crate::resource::buffer_bytes(*r as crate::object::This).is_none(),
        _ => false,
    }
}

/// FirstElement is a 64-bit dword index. Only NumElements can be shortened.
#[derive(Clone, Copy)]
struct RawRange {
    first: u64,
    elements: u32,
}

/// Why a request lost part of its range, for the counters below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The start is at a position with no complete dword left.
    Past,
    /// The buffer width or the 32-bit element count shortened the view.
    Length,
    /// The title named less than a dword: one element, as before this guard.
    Short,
    /// The start is not on the 16 bytes a raw view needs.
    Unaligned,
}

fn raw_range(size: u64, offset: u64, len: u64) -> (Option<RawRange>, Option<Cut>) {
    let words = size / 4;
    if !offset.is_multiple_of(16) {
        return (None, Some(Cut::Unaligned));
    }
    let asked = offset / 4;
    if asked >= words {
        return (None, Some(Cut::Past));
    }
    let avail = words - asked;
    // A length under a dword made one element before this guard. The floor is
    // kept because nothing was gathered about why the title would ask for less
    // than a dword; the buffer's end still caps it.
    let want = (len / 4).max(1);
    let elements = want.min(avail).min(u64::from(u32::MAX));
    let cut = if elements < want {
        Some(Cut::Length)
    } else if len < 4 {
        Some(Cut::Short)
    } else {
        None
    };
    (
        Some(RawRange {
            first: asked,
            elements: elements as u32,
        }),
        cut,
    )
}

// Since launch, in Cut order: past the end, shortened, sub-dword, unaligned.
static RAW_SRV_CUTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static RAW_UAV_CUTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn raw_view_counts() -> [[u64; 4]; 2] {
    [&RAW_SRV_CUTS, &RAW_UAV_CUTS].map(|cuts| cuts.each_ref().map(|n| n.load(Ordering::Relaxed)))
}

fn raw_view_range(
    buffer: &ID3D12Resource,
    offset: u64,
    len: u64,
    counts: &[AtomicU64; 4],
) -> Option<RawRange> {
    // SAFETY: buffer is a live resource.
    let size = unsafe { buffer.GetDesc() }.Width;
    let (range, cut) = raw_range(size, offset, len);
    if let Some(cut) = cut {
        counts[cut as usize].fetch_add(1, Ordering::Relaxed);
    }
    range
}

/// Buffer views left null because the host would refuse them
/// ([`buffer_view_ok`]), since the start.
pub(crate) static REFUSED_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the host device is gone, and why (the first time it is asked
/// after that): for passes that make many views, to name the one that did
/// it.
pub(crate) fn device_removed() -> Option<String> {
    let host = host()?;
    // SAFETY: a plain query.
    let reason = unsafe { host.device.GetDeviceRemovedReason() };
    reason.err().map(|e| e.to_string())
}

/// Writes of title view-heap slots with a placed texture view and with a
/// view of a texture object, since the start (diagnostic counts).
pub(crate) static PLACED_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static OBJECT_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether `NULL_RAW_SLOT` (`view_heap_limit() + 1`, holding a null `RAW` SRV)
/// is needed at the end of shader-visible view heaps without raw twins:
/// active for either `VICTORY_TBUF_BRANCHLESS` (default ON) or opt-in
/// `VICTORY_HEAP_CBV_RAW=1`.
#[inline]
pub(super) fn needs_null_raw_slot() -> bool {
    victory_shader::emit::tbuf_branchless() || victory_shader::emit::heap_cbv_raw()
}

/// Whether heap-resident constant buffers are emitted in place as `RAW` buffer
/// SRVs (`VICTORY_HEAP_CBV_RAW`, active only on hosts without raw twins).
#[inline]
pub(super) fn heap_cbv_as_raw() -> bool {
    victory_shader::emit::raw_views() == 0 && victory_shader::emit::heap_cbv_raw()
}

/// Writes a heap-resident constant buffer descriptor at `at`: as an in-place
/// `R32_TYPELESS | RAW` buffer SRV when `as_raw` is true (eliminating per-load
/// `is_cbv` branching in bindless shaders), or as a `CBV` otherwise.
#[inline]
pub(super) fn write_heap_cbv(
    device: &ID3D12Device,
    buffer: &ID3D12Resource,
    buffer_gpu: u64,
    gpu: u64,
    bytes: u32,
    as_raw: bool,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    if as_raw {
        if bytes > 0 {
            let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: (gpu - buffer_gpu) / 4,
                        NumElements: bytes / 4,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            // SAFETY: live buffer covering `[gpu - buffer_gpu, +bytes)` and valid descriptor slot.
            unsafe { device.CreateShaderResourceView(buffer, Some(&raw), at) };
        } else {
            null_buffer_view(at);
        }
    } else {
        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: bytes,
        };
        // SAFETY: valid descriptor slot and caller-owned constant buffer range.
        unsafe { device.CreateConstantBufferView(Some(&desc), at) };
    }
}

/// Packed `SLOT_STRIDES` word for a heap-resident constant buffer of `bytes`.
#[inline]
pub(super) fn heap_cbv_stride_word(bytes: u32, as_raw: bool) -> u32 {
    if bytes == 0 {
        0
    } else if as_raw {
        // Console CBVs have a 16-byte row stride; `stride != 0` also marks
        // `is_buffer = true` in `SLOT_STRIDES` so bindless loads skip `is_cbv`.
        16
    } else {
        victory_shader::emit::VIEW_CONSTANT
    }
}

fn integer_format_kind(format: u32) -> u32 {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    match format {
        3 | 7 | 12 | 17 | 22 | 25 | 30 | 36 | 42 | 47 | 50 | 57 | 62 => VIEW_INTEGER,
        4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => VIEW_INTEGER | VIEW_SIGNED,
        _ => 0,
    }
}

/// Bytes per element and typed integer / constant-buffer kind bits of a buffer
/// view, decoded in a single pass over the view descriptor; for texture views,
/// returns `(None, integer_kind)` so `stride == 0` and `VIEW_CONSTANT == 0`
/// while `VIEW_INTEGER`/`VIEW_SIGNED` remain available to `d16` image ops.
fn view_stride_and_kind(view: &View) -> (Option<u32>, u32) {
    use victory_shader::emit::VIEW_CONSTANT;
    if let &View::Constant(address, size) = view {
        return if address != 0 && size != 0 {
            if heap_cbv_as_raw() {
                (Some(16), 0)
            } else {
                (Some(0), VIEW_CONSTANT)
            }
        } else {
            (None, 0)
        };
    }
    let Some((stride, raw, format)) = view_elements(view) else {
        let tex_fmt = match view {
            View::Shader(r, desc) | View::Unordered(r, _, desc) => desc
                .map(|d| d[0])
                .filter(|&f| f != 0)
                .or_else(|| {
                    (*r != 0)
                        .then(|| crate::resource::texture_format(*r as crate::object::This))
                        .flatten()
                })
                .unwrap_or(0),
            View::Placed(_, r, desc) => {
                if desc[0] != 0 {
                    desc[0]
                } else {
                    r[8]
                }
            }
            _ => 0,
        };
        let pc_fmt = if tex_fmt != 0 {
            crate::resource::pc_format(tex_fmt)
        } else {
            0
        };
        return (None, integer_format_kind(pc_fmt));
    };
    let bytes = if stride > 0 {
        stride
    } else if raw {
        1
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes as u32)
    };
    let kind = if stride == 0 && !raw {
        integer_format_kind(format)
    } else {
        0
    };
    (Some(bytes), kind)
}

/// Packed [`victory_shader::emit::SLOT_STRIDES`] word directly from a placed
/// buffer descriptor's first 10 words (`unordered`: UAV vs SRV), avoiding
/// constructing a temporary `View::Placed` on the cold placed-buffer fast path.
#[inline]
fn buffer_words_stride_word(unordered: bool, words: &[u32; 10]) -> u32 {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    let (stride, raw) = if unordered {
        (words[5], words[8] & 1 != 0)
    } else {
        (words[7], words[8] & 1 != 0)
    };
    let format = words[0];
    let bytes = if stride > 0 {
        stride
    } else if raw {
        1
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes as u32)
    };
    let kind = if stride == 0 && !raw {
        match format {
            3 | 7 | 12 | 17 | 25 | 30 | 36 | 42 | 50 | 57 | 62 => VIEW_INTEGER,
            4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => VIEW_INTEGER | VIEW_SIGNED,
            _ => 0,
        }
    } else {
        0
    };
    bytes | kind
}

/// Packed [`victory_shader::emit::SLOT_STRIDES`] word for `view`.
fn view_stride_word(view: &View) -> u32 {
    let (stride, kind) = view_stride_and_kind(view);
    stride.unwrap_or(0) | kind
}

#[cfg(test)]
fn view_stride(view: &View) -> Option<u32> {
    view_stride_and_kind(view).0
}

#[cfg(test)]
fn view_kind(view: &View) -> u32 {
    view_stride_and_kind(view).1
}

/// A buffer view's structure stride, whether it is raw, and its format;
/// `None` if `view` is not a buffer view.
fn view_elements(view: &View) -> Option<(u32, bool, u32)> {
    const BUFFER: u32 = 1;
    let (words, unordered): (&[u32; 10], bool) = match view {
        View::Shader(_, Some(d)) if d[1] == BUFFER => (d, false),
        View::Unordered(_, _, Some(d)) if d[1] == BUFFER => (d, true),
        View::Placed(unordered, resource, d) if resource[0] == BUFFER => {
            (d[..10].try_into().ok()?, *unordered)
        }
        _ => return None,
    };
    // SAFETY: buffer views' union members.
    Some(unsafe {
        if unordered {
            let d = uav_desc(words);
            let b = d.Anonymous.Buffer;
            (b.StructureByteStride, b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0, d.Format.0 as u32)
        } else {
            let d = srv_desc(words);
            let b = d.Anonymous.Buffer;
            (b.StructureByteStride, b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0, d.Format.0 as u32)
        }
    })
}

/// Whether a buffer view that begins `offset` bytes into its host copy begins
/// where no host view can: raw views begin on 16 bytes, others on a multiple
/// of their elements (`stride` of a structured one, which is made raw where it
/// can be, `element` of a typed one). The console's begin on any dword, and
/// the title puts parameter blocks at ring positions: a raw view of 128 bytes
/// at 8 (the colour table bakes'), structured ones of elements that are no
/// divisor of their place (the culling's 456-byte constants). Such a view gets
/// a copy of its own bytes ([`crate::shadow::exact`]). (A typed view of
/// 12-byte elements at a multiple of 16 that is none of 12 is one of them: it
/// was passed over, and stayed null.)
fn off_elements(offset: u64, stride: u32, raw: bool, element: u64) -> bool {
    if raw {
        !offset.is_multiple_of(16)
    } else if stride > 0 {
        !offset.is_multiple_of(16)
            && ((stride.is_multiple_of(4) && victory_shader::emit::raw_views() == 0)
                || !offset.is_multiple_of(u64::from(stride)))
    } else {
        element > 0 && !offset.is_multiple_of(element)
    }
}

/// Whether `view` has a raw twin when its host slot is made ([`raw_twins`]):
/// a buffer view or a constant buffer's.
fn twinned(view: &View) -> bool {
    matches!(view, View::Constant(..)) || view_elements(view).is_some()
}

/// Whether an off-element buffer view of `(stride, raw, format, element, is_uav)`
/// may live in a 256-byte-aligned suballocated [`crate::shadow::exact_suballoc`]
/// slab slot. UAVs are never suballocated so read-only slab resources never mix
/// read/write resource states or shader writes across neighbouring slots.
fn exact_slab_ok(stride: u32, raw: bool, format: u32, element: u64, is_uav: bool) -> bool {
    if is_uav {
        return false;
    }
    if raw {
        true
    } else if stride > 0 {
        (format == 0 && stride.is_multiple_of(4)) || 256u64.is_multiple_of(u64::from(stride))
    } else {
        element > 0 && 256u64.is_multiple_of(element)
    }
}

fn view_is_uav(view: &View) -> bool {
    matches!(view, View::Unordered(..) | View::Placed(true, ..))
}

/// The copy the buffer view of `[start, start + len)` is made on: `shadow`, the one
/// its buffer has, or one of the view's own bytes ([`off_elements`]).
fn view_home(
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    start: u64,
    len: u64,
    kind: (u32, bool, u32),
    is_uav: bool,
) -> std::sync::Arc<crate::shadow::Shadow> {
    view_home_exact(&shadow, start, len, kind, is_uav).unwrap_or(shadow)
}

/// Returns `Some(exact_shadow)` only when `shadow` needs an exact sub-copy
/// (`off_elements` is true); avoids cloning `Arc<Shadow>` on the 99% common path.
fn view_home_exact(
    shadow: &crate::shadow::Shadow,
    start: u64,
    len: u64,
    (stride, raw, format): (u32, bool, u32),
    is_uav: bool,
) -> Option<std::sync::Arc<crate::shadow::Shadow>> {
    let offset = shadow.offset_in(start).map(|_| shadow.offset(start))?;
    let element = if raw || stride > 0 {
        0
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes)
    };
    if !off_elements(offset, stride, raw, element) {
        return None;
    }
    if exact_slab_ok(stride, raw, format, element, is_uav) {
        crate::shadow::exact_suballoc(start, len)
    } else {
        crate::shadow::exact(start, len)
    }
}

/// For device-removed reports: what the slots of the title's view heap that
/// the words of user data may name hold now ([`crate::host::indirects`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn describe_slots(words: &[u32]) -> Vec<(usize, u32, String)> {
    super::with_view_heap(|host| {
        crate::host::indirects::slots(words, host.count, 6)
            .into_iter()
            .take(24)
            .map(|(word, slot)| (word, slot, host.describe_slot(slot).unwrap_or_default()))
            .collect()
    })
    .unwrap_or_default()
}

/// For `crate::book`: the bytes of up to `n` descriptors of the view heap from
/// slot `at` on (from the first twin on, where `at` lies before it and past
/// the others), as the card's heap has them: the first slot, the bytes, and
/// the slot behind the last one worth reading.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_bytes(at: u32, n: u32) -> Option<(u32, Vec<u8>, u32)> {
    super::with_view_heap(|host| {
        let own = host.count + host.dynamic;
        let end = if host.raw == 0 { own } else { host.raw + own };
        let at = if at >= own && at < host.raw { host.raw } else { at };
        let stop = if at < own { own } else { end };
        let n = n.min(stop.saturating_sub(at));
        if n == 0 || host.step != 32 {
            return None;
        }
        let mut bytes = vec![0u8; n as usize * 32];
        crate::host::read_into(host.cpu(at).ptr as *const u8, &mut bytes).then_some((at, bytes, end))
    })?
}

/// For `crate::book`: what our books say of a slot of the view heap.
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_story(slot: u32) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::core::Interface;
    super::with_view_heap(|host| {
        let (index, twin) = if host.raw != 0 && slot >= host.raw { (slot - host.raw, true) } else { (slot, false) };
        let mut text = if index < host.count {
            format!("title slot {index}, made from {}", host.describe_slot(index).unwrap_or_default())
        } else {
            let taken = host.next.lock().unwrap_or_else(|e| e.into_inner()).is_taken(index - host.count);
            format!("dynamic slot {} (taken {taken:?})", index - host.count)
        };
        if twin {
            let made = host.twins.get(index as usize).map(|t| t.load(Relaxed));
            text.push_str(&format!(", its raw twin (made {made:?})"));
        }
        if let Some(at) = host.written.get(slot as usize) {
            text.push_str(&format!(", written last at {:.1} s", f64::from(at.load(Relaxed)) / 1e3));
        }
        let before = BEFORE.lock().unwrap_or_else(|e| e.into_inner()).get(&index).copied();
        if let Some((was, at, (started, finished), by)) = before {
            let what = match view_at(was as u32, (was >> 32) as u32) {
                _ if was == 0 => "nothing (or the neutral texture)".into(),
                None => "a view that is gone".into(),
                Some(view) => format!("{view:?}").chars().take(160).collect::<String>(),
            };
            text.push_str(&format!(
                ", changed ({by}) at {:.3} s with submissions {started} begun and {finished} finished, showed before: {what}",
                at as f64 / 1e3
            ));
        }
        let kept = host.kept_in(index);
        match kept {
            None => text.push_str(", holds nothing"),
            Some(resource) => {
                // SAFETY: a resource the slot holds.
                let d = unsafe { resource.GetDesc() };
                let gpu = if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                    // SAFETY: as above.
                    unsafe { resource.GetGPUVirtualAddress() }
                } else {
                    0
                };
                text.push_str(&format!(
                    ", holds {:#x}: dimension {} {}x{}x{} levels {} f{} at {gpu:#x}, {} references",
                    resource.as_raw() as usize,
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.MipLevels,
                    d.Format.0,
                    crate::host::references(&resource)
                ));
            }
        }
        text
    })
    .unwrap_or_default()
}

/// Host heaps' GPU ranges (start, bytes, bytes per slot, sampler), for
/// device-removed reports: a shader indexing a heap past its end faults.
static GPU_RANGES: Mutex<Vec<(u64, u64, u64, bool)>> = Mutex::new(Vec::new());

/// For device-removed reports: where host GPU address `va` lies against
/// the host descriptor heaps.
pub(crate) fn near_heaps(va: u64) -> String {
    let ranges = GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for &(start, bytes, step, sampler) in ranges.iter() {
        let kind = if sampler { "sampler" } else { "view" };
        let place = if va < start {
            format!("{:#x} below", start - va)
        } else if va < start + bytes {
            format!("inside, slot {}", (va - start) / step)
        } else {
            format!("{:#x} past its end (slot {})", va - start - bytes, (va - start) / step)
        };
        text.push_str(&format!("; {kind} heap {start:#x}+{bytes:#x}: {place}"));
    }
    text
}

/// The host's limit for shader-visible view heaps on resource binding
/// tiers 1 and 2; tier 3 hardware may take more.
const PORTABLE_VIEWS: u32 = 1_000_000;

/// The size of every host view heap on a host that takes more than
/// [`PORTABLE_VIEWS`] (AMD): the title's heap (a little over 1,000,000
/// views in the retail game) plus [`DYNAMIC`] fits with room to spare, and
/// the last slot is the null slot every view index at or past it reads.
const UNCAPPED_VIEWS: u32 = 1 << 21;

/// Where the raw twins of the title's slots start in a heap that has them
/// ([`raw_twins`]): past every slot a title's heap and the dynamic ones take.
const RAW_TWINS: u32 = 1 << 21;

/// Whether view heaps keep a raw twin of every buffer view of the title's
/// slots, which shaders read that pick buffers by an index they compute
/// (`victory_shader::emit::raw_views` says why; `VICTORY_RAW_VIEWS=0`: they
/// read the title's slots themselves, as before). Needs a host that takes
/// heaps of 2^22 views.
fn raw_twins() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RAW_VIEWS").is_none_or(|v| v != "0"))
}

/// Maximum shader-visible CBV/SRV/UAV descriptor heap size reported by `device`
/// (`OPTIONS19.MaxViewDescriptorHeapSize`, or `PORTABLE_VIEWS` below binding
/// tier 3); `None` when the runtime predates `OPTIONS19` on a tier 3 device.
pub(crate) fn max_shader_visible_views(device: &ID3D12Device) -> Option<u32> {
    let mut o19 = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
    // SAFETY: writes `o19` of the given size; older runtimes return Err.
    if unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS19,
            (&raw mut o19).cast(),
            size_of_val(&o19) as u32,
        )
    }
    .is_ok()
        && o19.MaxViewDescriptorHeapSize > 0
    {
        return Some(o19.MaxViewDescriptorHeapSize);
    }
    let mut o0 = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: writes `o0` of the given size.
    if unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut o0).cast(),
            size_of_val(&o0) as u32,
        )
    }
    .is_ok()
        && o0.ResourceBindingTier.0 < D3D12_RESOURCE_BINDING_TIER_3.0
    {
        return Some(PORTABLE_VIEWS);
    }
    None
}

/// Picks, once, the null slot at the end of every host view heap and tells
/// the translator now (`set_view_heap_limit`) instead of when the title's
/// heap is made: a shader keeps the limit it was translated with, and the
/// title makes 25 pipelines (their shaders translated at once) before it
/// makes its view heap. Called before a shader is translated and before a
/// view heap is made.
///
/// Every host clamps. A host that caps view heaps at [`PORTABLE_VIEWS`]
/// (NVIDIA) hung on a view index past the heap; one that does not (AMD
/// RDNA3, RX 7900 XT) took a page fault and removed the device on entering
/// the world: a compute program read view slot 16,777,088 (0xffff80) of a
/// heap of 1,507,328, past its end. Unclamped, that index is undefined on
/// any host.
pub(crate) fn probe_view_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(host) = host() else { return };
        let max_views = max_shader_visible_views(&host.device);
        let fits = |count: u32| {
            if max_views.is_some_and(|max| count > max) {
                return false;
            }
            // SAFETY: plain heap creation within the reported limit; released at once.
            let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            };
            made.is_ok()
        };
        let twins = raw_twins() && fits(2 * RAW_TWINS);
        if twins {
            victory_shader::emit::set_raw_views(RAW_TWINS);
        }
        // (The twins lie past the null slot.)
        let views = if twins {
            RAW_TWINS
        } else if fits(UNCAPPED_VIEWS) {
            UNCAPPED_VIEWS
        } else {
            PORTABLE_VIEWS
        };
        let null_raw_slot = !twins && needs_null_raw_slot();
        let null_limit = if null_raw_slot {
            // Reserve `views - 2` for Texture2D `null_view` and `views - 1`
            // (`NULL_RAW_SLOT = view_heap_limit() + 1`) for `null_buffer_view`
            // so total heap size stays `== views` (`<= PORTABLE_VIEWS` on NVIDIA).
            views - 2
        } else {
            views - 1
        };
        tracing::info!(
            views,
            null_limit,
            raw_twins = twins,
            null_raw_slot,
            tbuf_branchless = !twins && victory_shader::emit::tbuf_branchless(),
            heap_cbv_raw = !twins && victory_shader::emit::heap_cbv_raw(),
            "host view heaps hold {views} views; view indices are clamped to the null slot at the end from the first shader on"
        );
        victory_shader::emit::set_view_heap_limit(null_limit);
    });
}

/// Slots past the title's in a view heap, for tables a draw needs made
/// afresh (constant buffers copied per draw). A list holds the slots it
/// took until it is reset (its submissions have run) or released.
/// 2^16 ran out in the world ("no free dynamic descriptor slots", run 11;
/// upstream PR #336 takes 2^18). On a host heap capped at 1,000,000 views
/// (NVIDIA) these come out of the title's slots, whose highest seen is
/// about 720,000: 2^17 left 868,000 of them, and ran out in the opening
/// cutscene (a frame asks for up to 16,000 tables while the frame before
/// still holds its own; a draw refused its table read slots never made
/// for it, and the card stopped within frames). 2^18 leaves 737,000; a
/// table past them is made afresh in these slots like any other.
pub(crate) const DYNAMIC: u32 = 1 << 18;

/// Maximum dynamic slots permitted on a host view heap capped at
/// [`PORTABLE_VIEWS`] (`1_000_000`, e.g. NVIDIA where `null == 999_999`):
/// `524_288`, leaving at least `475_711` title descriptor slots and ensuring
/// `null - extra` can never underflow.
const PORTABLE_DYNAMIC_CAP: u32 = DYNAMIC << 1;

/// The dynamic slots of a capped host heap without `VICTORY_DYNAMIC_SLOTS`:
/// 524,288, leaving the title 475,711. In dense open-road scenes (~124K
/// dynamic slots/frame across 3+ in-flight frames), 393,216 exhausted
/// `TLS_SLAB = 1024` allocations and triggered `settle_for_fence` stalls;
/// raising the default to 524,288 lifted roadside orbit +3.80 FPS (+2.46 FPS
/// avg, -10.45 ms p99) while keeping all title slots within 475,711.
const PORTABLE_DYNAMIC_DEFAULT: u32 = PORTABLE_DYNAMIC_CAP;

fn dynamic_slots_override() -> Option<u32> {
    static OVERRIDE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_DYNAMIC_SLOTS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    })
}

/// Pure dynamic-slot sizing for a heap of `count` title slots whose null
/// sentinel is `null` (`0`: unprobed) and optional explicit
/// `VICTORY_DYNAMIC_SLOTS` override (`requested`).
///
/// Returns `(extra, clamped_override)` where `clamped_override` is true if an
/// explicit override exceeded the safe cap within [`PORTABLE_VIEWS`].
fn dynamic_slots_for(count: u32, null: u32, requested: Option<u32>) -> (u32, bool) {
    if null == 0 {
        let extra = requested.map_or(DYNAMIC, |req| req.clamp(DYNAMIC, DYNAMIC << 2));
        return (extra, false);
    }
    if null < PORTABLE_VIEWS {
        // On NVIDIA (`probe_view_limit` -> `PORTABLE_VIEWS = 1_000_000`),
        // `null == PORTABLE_VIEWS - 1 == 999_999 < PORTABLE_VIEWS`. Honoring
        // explicit `VICTORY_DYNAMIC_SLOTS` within `PORTABLE_DYNAMIC_CAP`
        // avoids hard-capping dynamic slots at 262,144.
        let ceiling = PORTABLE_DYNAMIC_CAP.min(null.saturating_sub(1));
        let floor = DYNAMIC.min(ceiling);
        return match requested {
            Some(req) => (req.clamp(floor, ceiling), req > ceiling),
            None => {
                // Without an explicit override, never shrink title slots below
                // `count`, while still granting unused headroom up to `ceiling`
                // (even count so dynamic pairs stay aligned).
                let spare = (null.saturating_sub(count) & !1).min(ceiling);
                (spare.max(PORTABLE_DYNAMIC_DEFAULT.min(ceiling)).max(floor), false)
            }
        };
    }
    let most = requested.unwrap_or(DYNAMIC << 2);
    let ceiling = null.saturating_sub(1);
    let extra = null.saturating_sub(count).min(most).max(DYNAMIC).min(ceiling);
    (extra, false)
}

/// [`DYNAMIC`] for a heap of `count` title slots whose null slot is `null`
/// (0: none): up to four times as many on uncapped hosts, and up to
/// [`PORTABLE_DYNAMIC_CAP`] on [`PORTABLE_VIEWS`]-capped hosts when requested
/// via `VICTORY_DYNAMIC_SLOTS` or when `count` leaves headroom.
fn dynamic_slots(count: u32, null: u32, requested: Option<u32>) -> u32 {
    let (extra, clamped) = dynamic_slots_for(count, null, requested);
    if clamped {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                requested = requested.unwrap_or(0),
                capped = extra,
                null,
                "VICTORY_DYNAMIC_SLOTS capped within PORTABLE_VIEWS to preserve title descriptor slots"
            );
        });
    }
    extra
}

/// Number of title slots mirrored in-place by a host heap created with
/// `(sampler, count)` given the already-probed `view_heap_limit()` (returns
/// `count` before probing or for sampler heaps). Used by `descriptor::create_heap`
/// so write-watch/page-guards are never installed over unmirrored per-draw table
/// slots past the 1M heap cap.
pub(crate) fn fitted_count(sampler: bool, count: u32) -> u32 {
    if sampler {
        return count;
    }
    let null = victory_shader::emit::view_heap_limit();
    if null == 0 {
        return count;
    }
    let extra = dynamic_slots(count, null, dynamic_slots_override());
    if count.saturating_add(extra) <= null {
        count
    } else {
        null.saturating_sub(extra)
    }
}

impl HostHeap {
    pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
        Self::new_with(sampler, count, None, dynamic_slots_override())
    }

    fn new_with(
        sampler: bool,
        count: u32,
        null_override: Option<u32>,
        requested_dynamic: Option<u32>,
    ) -> Option<Self> {
        let host = host()?;
        let kind = if sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        let make = |count: u32| -> windows::core::Result<ID3D12DescriptorHeap> {
            // SAFETY: plain heap creation.
            unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            }
        };
        // A view heap ends at the null slot shaders clamp view indices to
        // (`probe_view_limit`), whatever the title's own count: the title's
        // slots, then the dynamic ones, then null up to and with that slot.
        if !sampler && null_override.is_none() {
            probe_view_limit();
        }
        let null = if sampler {
            0
        } else {
            null_override.unwrap_or_else(victory_shader::emit::view_heap_limit)
        };
        let raw = if sampler || null_override.is_some() {
            0
        } else {
            victory_shader::emit::raw_views()
        };
        let extra = if sampler {
            0
        } else {
            dynamic_slots(count, null, requested_dynamic)
        };
        // D3D12 shader-visible sampler heaps allow up to 2048 descriptors; pad
        // smaller title heaps to 2048 so out-of-range indices (`count..2048`)
        // hit linear-clamp fallbacks instead of undefined or point-filtered slots
        // (`#1272`).
        const SAMPLER_HEAP_SLOTS: u32 = 2048;
        let (heap, count, size) = if sampler {
            let size = count.max(SAMPLER_HEAP_SLOTS);
            match make(size) {
                Ok(heap) => (heap, count, size),
                Err(e) => {
                    tracing::warn!(error = %e, count, size, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else if null == 0 {
            match make(count + extra) {
                Ok(heap) => (heap, count, count + extra),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else {
            let null_raw = raw == 0 && null_override.is_none() && needs_null_raw_slot();
            let size = if raw == 0 {
                null + 1 + u32::from(null_raw)
            } else {
                2 * raw
            };
            let fitted = if count + extra <= null {
                count
            } else {
                // shortcut: descriptors past the host's limit are left out; a title that reaches
                // them needs remapping. They read the null slot instead.
                let fitted = null - extra;
                tracing::warn!(
                    count,
                    fitted,
                    dynamic = extra,
                    "host view heap capped at {size} ({fitted} title + {extra} dynamic slots); views past {fitted} read a null slot"
                );
                fitted
            };
            match make(size) {
                Ok(heap) => (heap, fitted, size),
                Err(e) => {
                    tracing::warn!(error = %e, count, size, "no host view heap");
                    return None;
                }
            }
        };
        // SAFETY: a live heap.
        let (cpu, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                host.device.GetDescriptorHandleIncrementSize(kind),
            )
        };
        tracing::debug!(count, sampler, "host descriptor heap");
        // SAFETY: a live shader-visible heap.
        let gpu = unsafe { heap.GetGPUDescriptorHandleForHeapStart().ptr };
        GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner()).push((
            gpu,
            u64::from(size) * u64::from(step),
            u64::from(step),
            sampler,
        ));
        let strides = (!sampler)
            .then(|| {
                // Header, one address per fitted title slot, and a null sentinel.
                // Prefer device-local Resizable BAR (`GPU_UPLOAD`, ~165 GB/s random GPU reads
                // vs ~9.2 GB/s PCIe SysRAM `UPLOAD`) since CPU only writes via `stride_shadow`.
                let bytes = VIEW_ADDRESSES_OFFSET + (u64::from(count) + 2) * 8;
                let (buffer, data) = host
                    .mapped_card_buffer_local(bytes, false)
                    .or_else(|| host.upload_buffer(bytes))?;
                // SAFETY: the buffer's whole mapping; a live buffer.
                let gpu = unsafe {
                    std::ptr::write_bytes(data, 0, bytes as usize);
                    data.add(VIEW_ADDRESSES_OFFSET as usize).cast::<u64>().write(u64::from(count));
                    buffer.GetGPUVirtualAddress()
                };
                crate::host::name(&buffer, || "view strides and guest addresses by heap slot".to_owned());
                Some((buffer, gpu, data as usize))
            })
            .flatten();
        let marks = std::sync::Arc::new(QueueMarks::new(if sampler { 0 } else { count as usize }));
        let h = HostHeap {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            buffer_sweep: Mutex::default(),
            buffer_frame: std::sync::atomic::AtomicU64::new(u64::MAX),
            heap,
            cpu,
            gpu,
            step,
            count,
            dynamic: extra,
            sampler,
            raw,
            twins: (0..if raw == 0 { 0 } else { count + extra }).map(|_| std::sync::atomic::AtomicBool::new(false)).collect(),
            #[cfg(feature = "diagnostics")]
            written: (0..if sampler || !crate::book::on() { 0 } else { size })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            made: Made::new(count as usize),
            quick: (0..count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
            copied: Mutex::new(Vec::new()),
            waiting: Mutex::default(),
            away: Mutex::default(),
            gone_slots: Mutex::default(),
            kept: (0..count + extra).map(|_| Mutex::new(None)).collect(),
            kept_raw: (0..count + extra).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect(),
            dynamic_pins: Mutex::new(DynamicPinRing::new()),
            shared_null_raw: std::sync::atomic::AtomicU32::new(u32::MAX),
            shared_root_srvs: SharedRootSrvs::new(),
            next: Mutex::new(DynamicSlots::new(extra)),
            free: std::sync::atomic::AtomicU32::new(extra),
            strides,
            stride_shadow: if sampler {
                Box::new([])
            } else {
                let len = ((count + extra) as usize).min(victory_shader::emit::SLOT_STRIDES_COUNT as usize);
                (0..len).map(|_| std::sync::atomic::AtomicU32::new(0)).collect()
            },
            view_address_shadow: if sampler {
                Box::new([])
            } else {
                (0..count as usize).map(|_| std::sync::atomic::AtomicU64::new(0)).collect()
            },
            addressed: Slots::new(if sampler { 0 } else { count as usize }),
            buffers: Slots::new(count as usize),
            changed: Slots::new(count as usize),
            textures: Mutex::new(TextureQueue::with_marks_and_index(marks.clone(), due_index())),
            checking: Mutex::new(std::collections::HashSet::new()),
            marks,
            slot_state: (0..if sampler { 0 } else { count as usize })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            due_hints: [const { std::sync::atomic::AtomicUsize::new(0) }; 3],
            tabled: (0..if sampler { 0 } else { count })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            placed: {
                let spans = std::sync::Arc::<Mutex<Spans>>::default();
                if !sampler {
                    PLACED_SPANS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(std::sync::Arc::downgrade(&spans));
                }
                spans
            },
            spanned: Slots::new((count + extra) as usize),
            remap_cursor: Mutex::new(REMAPPED.lock().unwrap_or_else(|e| e.into_inner()).latest),
            has_tlas_slots: std::sync::atomic::AtomicBool::new(false),
            in_tlas: Slots::new(if sampler { 0 } else { count as usize }),
            tlas_slots: Mutex::default(),
            has_slab_pins: std::sync::atomic::AtomicBool::new(false),
            in_slab: Slots::new(if sampler { 0 } else { (count + extra) as usize }),
            slab_pins: Mutex::default(),
        };
        // A slot never written is undefined: shaders reading one (a slot
        // the title wrote in a way we do not know, or a table entry no
        // used-resource entry names) read a wild address. Initialize every
        // view slot and only the title's own slots (`0..count`) of a sampler
        // heap, preserving the linear-clamp fallbacks in `count..size` (`#1272`).
        let started = std::time::Instant::now();
        let initialized = initialize_slots(
            sampler,
            count,
            size,
            |i, desc| {
                // SAFETY: `h.heap` is a live sampler heap and `i` is in `count..size`.
                unsafe { host.device.CreateSampler(desc, h.cpu(i)) };
            },
            |total| h.fill_null(kind, total),
        );
        if let Err(e) = initialized {
            tracing::warn!(error = %e, "host descriptor heap not made null");
        }
        tracing::debug!(ms = started.elapsed().as_millis(), "host descriptor heap made null");
        Some(h)
    }

    /// Makes the first `total` slots null: one null slot in a CPU-side heap,
    /// doubled by copies to a block, the block copied over the heap.
    fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
        const BLOCK: u32 = 1 << 16;
        let block_size = BLOCK.min(total);
        if block_size == 0 {
            return Ok(());
        }
        let Some(host) = host() else { return Ok(()) };
        // SAFETY: plain heap creation and copies inside live heaps.
        unsafe {
            let block: ID3D12DescriptorHeap =
                host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: block_size,
                    ..Default::default()
                })?;
            let start = block.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (i * self.step) as usize,
            };
            // (The twins are null buffer views; when `needs_null_raw_slot` is
            // active without twins, the final slot `null + 1` is `NULL_RAW_SLOT`.)
            let ends = if self.raw == 0 {
                if !self.sampler && needs_null_raw_slot() && total > 1 {
                    [total - 1, total]
                } else {
                    [total, total]
                }
            } else {
                [self.raw.min(total), total]
            };
            let mut done = 0;
            for (twin, end) in ends.into_iter().enumerate() {
                if done == end {
                    continue;
                }
                if self.sampler {
                    null_sampler(start);
                } else if twin == 1 {
                    null_buffer_view(start);
                } else {
                    null_view(start);
                }
                let fill_to = block_size.min(end - done);
                let mut filled = 1;
                while filled < fill_to {
                    let n = filled.min(fill_to - filled);
                    host.device.CopyDescriptorsSimple(n, at(filled), start, kind);
                    filled += n;
                }
                while done < end {
                    let n = block_size.min(end - done);
                    host.device.CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                    done += n;
                }
            }
        }
        Ok(())
    }

    /// A plain point sampler at slot `index`, for sampler slots without a
    /// view.
    fn null_sampler(&self, index: u32) {
        null_sampler(self.at(index));
        self.put(index);
    }

    /// Reclaims a single dynamic slot whose placeholder or mismatched view was
    /// not published to any draw (`#5222`), avoiding dynamic-slot pool leaks
    /// (wired to `draw/promoted.rs`).
    pub(crate) fn return_dynamic_slot(&self, slot: u32) {
        if slot < self.count || slot >= self.count + self.dynamic {
            return;
        }
        self.write_stride(slot, 0);
        self.keep_slab(slot, None, None);
        let rel = slot - self.count;
        let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
        slots.release(rel, 1);
        self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// Linear-clamp fallback sampler written into `count..size` beyond the title's
/// own sampler heap slots (`#1272`): preserves smooth filtering when shaders
/// index out-of-range sampler slots instead of falling back to point sampling.
fn fallback_sampler() -> D3D12_SAMPLER_DESC {
    D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    }
}

/// Initializes a freshly created descriptor heap: for sampler heaps, writes
/// [`fallback_sampler`] to out-of-range slots `count..size` and null-fills only
/// the title's slots `0..count`; for view heaps, null-fills all `0..size` slots.
fn initialize_slots(
    sampler: bool,
    count: u32,
    size: u32,
    mut write_sampler: impl FnMut(u32, &D3D12_SAMPLER_DESC),
    fill_null: impl FnOnce(u32) -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    if sampler {
        let desc = fallback_sampler();
        for i in count..size {
            write_sampler(i, &desc);
        }
        fill_null(count)
    } else {
        fill_null(size)
    }
}

/// Whether descriptor-read contention loops yield the OS timeslice after
/// repeated retries to avoid starving SMT writers (`VICTORY_DESC_READ_YIELD`,
/// on unless `0`).
///
/// Wave R3 `PROMOTE_BINDINGS` / `Stripe` seqlock pre-staged primitive:
/// remove `#[allow(dead_code)]` when Wave R3 wires lock-free striped reads.
#[allow(dead_code)]
pub(crate) fn desc_read_yield_enabled() -> bool {
    crate::toggled!("VICTORY_DESC_READ_YIELD")
}

/// Pure retry backoff policy for descriptor contention loops: yields every 4th
/// retry once `spins >= 4` when `enabled` is true, else spins.
///
/// Wave R3 `PROMOTE_BINDINGS` / `Stripe` seqlock pre-staged primitive:
/// remove `#[allow(dead_code)]` when Wave R3 wires lock-free striped reads.
#[inline]
#[allow(dead_code)]
pub(crate) fn desc_yield_on_retry(spins: u32, enabled: bool) -> bool {
    enabled && spins >= 4 && (spins & 3) == 0
}

/// A plain point sampler at `at`.
fn null_sampler(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        ..Default::default()
    };
    // SAFETY: a slot of a sampler heap of ours.
    unsafe { host.device.CreateSampler(&desc, at) };
}

/// The queue of textures picked by index, locked by place `site`
/// (`super::queue_site`): for the places that hold it for many slots at a
/// time, how long it was held is counted when it is let go.
struct QueueGuard<'a> {
    queue: std::sync::MutexGuard<'a, TextureQueue>,
    held: Option<(usize, std::time::Instant)>,
}

impl std::ops::Deref for QueueGuard<'_> {
    type Target = TextureQueue;
    fn deref(&self) -> &TextureQueue {
        &self.queue
    }
}

impl std::ops::DerefMut for QueueGuard<'_> {
    fn deref_mut(&mut self) -> &mut TextureQueue {
        &mut self.queue
    }
}

impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        if let Some((site, since)) = self.held {
            super::QUEUE_LOCK[2][site].fetch_add(since.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl HostHeap {
    /// The queue of textures picked by index, locked by place `site`
    /// (`super::queue_site`); the lock taken, a wait for it, and how long
    /// the places that hold it for many slots held it are counted
    /// (`super::LOCK_WAITS`, `super::QUEUE_LOCK`).
    fn queue(&self, site: usize) -> QueueGuard<'_> {
        use super::queue_site::{DUE, MADE_DUE, STALE};
        use std::sync::atomic::Ordering::Relaxed;
        let queue = match self.textures.try_lock() {
            Ok(queue) => queue,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let started = std::time::Instant::now();
                let queue = self.textures.lock().unwrap_or_else(|e| e.into_inner());
                super::QUEUE_LOCK[1][site].fetch_add(super::waited(0, started), Relaxed);
                queue
            }
        };
        super::QUEUE_LOCK[0][site].fetch_add(1, Relaxed);
        let held = matches!(site, DUE | MADE_DUE | STALE).then(|| (site, std::time::Instant::now()));
        QueueGuard { queue, held }
    }

    /// Whether the queue holds title slot `index`, by its marks
    /// ([`QueueMarks`]), without its lock; `None`: ask the queue (the marks
    /// are not used, or do not reach the slot).
    fn queued(&self, index: u32) -> Option<bool> {
        self.marks.get(index).map(|write| write != 0)
    }

    /// `n` consecutive free dynamic slots (view heaps only), taken until
    /// [`HostHeap::release`]: the first's index.
    pub(crate) fn dynamic(&self, n: u32) -> Option<u32> {
        self.dynamic_inner(n, true)
    }

    /// Opportunistic dynamic slab allocation that returns `None` quietly when
    /// no contiguous `n`-slot run is available (callers fall back to exact `n`).
    pub(crate) fn dynamic_quiet(&self, n: u32) -> Option<u32> {
        self.dynamic_inner(n, false)
    }

    fn dynamic_inner(&self, n: u32, warn_on_empty: bool) -> Option<u32> {
        if self.sampler || n == 0 || n > self.dynamic {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::DynamicAsked, 1);
        let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let Some(first) = slots.alloc(n) else {
            drop(slots);
            if warn_on_empty {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| tracing::warn!(n, "no free dynamic descriptor slots: a table is not made"));
            }
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::DynamicRefused, 1);
                add(C::DynamicNs, started.elapsed().as_nanos() as u64);
            }
            return None;
        };
        self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
        drop(slots);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::DynamicNs, started.elapsed().as_nanos() as u64);
        Some(self.count + first)
    }

    /// Allocates one long-lived dynamic slot from the tail of the pool so
    /// persistent entries (`shared_root_srvs`, `shared_null_raw`) never
    /// fragment contiguous `TLS_DYNAMIC_SLAB` runs in the main ring.
    fn dynamic_back(&self) -> Option<u32> {
        if self.sampler || self.dynamic == 0 {
            return None;
        }
        let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let first = slots.alloc_back()?;
        self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
        Some(self.count + first)
    }

    /// The title slots this heap has host slots for; fewer than the title's
    /// when the host caps its size.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// The GPU address of the table of element strides by title slot (view
    /// heaps).
    pub(crate) fn strides_gpu(&self) -> Option<u64> {
        self.strides.as_ref().map(|s| s.1)
    }

    /// The table's buffer, for a list to hold.
    pub(crate) fn strides_buffer(&self) -> Option<&ID3D12Resource> {
        self.strides.as_ref().map(|s| &s.0)
    }

    /// Up to `max` title slots whose texture view is due at `frame`, each
    /// with its write number, in the order to serve them
    /// ([`TextureQueue::due`]), and the queue's counts
    /// ([`TextureQueue::census`]).
    #[cfg(test)]
    pub(crate) fn texture_slots_due(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, [u64; 6]) {
        let (order, _, census) = self.texture_slots_due_known(frame, max);
        (order, census)
    }

    /// Up to `max` title slots whose texture view is due at `frame`, each
    /// with its write number, in the order to serve them
    /// ([`TextureQueue::due`]); beside each slot what
    /// [`TextureQueue::checked`] said of it then, read in the same take of
    /// the lock (the pass asked it slot by slot, under the lock each time);
    /// and the queue's counts ([`TextureQueue::census`]).
    pub(crate) fn texture_slots_due_known(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, Vec<Option<Checked>>, [u64; 6]) {
        let (order, known, _, census) = self.texture_slots_due_known_fresh(frame, max);
        (order, known, census)
    }

    /// Like [`Self::texture_slots_due_known`], also returning the exact range
    /// inside `order` of genuinely brand-new `fresh` slots (excluding `Away`
    /// retries whose memory was previously unmapped).
    pub(crate) fn texture_slots_due_known_fresh(
        &self,
        frame: u64,
        max: usize,
    ) -> (Vec<(u32, u64)>, Vec<Option<Checked>>, std::ops::Range<usize>, [u64; 6]) {
        if max == 0 {
            let census = self.queue(super::queue_site::DUE).census(frame);
            return (Vec::new(), Vec::new(), 0..0, census);
        }
        let hints = self.due_hints.each_ref().map(|h| h.load(Ordering::Relaxed));
        let mut due = Due::with_capacity(hints[0], hints[1], hints[2]);
        let census = {
            let textures = self.queue(super::queue_site::DUE);
            textures.collect_due_and_census(frame, &mut due)
        };
        let next_hint = |n: usize| if n == 0 { 0 } else { n.saturating_add((n >> 3).max(16)) };
        self.due_hints[0].store(next_hint(due.again.len() + due.away.len()), Ordering::Relaxed);
        self.due_hints[1].store(next_hint(due.fresh.len()), Ordering::Relaxed);
        self.due_hints[2].store(next_hint(due.checked.len()), Ordering::Relaxed);
        let (order, known, fresh_range) = due.ordered_with_fresh(max);
        (order, known, fresh_range, census)
    }

    /// The write of the entry the queue holds for title slot `index`, by its
    /// marks (0: none; [`QueueMarks`]); `None`: not known so (ask the queue).
    pub(crate) fn texture_slot_write(&self, index: u32) -> Option<u64> {
        self.marks.get(index)
    }

    /// A due snapshot may outlive both another pass and a mapping change.
    /// Check the current write, fingerprint and due time after claiming it.
    pub(crate) fn claim_texture_recheck(
        &self,
        index: u32,
        write: u64,
        frame: u64,
        expected: Checked,
    ) -> Option<TextureRecheck<'_>> {
        if !self.checking.lock().unwrap_or_else(|e| e.into_inner()).insert(index) {
            return None;
        }
        let claim = TextureRecheck { checking: &self.checking, index };
        let textures = self.queue(super::queue_site::DUE);
        // (Through `entry`, which also finds it with `VICTORY_DUE_INDEX=1`.)
        let entry = textures.entry(index).filter(|e| e.write == write)?;
        let current = entry.due <= frame && textures.checked(index) == Some(expected);
        drop(textures);
        current.then_some(claim)
    }

    /// What the pass found of slots it took, each with the write it was
    /// handed and the frame it was found in, told under one take of the
    /// lock, as [`HostHeap::texture_slot_done`], `_recheck`, `_later` and
    /// `_held` tell it one at a time. Leaves `told` empty.
    pub(crate) fn texture_slots_told(&self, told: &mut Vec<(u32, u64, u64, Told)>) {
        if told.is_empty() {
            return;
        }
        let mut textures = self.queue(super::queue_site::TELL);
        for (index, write, frame, what) in told.drain(..) {
            match what {
                Told::Done(again) => {
                    textures.note_served(index, write, frame);
                    match again {
                        Some((due, mapped)) => textures.partly(index, write, due, mapped),
                        None => textures.done(index, write),
                    }
                }
                Told::Recheck(due, at, print, looks, uploaded) => {
                    textures.note_served(index, write, frame);
                    textures.recheck(index, write, due, at, print, looks, uploaded);
                }
                Told::Later(at, most) => textures.later(index, write, at, most),
                Told::Held(due) => textures.hold(index, write, due),
            }
        }
    }

    /// A number that changes when a slot is written or made due anew, and
    /// whether memory was noted since this heap's pass last took the notes.
    pub(crate) fn texture_news(&self) -> (u64, bool) {
        let writes = self.marks.writes();
        let noted = |ranges: &Mutex<Vec<(u64, u64)>>| !ranges.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        // This heap's cursor, then the history under one lock in that order
        // (`refresh_remapped` does the same): a range another heap took is
        // still news here.
        let cursor = *self.remap_cursor.lock().unwrap_or_else(|e| e.into_inner());
        let remapped = {
            let history = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
            history.latest != cursor
        };
        (writes, remapped || noted(&PAGE_WRITTEN) || noted(&BAKE_PAGE_WRITTEN))
    }

    /// Every title slot of the queue that is due at `frame`, and whether
    /// it was uploaded before (in part, or whole and waiting for another
    /// look): for the card accounting line
    /// (`crate::resource::card_accounting`).
    pub(crate) fn texture_slots_all_due(&self, frame: u64) -> Vec<(u32, bool)> {
        let mut out = self.queue(super::queue_site::OTHER).all_due(frame);
        out.sort_unstable_by_key(|&(index, _)| index);
        out
    }

    /// The texture view of title slot `index` (as handed out with `write`)
    /// was brought up to date: due again from frame `again` (uploaded with
    /// that many bytes of its memory there, not all), or not until the
    /// slot is written again.
    #[cfg(test)]
    pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
        let mut textures = self.queue(super::queue_site::TELL);
        textures.note_served(index, write, crate::frame::current());
        match again {
            Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
            None => textures.done(index, write),
        }
    }

    /// Title slot `index` was uploaded whole: see [`TextureQueue::recheck`].
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn texture_slot_recheck(
        &self,
        index: u32,
        write: u64,
        due: u64,
        at: (u64, u64),
        print: u64,
        looks: u8,
        uploaded: u64,
    ) {
        let mut textures = self.queue(super::queue_site::TELL);
        textures.note_served(index, write, crate::frame::current());
        textures.recheck(index, write, due, at, print, looks, uploaded);
    }

    /// See [`TextureQueue::checked`].
    pub(crate) fn texture_slot_checked(&self, index: u32) -> Option<(u64, u64, u64, u8, u64)> {
        self.queue(super::queue_site::TELL).checked(index)
    }

    /// Nothing to upload at title slot `index` now (its memory is not
    /// mapped, or no more of it than before): looked at again after 1, 2,
    /// 4, ... frames, at most `most`.
    #[cfg(test)]
    pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) {
        let mut textures = self.queue(super::queue_site::TELL);
        textures.later(index, write, frame, most);
    }

    /// See [`TextureQueue::hold`].
    #[cfg(test)]
    pub(crate) fn texture_slot_held(&self, index: u32, write: u64, due: u64) {
        self.queue(super::queue_site::TELL).hold(index, write, due);
    }

    /// See [`TextureQueue::room`].
    pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
        if !self.marks.has_held() {
            return 0;
        }
        self.queue(super::queue_site::MADE_DUE).room(frame)
    }

    /// Bytes of title slot `index`'s memory that were mapped when it was
    /// last uploaded in part (0: not uploaded, or whole).
    pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
        self.queue(super::queue_site::TELL).mapped(index)
    }

    /// Takes the ranges of title memory the runtime mapped, unmapped or
    /// wrote since the last call ([`remapped`]) and makes the slots whose
    /// placed texture lies there due from the next frame (by when a write
    /// under way has landed): memory that arrived is uploaded, memory that
    /// went makes the slot null ([`HostHeap::texture_slot_gone`]), and a
    /// texture streamed into the place of another of the same description
    /// is uploaded although no descriptor says so. Slots tables read are
    /// left to their draws. A heap that lags behind the retained ranges
    /// rescans its placed slots once. Returns how many slots it made due.
    pub(crate) fn texture_slots_remapped(&self, frame: u64) -> usize {
        self.texture_slots_page_written(frame);
        self.refresh_remapped(&REMAPPED, frame)
    }

    fn refresh_remapped(&self, history: &Mutex<RemapQueue>, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let mut cursor = self.remap_cursor.lock().unwrap_or_else(|e| e.into_inner());
        let (latest, mut ranges) = {
            let mut remapped = history.lock().unwrap_or_else(|e| e.into_inner());
            if remapped.latest == *cursor {
                return 0;
            }
            (remapped.latest, remapped.snapshot(*cursor))
        };
        // The history coalesces pages mapped one after the other, but what a
        // heap takes can still touch or overlap: one lookup each.
        if let Some(ranges) = ranges.as_mut() {
            join(ranges);
        }
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ranges) = ranges {
                ranges.into_iter().flat_map(|(start, end)| placed.slots_in(start, end)).collect()
            } else {
                placed.by_slot.keys().copied().collect()
            }
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        *cursor = latest;
        if slots.is_empty() {
            return 0;
        }
        let mut gone = self.gone_slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut textures = self.queue(super::queue_site::MADE_DUE);
        for &slot in &slots {
            if !gone.is_empty() && gone.remove(&slot) {
                textures.changed_soon(slot, frame, frame + 1);
                GONE_NEUTRAL[1].fetch_add(1, Relaxed);
            } else {
                textures.changed(slot, frame, frame + 1);
            }
        }
        drop(gone);
        STALE[3].fetch_add(slots.len() as u64, Relaxed);
        slots.len()
    }

    /// Makes the slots of the textures filled with less than was mapped
    /// ([`read_short`]) due from the next frame on. Returns how many.
    pub(crate) fn texture_slots_short(&self, frame: u64) -> usize {
        if self.sampler {
            return 0;
        }
        let starts = std::mem::take(&mut SHORT.lock().unwrap_or_else(|e| e.into_inner()).0);
        if starts.is_empty() {
            return 0;
        }
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        if slots.is_empty() {
            return 0;
        }
        let mut textures = self.queue(super::queue_site::MADE_DUE);
        for &slot in &slots {
            textures.changed(slot, frame, frame + 1);
        }
        slots.len()
    }

    /// Takes the ranges of title memory written behind the guards' back
    /// since the last call ([`page_written`]) and finds the slots whose
    /// placed texture holds bytes of them ([`Spans::slots_holding`]). A
    /// slot whose texture was uploaded before the write shows the bytes
    /// from before: with `VICTORY_PAGE_WRITES` (`crate::watch::page_writes`,
    /// bit 2) it is due again [`PAGE_WRITE_AFTER`] frames on, as memory
    /// mapped under it would make it ([`HostHeap::texture_slots_remapped`]);
    /// its host copy exists, so the upload needs no room on the card. A
    /// slot still waiting for its first upload is left as it is: that
    /// upload takes the bytes that are there by then. Slots tables read
    /// are left to their draws. Counted either way; returns how many slots
    /// it made due.
    fn texture_slots_page_written(&self, frame: u64) -> usize {
        let ranges = std::mem::take(&mut *PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
        if ranges.is_empty() {
            return 0;
        }
        let due = crate::watch::page_writes() & 2 != 0;
        let made_due = self.slots_written_under(&ranges, frame, due)[2];
        if !due {
            let mut kept = BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend(ranges);
            if kept.len() > 256 {
                join(&mut kept);
                const MOST: usize = 1 << 14;
                if kept.len() > MOST {
                    let drop_n = kept.len() - MOST;
                    kept.drain(..drop_n);
                }
            }
        }
        made_due
    }

    /// Wakes uploaded placed-texture slots touched by recent physical-page
    /// writes (DirectStorage completions) immediately (`due = frame`) right
    /// before a one-shot ped/decoration bake draw.
    pub(crate) fn texture_slots_bake_written(&self, frame: u64) -> usize {
        let mut ranges = std::mem::take(&mut *BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
        if ranges.is_empty() {
            return 0;
        }
        join(&mut ranges);
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
        };
        if slots.is_empty() {
            return 0;
        }
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        if slots.is_empty() {
            return 0;
        }
        let mut textures = self.queue(super::queue_site::MADE_DUE);
        slots.retain(|&slot| textures.was_uploaded(slot));
        for &slot in &slots {
            textures.changed(slot, frame, frame);
        }
        slots.len()
    }

    /// [`HostHeap::texture_slots_page_written`] for `ranges` (start, end):
    /// the slots that held bytes of them, those of them uploaded before,
    /// and those made due (the latter, if `due`).
    fn slots_written_under(&self, ranges: &[(u64, u64)], frame: u64, due: bool) -> [usize; 3] {
        use std::sync::atomic::Ordering::Relaxed;
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let held = slots.len();
        if held == 0 {
            return [0, 0, 0];
        }
        let mut textures = self.queue(super::queue_site::MADE_DUE);
        // Uploaded before: out of the queue, or in it after an upload (in
        // part, or whole and being looked at again).
        slots.retain(|&slot| textures.was_uploaded(slot));
        PAGE_WRITES[2].fetch_add(held as u64, Relaxed);
        PAGE_WRITES[3].fetch_add(slots.len() as u64, Relaxed);
        if !due {
            return [held, slots.len(), 0];
        }
        for &slot in &slots {
            textures.changed(slot, frame, frame + PAGE_WRITE_AFTER);
        }
        [held, slots.len(), slots.len()]
    }

    /// Whether host slot `index` is made from the very record the title
    /// has at `handle` now. Its host texture then exists (a slot keeps what
    /// it views), so bringing that texture up to date takes no memory of
    /// the card.
    pub(crate) fn texture_slot_made_from(&self, index: u32, handle: u64) -> bool {
        if index >= self.count {
            return false;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let key = u64::from(generation) << 32 | u64::from(i);
        if tag != VIEW_TAG {
            return false;
        }
        // And the slot holds a host resource: a slot is also noted as made
        // from a view the host could not make (`make` gave nothing, the
        // slot is null and keeps nothing). The host copy of such a
        // texture is held by no slot, may have been let go, and would be
        // made anew here, with the card full.
        if key == 0 || self.made.get(index) != Some(key) {
            return false;
        }
        let _made = self.made.lock(index);
        self.made.get(index) == Some(key) && self.kept_in(index).is_some()
    }

    /// Levels on demand (`crate::tiles`): makes again the host slots of the
    /// placed textures whose first level with memory changed since the
    /// last call ([`levels_changed`]), each from the view it was made
    /// from, so that it shows the texture from that level ([`make`]). Only
    /// slots that are made; a slot draws read through a table is made by
    /// its draw. Returns how many it made.
    /// shortcut: the starts are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    /// Levels on demand (`crate::tiles`): the card has room, so the slots
    /// of up to [`Self::WAITING_A_PASS`] placed textures whose upload left
    /// a held level without tiles at least a second ago
    /// ([`levels_waiting`]) are due again from the next frame, as memory
    /// mapped under them would make them
    /// ([`HostHeap::texture_slots_remapped`]): the upload then gives the
    /// level its tiles. To be called only while the card has room: without
    /// it the upload would give nothing again. Slots tables read are left
    /// to their draws (`texture.rs` `upload` asks again for those). Returns
    /// how many slots it made due.
    /// shortcut: kept in one place for all heaps, as the starts below.
    pub(crate) fn texture_slots_waiting(&self, frame: u64) -> usize {
        if self.sampler {
            return 0;
        }
        let starts: Vec<u64> = {
            let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            if waiting.is_empty() {
                return 0;
            }
            let starts: Vec<u64> = waiting
                .iter()
                .filter(|&(_, &since)| crate::host::long_ago(since, 1000, 2))
                .map(|(&start, _)| start)
                .take(Self::WAITING_A_PASS)
                .collect();
            for start in &starts {
                waiting.remove(start);
            }
            starts
        };
        if starts.is_empty() {
            return 0;
        }
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        if slots.is_empty() {
            return 0;
        }
        let mut textures = self.queue(super::queue_site::MADE_DUE);
        for &slot in &slots {
            textures.changed(slot, frame, frame + 1);
        }
        crate::tiles::STATS[10].fetch_add(slots.len() as u64, std::sync::atomic::Ordering::Relaxed);
        slots.len()
    }

    /// Textures a pass asks again for their levels
    /// ([`HostHeap::texture_slots_waiting`]): the first ones given tiles
    /// may take the room the others were asked for, and an upload that
    /// gives nothing is a whole texture staged and copied for nothing.
    const WAITING_A_PASS: usize = 128;

    pub(crate) fn texture_views_remade(&self) -> usize {
        if self.sampler {
            return 0;
        }
        {
            let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
            if !after.is_empty() {
                let finished = crate::host::submissions().1;
                let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
                after.retain(|&(at, start)| {
                    if at <= finished {
                        now.push(start);
                    }
                    at > finished
                });
            }
        }
        let starts = std::mem::take(&mut *RESHOWN.lock().unwrap_or_else(|e| e.into_inner()));
        if starts.is_empty() {
            return 0;
        }
        let slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
        };
        let mut remade = 0;
        for slot in slots {
            let _made = self.made.lock(slot);
            let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
                continue;
            };
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                continue;
            };
            if let Some(kept) = make(&view, self.at(slot)) {
                self.put(slot);
                self.keep(slot, kept);
                remade += 1;
            }
        }
        remade
    }

    /// The memory of the texture title slot `index` views is not mapped
    /// (any more): a host slot made from it becomes null again, so that
    /// the host copy can be let go (`crate::resource::let_go_idle`; a slot
    /// keeps what it views). True if the slot was made.
    ///
    /// Not at the first look: a title that moves a texture in its streaming
    /// memory unmaps it before it maps it again, and what was shown went
    /// black for the pictures in between (session play-1125-0127: faces,
    /// books, posters and sleeves for 0.3 to 2 s). Only when it is still
    /// away `AWAY_MS` after it was first found away
    /// (`VICTORY_TEXTURE_AWAY_MS`; 0: at once, as before).
    pub(crate) fn texture_slot_gone(&self, index: u32) -> bool {
        const AWAY_MS: u64 = 3000;
        static WAIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let wait = *WAIT.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_AWAY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(AWAY_MS)
        });
        let _made = self.made.lock(index);
        let Some(key) = self.made.get(index).filter(|&key| key != 0) else {
            return false;
        };
        let now = crate::host::now_ms();
        {
            let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
            match away.get(&index) {
                Some(&(was, since)) if was == key && now.saturating_sub(since) < wait => return false,
                Some(&(was, _)) if was == key => {
                    away.remove(&index);
                }
                _ if wait == 0 => {}
                _ => {
                    away.insert(index, (key, now));
                    return false;
                }
            }
        }
        self.unmake_neutral(index);
        self.gone_slots.lock().unwrap_or_else(|e| e.into_inner()).insert(index);
        GONE_NEUTRAL[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        STALE[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Whether host slot `index` shows the placed texture the title's record
    /// at `handle` views, by an earlier view of it.
    pub(crate) fn texture_slot_shows_other(&self, index: u32, handle: u64) -> bool {
        let key = record_key(handle);
        let Some(shown) = self.made.get(index) else {
            return false;
        };
        if key == 0 || shown == 0 || shown == key {
            return false;
        }
        let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
        matches!((view(shown), view(key)), (Some(a), Some(b)) if same_placed_texture(&a, &b))
    }

    /// Slot `index` is made from the record at `handle` (what it is now)
    /// when `list`, which holds the upload of what that view shows, has run:
    /// until then it shows what it showed. (Made at once, the frames on the
    /// card read the new view before its levels were filled.)
    pub(crate) fn texture_slot_flip(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        self.flip(list, index, handle, None);
    }

    /// The same of a slot that shows nothing of the texture the record at
    /// `handle` views, or something else: until then it shows the neutral
    /// texture ([`show_after`]).
    pub(crate) fn texture_slot_show_after(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        if self.show_later(index, handle) {
            self.flip(list, index, handle, Some(crate::frame::current()));
        }
    }

    /// What slot `index` shows until the texture the record at `handle` views
    /// is shown. False: it shows it, or there is none.
    fn show_later(&self, index: u32, handle: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let key = record_key(handle);
        let view = view_at(key as u32, (key >> 32) as u32);
        let (true, Some(view)) = (key != 0, view) else {
            return false;
        };
        let stale = {
            let _made = self.made.lock(index);
            let Some(shown) = self.made.get(index) else {
                return false;
            };
            if shown == key {
                return false;
            }
            // (As `mirror`.)
            let stale = self.note_buffer(index, Some(&view), true);
            let old = view_at(shown as u32, (shown >> 32) as u32);
            let kept = old.is_some_and(|old| kept_meanwhile(&old, &view));
            if shown == 0 || !kept {
                #[cfg(feature = "diagnostics")]
                note_before(index, shown, "neutral");
                self.quick_is(index, 0);
                self.made.set(index, 0);
                let kept = neutral_for(&view, self.at(index));
                self.put(index);
                self.clear_twin(index);
                LATE[3].fetch_add(u64::from(kept.is_some()), Relaxed);
                self.keep(index, kept);
            }
            stale
        };
        self.unmake_stale(index, stale);
        true
    }

    /// [`HostHeap::texture_slot_show_after`] of a texture whose upload `job`
    /// makes: shown when that has run.
    pub(crate) fn texture_slot_show_ahead(&self, job: &crate::texture::ahead::Job, index: u32, handle: u64) {
        if !self.show_later(index, handle) {
            return;
        }
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let late = Some(crate::frame::current());
        job.then(move || {
            let flip = Flip { after: 0, heap, index, handle, key, late };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// Lock-free check whether host slot `index` is already materialized and
    /// published for record key `(generation << 32) | i`.
    #[inline]
    pub(crate) fn is_quick_key(&self, index: u32, key: u64) -> bool {
        key != 0
            && self
                .quick
                .get(index as usize)
                .is_some_and(|k| k.load(std::sync::atomic::Ordering::Acquire) == key)
    }

    /// [`HostHeap::mirror`] of a slot whose table a draw read: a texture made
    /// a moment ago is shown after the draw's list ([`show_after`]; the draw
    /// reads the table's dynamic slots).
    pub(crate) fn mirror_after(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        // Lock-free fast path: when `quick[index]` already matches the record
        // at `handle`, `mirror` would only lock `VIEW_SHARDS` to clone and drop
        // `View`, and `show_after` is already satisfied.
        if index < self.count
            && let Some([_, i, generation]) = super::record_at(handle)
        {
            let key = u64::from(generation) << 32 | u64::from(i);
            if self.is_quick_key(index, key) {
                return;
            }
        }
        if show_after()
            && !crate::texture::BAKING.get()
            && index < self.count
            && !self.texture_slot_made_from(index, handle)
            && let Some(view) = super::view(handle)
            && let Some(View::Shader(resource, _)) = placed_texture(&view).or(Some(view))
            && crate::resource::buffer_bytes(resource as crate::object::This).is_none()
            && crate::resource::host_resource(resource as crate::object::This).is_some_and(crate::pool::fresh)
            && !crate::texture::ahead::there(resource as crate::object::This)
        {
            return self.texture_slot_show_after(list, index, handle);
        }
        self.mirror(index, handle, true);
    }

    fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, late: Option<u64>) {
        use std::sync::atomic::Ordering::{Relaxed, Release};
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let id = NEXT_PENDING_FLIP.fetch_add(1, Relaxed);
        let origin = (std::ptr::from_ref(list) as usize, list.epoch());
        {
            let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            pending.push(PendingListFlip {
                id,
                origin,
                flip: Flip { after: 0, heap, index, handle, key, late },
            });
            PENDING_LIST_COUNT.store(pending.len(), Release);
        }
        struct PendingGuard(u64);
        impl PendingGuard {
            fn id(&self) -> u64 {
                self.0
            }
        }
        impl Drop for PendingGuard {
            fn drop(&mut self) {
                remove_pending_list_flip(self.0);
            }
        }
        let guard = PendingGuard(id);
        list.defer_host(move || {
            // Call a `&self` method so Rust 2021+ moves the whole `guard`
            // into this closure rather than copying `guard.0` and dropping
            // `guard` immediately at the end of `flip()`.
            let Some(mut flip) = take_pending_list_flip(guard.id()) else {
                return;
            };
            flip.after = crate::host::submissions().0;
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// Whether any deferred slot flip or view remake for this heap (optionally
    /// restricted to `only_slots`) requires settling in-flight GPU submissions
    /// before exposing real textures to a one-shot decoration bake draw.
    pub(crate) fn needs_gpu_settle_for_bake_slots(&self, only_slots: Option<&[u32]>) -> bool {
        let own = std::ptr::from_ref(self) as usize;
        let finished = crate::host::submissions().1;
        if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) > 0 {
            let pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if pending
                .iter()
                .any(|p| p.flip.heap == own && only_slots.is_none_or(|s| s.contains(&p.flip.index)))
            {
                return true;
            }
        }
        {
            let flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if flips.iter().any(|f| {
                f.heap == own
                    && f.after > finished
                    && only_slots.is_none_or(|s| s.contains(&f.index))
            }) {
                return true;
            }
        }
        let after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slots) = only_slots else {
            return after.iter().any(|&(at, _)| at > finished);
        };
        if !after.iter().any(|&(at, _)| at > finished) {
            return false;
        }
        let starts: Vec<u64> = after
            .iter()
            .filter(|&&(at, _)| at > finished)
            .map(|&(_, start)| start)
            .collect();
        drop(after);
        let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
        starts
            .into_iter()
            .any(|start| placed.slots_at(start).into_iter().any(|idx| slots.contains(&idx)))
    }

    /// Drains deferred flips still sitting in unsubmitted command lists for
    /// this heap (optionally restricted to `only_slots`) so a decoration bake
    /// can mirror them out of `neutral()`. Entries that cannot be promoted yet
    /// must be returned via [`HostHeap::restore_pending_list_flip`].
    pub(crate) fn take_pending_list_flips_for_slots(
        &self,
        only_slots: Option<&[u32]>,
    ) -> Vec<PendingListFlip> {
        Self::take_pending_list_flips_for_heap(std::ptr::from_ref(self) as usize, only_slots)
    }

    /// Re-queues an unpromoted deferred flip drained by
    /// [`HostHeap::take_pending_list_flips`] so its originating command list
    /// still flips it out of `neutral()` once submitted.
    pub(crate) fn restore_pending_list_flip(&self, item: PendingListFlip) {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.push(item);
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }

    /// Extracts deferred flips belonging to `own` (and optionally restricted to
    /// `only_slots`) from `PENDING_LIST_FLIPS`.
    fn take_pending_list_flips_for_heap(
        own: usize,
        only_slots: Option<&[u32]>,
    ) -> Vec<PendingListFlip> {
        if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        let (mine, rest): (Vec<PendingListFlip>, Vec<PendingListFlip>) = pending
            .drain(..)
            .partition(|p| p.flip.heap == own && only_slots.is_none_or(|s| s.contains(&p.flip.index)));
        *pending = rest;
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
        mine
    }

    /// Whether title descriptor slot `handle` still holds record `key`.
    pub(crate) fn slot_still_at(&self, handle: u64, key: u64) -> bool {
        key != 0 && record_key(handle) == key
    }

    /// Looks up `(view, key)` for slot `index` prior to a synchronous bake
    /// upload without replacing its current host descriptor with `neutral()`;
    /// [`HostHeap::publish_uploaded_slot`] exposes the real descriptor and
    /// updates `Spans`/stride tracking once the GPU copy finishes.
    pub(crate) fn prepare_bake_slot(&self, index: u32, handle: u64) -> Option<(View, u64)> {
        if index >= self.count {
            return None;
        }
        let key = record_key(handle);
        let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten()?;
        Some((view, key))
    }

    /// Exposes the real host descriptor for slot `index` after its synchronous
    /// bake upload has completed on the GPU, updating `Spans`/stride tracking
    /// without re-queuing the slot in `TextureQueue`.
    pub(crate) fn publish_uploaded_slot(&self, index: u32, handle: u64, key: u64) -> bool {
        if index >= self.count || key == 0 {
            return false;
        }
        let (published, stale) = {
            let _made = self.made.lock(index);
            if self.made.get(index) == Some(key) {
                return false;
            }
            if record_key(handle) != key {
                return false;
            }
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                return false;
            };
            let stale = self.note_buffer(index, Some(&view), true);
            if let Some(kept) = make(&view, self.at(index)) {
                self.put(index);
                self.quick_is(index, 0);
                self.clear_twin(index);
                self.made.set(index, key);
                if !self.sampler {
                    self.write_stride(index, view_stride_word(&view));
                }
                self.write_view_address(index, view_address(&view).unwrap_or(0));
                self.keep(index, kept);
                self.note_tlas_slot(index, tlas_view_va(&view));
                self.quick_is(index, key);
                (true, stale)
            } else {
                (false, stale)
            }
        };
        self.unmake_stale(index, stale);
        published
    }

    /// Makes the slots whose new view's upload has run
    /// ([`HostHeap::texture_slot_flip`]); returns how many.
    pub(crate) fn texture_slots_flip(&self) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let finished = crate::host::submissions().1;
        let ready: Vec<Flip> = {
            let mut flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if flips.is_empty() {
                return 0;
            }
            let own = std::ptr::from_ref(self) as usize;
            let (ready, wait): (Vec<Flip>, Vec<Flip>) =
                flips.drain(..).partition(|f| f.after <= finished && f.heap == own);
            *flips = wait;
            ready
        };
        // Held back by `show_new_later`: no longer once flipped.
        {
            let mut pending = NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.is_empty() {
                for f in &ready {
                    pending.remove(&(f.heap, f.index, f.key));
                }
            }
        }
        let mut flipped = 0;
        let mut late_flipped = 0;
        for f in ready {
            let _made = self.made.lock(f.index);
            let Some(shown) = self.made.get(f.index) else {
                continue;
            };
            if shown == f.key {
                continue;
            }
            // Written again since, or made null: that write is in the queue.
            // (A slot shown late is null until now.)
            let view = view_at(f.key as u32, (f.key >> 32) as u32);
            let there = shown != 0 || f.late.is_some();
            let (true, true, Some(view)) = (f.key != 0 && record_key(f.handle) == f.key, there, view) else {
                FLIPPED[1].fetch_add(1, Relaxed);
                LATE[4].fetch_add(u64::from(f.late.is_some()), Relaxed);
                continue;
            };
            // Its memory went meanwhile: the texture pass finds that.
            if f.late.is_some()
                && let View::Placed(_, resource, desc) = &view
            {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    LATE[4].fetch_add(1, Relaxed);
                    continue;
                }
            }
            if let Some(kept) = make(&view, self.at(f.index)) {
                #[cfg(feature = "diagnostics")]
                note_before(f.index, shown, if f.late.is_some() { "shown after its upload" } else { "flip" });
                self.put(f.index);
                #[cfg(feature = "diagnostics")]
                let was = shown;
                self.quick_is(f.index, 0);
                self.clear_twin(f.index);
                self.made.set(f.index, f.key);
                if !self.sampler {
                    self.write_stride(f.index, view_stride_word(&view));
                }
                self.write_view_address(f.index, view_address(&view).unwrap_or(0));
                self.keep(f.index, kept);
                self.note_tlas_slot(f.index, tlas_view_va(&view));
                self.quick_is(f.index, f.key);
                #[cfg(feature = "diagnostics")]
                if f.late.is_some() && was != 0 {
                    same_bytes(was, f.key);
                }
                if let Some(since) = f.late {
                    late_flipped += 1;
                    let frames = crate::frame::current().saturating_sub(since);
                    let n = LATE[0].fetch_add(1, Relaxed) + 1;
                    let all = LATE[1].fetch_add(frames, Relaxed) + frames;
                    let most = LATE[2].fetch_max(frames, Relaxed).max(frames);
                    if n == 1 || n.is_multiple_of(5000) {
                        tracing::info!(
                            "slots shown after their texture's upload (VICTORY_SHOW_AFTER=1), since the start: {n}, {:.2} frames after they were asked for, the longest {most}; the neutral texture meanwhile in {}; {} not shown any more by then",
                            all as f64 / n as f64,
                            LATE[3].load(Relaxed),
                            LATE[4].load(Relaxed)
                        );
                    }
                } else {
                    flipped += 1;
                }
            }
        }
        FLIPPED[0].fetch_add(flipped as u64, Relaxed);
        flipped + late_flipped
    }

    /// For `crate::resource::slot_evict` (`VICTORY_SLOT_EVICT=1`; memory
    /// stack by skornuta, skornuta/victory-memory-stack 57fb136, GPL-3.0):
    /// every slot (title or dynamic) showing one of the host textures `raws`
    /// (raw pointers), as (index, raw, whether letting it go is safe, whether
    /// a draw's table showed it after frame `cutoff`). Safe: a title slot a
    /// draw read through a table lately, which that draw makes again by
    /// itself (`HostHeap::mirror_after`). Slots only shaders pick by index
    /// (nothing would make them again) and dynamic ones (a list not yet
    /// reset) are not. The second answer is the slot's table stamp
    /// ([`seen_since`]): a texture a draw reads through a table every frame
    /// never asks for its host copy again, so its last use says nothing of
    /// that.
    pub(crate) fn slots_showing(
        &self,
        raws: &std::collections::HashSet<usize>,
        frame: u64,
        cutoff: u64,
    ) -> Vec<(u32, usize, bool, bool, bool)> {
        let mut found: Vec<(u32, usize, bool, bool, bool)> = self
            .kept
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                // (A lock to a slot: see `kept`.)
                let raw = {
                    let r = slot.lock().unwrap_or_else(|e| e.into_inner());
                    windows::core::Interface::as_raw(r.as_ref()?) as usize
                };
                raws.contains(&raw).then(|| {
                    let i = i as u32;
                    let title = i < self.count && !self.sampler;
                    let ok = title && tabled_out() && self.tabled_stamp(i) != 0;
                    // The fifth: a title slot shaders pick by index (no
                    // table showed it lately).
                    (i, raw, ok, seen_since(self.tabled_stamp(i), cutoff, frame), title && !ok)
                })
            })
            .collect();
        let mut dyn_hits = Vec::new();
        self.dynamic_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_any(raws, &mut dyn_hits);
        dyn_hits.sort_unstable();
        dyn_hits.dedup();
        for raw in dyn_hits {
            found.push((self.count, raw, false, false, false));
        }
        found
    }

    /// Title slot `index`, picked by index, was put back to null by slot
    /// eviction and a shader has read it since (`crate::sampled`): it is
    /// queued as a title write now is, so that the pass over textures
    /// picked by index makes its texture and the slot again.
    pub(crate) fn texture_slot_sampled_again(&self, index: u32) {
        let frame = crate::frame::current();
        self.bump_slot_state(index, true);
        self.queue(super::queue_site::WRITE).written(index, frame, 0, false);
    }

    /// Title slot `index` goes back to null at once, its host copy about to
    /// be let go by `crate::resource::slot_evict` (memory stack by skornuta,
    /// skornuta/victory-memory-stack 57fb136, GPL-3.0): as
    /// [`HostHeap::texture_slot_gone`] without its wait, for the copy is
    /// there and goes now. True if the slot was made; `None` if another
    /// thread holds the slot's lock, and nothing was done.
    ///
    /// Not waited for: the caller holds the table of textures
    /// (`crate::resource::textures`), and a thread making a slot takes that
    /// table under the slot's lock (`mirror_inner` -> `begun_before` ->
    /// `texture_at` -> `hand_out_resource`). Waiting here, the two waited for
    /// each other for ever: an RTX 5070 Ti froze in a drive three minutes in,
    /// twice (2026-11-28, `VICTORY_SAMPLED_EVICT=1`; the stacks of the second
    /// had `victory-submit` here and `victory-views-1` in `hand_out_resource`).
    /// A slot being made is in use, so it is not one to let go.
    pub(crate) fn texture_slot_evicted(&self, index: u32) -> Option<bool> {
        let _made = self.made.try_lock(index)?;
        if self.made.get(index).is_none_or(|key| key == 0) {
            return Some(false);
        }
        // (A wait of `texture_slot_gone` begun for this slot is over.)
        self.texture_slot_here(index);
        self.unmake(index);
        Some(true)
    }

    /// The memory of the texture title slot `index` views is there (again):
    /// see [`HostHeap::texture_slot_gone`].
    pub(crate) fn texture_slot_here(&self, index: u32) {
        let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
        if !away.is_empty() {
            away.remove(&index);
        }
    }

    /// Makes host slot `index` null again, as it is before its view is
    /// made: a null view of the kind it held. Under its lock ([`Made`]).
    fn unmake(&self, index: u32) {
        self.quick_is(index, 0);
        let Some(key) = self.made.get(index) else {
            return;
        };
        self.made.set(index, 0);
        if key == 0 {
            return;
        }
        let kept = match view_at(key as u32, (key >> 32) as u32) {
            Some(view) => neutral_for(&view, self.at(index)),
            None => {
                null_view(self.at(index));
                None
            }
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.keep(index, kept);
    }

    /// [`HostHeap::unmake`], but the slot shows the neutral texture (a 2D
    /// texture's or an array's; else a null view of its kind): what the pass
    /// shows while a texture's first upload runs, not black. Under its lock.
    fn unmake_neutral(&self, index: u32) {
        self.quick_is(index, 0);
        let Some(key) = self.made.get(index) else {
            return;
        };
        self.made.set(index, 0);
        if key == 0 {
            return;
        }
        let kept = match view_at(key as u32, (key >> 32) as u32) {
            Some(view) => neutral_for(&view, self.at(index)),
            None => {
                null_view(self.at(index));
                None
            }
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.keep(index, kept);
    }

    /// The slots [`HostHeap::note_buffer`] found stale for slot `index`, with
    /// what they were made from then, become null. None of their locks is
    /// held here; one made from another record meanwhile is left as it is.
    fn unmake_stale(&self, index: u32, stale: Vec<(u32, u64)>) {
        for (slot, key) in stale {
            if slot == index || key == 0 {
                continue;
            }
            let _made = self.made.lock(slot);
            if self.made.get(slot) == Some(key) {
                self.unmake(slot);
            }
        }
    }

    /// Title slot `index` is a table's ([`HostHeap::tabled`]). `read`: a
    /// draw read it through the table and brought what it views up to
    /// date, so the slot leaves the queue of textures picked by index; the
    /// caller makes the host slot in place ([`HostHeap::mirror`]), as the
    /// pass would have, for a shader that picks it by index all the same.
    pub(crate) fn texture_slot_tabled(&self, index: u32, read: bool) {
        self.tabled_in(index, read, crate::frame::current());
    }

    /// [`HostHeap::texture_slot_tabled`] in frame `frame`.
    fn tabled_in(&self, index: u32, read: bool, frame: u64) {
        self.tabled_in_as(index, read, frame, tabled_reread());
    }

    /// [`HostHeap::tabled_in`], with [`tabled_reread`] as `reread` says.
    fn tabled_in_as(&self, index: u32, read: bool, frame: u64, reread: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(stamp) = self.tabled.get(index as usize) else {
            return;
        };
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        let old = stamp.load(Relaxed);
        if !read {
            if old & !TABLED_READ != now {
                stamp.store(now, Relaxed);
            }
            return;
        }
        // Once per slot and frame: tables are read by every draw.
        if old != now | TABLED_READ {
            stamp.store(now | TABLED_READ, Relaxed);
            if tabled_out() {
                if self.slot_state_keeps(index) {
                    self.bump_slot_state(index, false);
                }
                // Not in the queue: nothing to take out.
                if self.queued(index) == Some(false) {
                    not_taken(super::queue_site::TABLE);
                    return;
                }
                let mut textures = self.queue(super::queue_site::TABLE);
                if textures.take_out(index) {
                    TABLED_WRITES[1].fetch_add(1, Relaxed);
                }
            }
        } else if tabled_out() && reread {
            if self.slot_state_keeps(index) {
                self.bump_slot_state(index, false);
            }
            if self.queued(index) == Some(true) {
                // Read again in the frame of its first read, and queued since
                // that read (the title wrote it again, due `TABLED_GRACE` frames
                // on): this draw brought it up to date too. Asked by the marks
                // alone (without them, every read would take the lock).
                let mut textures = self.queue(super::queue_site::TABLE);
                if textures.take_out(index) {
                    TABLED_WRITES[1].fetch_add(1, Relaxed);
                    TABLED_WRITES[2].fetch_add(1, Relaxed);
                }
            }
        }
    }

    /// Whether title slot `index` is in the queue of textures picked by
    /// index, by its marks ([`QueueMarks`]; false if they are not used).
    pub(crate) fn texture_slot_queued(&self, index: u32) -> bool {
        self.queued(index) == Some(true)
    }

    /// Whether title slot `index` was a table's within the last
    /// [`TABLED_FRAMES`] frames before `frame` (never, if such slots are
    /// to be queued as any other).
    fn tabled_lately(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        tabled_out() && stamp != 0 && u64::from(now.wrapping_sub(stamp)) <= TABLED_FRAMES
    }

    /// What `tabled` holds for title slot `index`; 0: never a table's.
    fn tabled_stamp(&self, index: u32) -> u32 {
        self.tabled
            .get(index as usize)
            .map_or(0, |s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The queue's part of a write of title slot `index` in `frame`:
    /// `texture`, whether it now holds a view of a texture the title may
    /// fill; `seen` as for [`HostHeap::note_buffer`].
    #[cfg(test)]
    fn queue_texture(&self, index: u32, texture: bool, seen: bool, frame: u64) {
        self.queue_texture_inner(index, texture, seen, frame, None);
    }

    fn slot_state_keeps(&self, index: u32) -> bool {
        self.slot_state
            .get(index as usize)
            .is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire) & 1 != 0)
    }

    fn bump_slot_state(&self, index: u32, keeps: bool) -> u32 {
        let Some(atom) = self.slot_state.get(index as usize) else {
            return u32::from(keeps);
        };
        let mut prev = atom.load(std::sync::atomic::Ordering::Relaxed);
        loop {
            let next = (prev.wrapping_add(2) & !1) | u32::from(keeps);
            match atom.compare_exchange_weak(
                prev,
                next,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => {
                    // Pairs with `QueueBatch::apply`'s `SeqCst` fence so Dekker ordering holds
                    // against `QueueMarks` `Release`/`Acquire` accesses under the mutex.
                    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                    return next;
                }
                Err(cur) => prev = cur,
            }
        }
    }

    fn queue_texture_inner(
        &self,
        index: u32,
        texture: bool,
        seen: bool,
        frame: u64,
        mut batch: Option<&mut QueueBatch>,
    ) {
        // If `batch` already buffers an earlier op for `index`, flush first so
        // `self.marks` and `self.queued` reflect that prior op before we decide.
        if let Some(batch) = batch.as_deref_mut()
            && batch.has_slot(index)
        {
            batch.flush(self);
        }
        let stamp = if tabled_out() { self.tabled_stamp(index) } else { 0 };
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        // A table's slot lately: the draw that reads it uploads its
        // texture, so its write waits for that draw.
        let lately = stamp != 0 && u64::from(now.wrapping_sub(stamp & !TABLED_READ)) <= TABLED_FRAMES;
        // Made now by a draw of this frame that read it through a table:
        // up to date.
        let read_now = seen && stamp == now | TABLED_READ;
        let keeps = texture && !read_now;
        // Nothing changes when a slot made (not written) is one the queue
        // holds: it stays as it is (`TextureQueue::written`); or when the
        // slot is to leave a queue that does not hold it. (A write always
        // changes the queue.)
        let unchanged_if_queued = match (keeps, seen) {
            (true, true) => Some(true),
            (true, false) => None,
            (false, _) => Some(false),
        };
        let slot_keeps_matches = self
            .slot_state
            .get(index as usize)
            .is_none_or(|a| (a.load(std::sync::atomic::Ordering::Acquire) & 1 != 0) == keeps);
        if slot_keeps_matches && unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
            not_taken(super::queue_site::WRITE);
            return;
        }
        let state = self.bump_slot_state(index, keeps);
        if unchanged_if_queued.is_some() && self.queued(index) == unchanged_if_queued {
            not_taken(super::queue_site::WRITE);
            return;
        }
        if let Some(batch) = batch {
            if keeps {
                let due = if lately && !seen {
                    TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    frame + TABLED_GRACE
                } else {
                    0
                };
                batch.push(self, QueueOp::Write { index, state, frame, due, seen });
                return;
            }
            // Capture the write number under the slot's `Made` lock so a
            // deferred removal can never clobber a newer concurrent write.
            match self.texture_slot_write(index) {
                Some(0) => {
                    not_taken(super::queue_site::WRITE);
                    return;
                }
                Some(write) => {
                    batch.push(self, QueueOp::RemoveIf { index, state, write, frame });
                    return;
                }
                None => {}
            }
        }
        let mut textures = self.queue(super::queue_site::WRITE);
        if keeps {
            let due = if lately && !seen {
                TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                frame + TABLED_GRACE
            } else {
                0
            };
            textures.written(index, frame, due, seen);
        } else {
            textures.remove(index);
        }
    }

    /// Title slot `index` lies in a table a draw reads or had made afresh:
    /// what it holds is the draw's to make ([`HostHeap::copied_tabled`]).
    pub(crate) fn slot_tabled(&self, index: u32) {
        self.tabled_in(index, false, crate::frame::current());
    }

    /// Batch counterpart of [`HostHeap::slot_tabled`] for a contiguous fresh
    /// table `[first, first + count)`, avoiding per-slot `frame::current()` and
    /// `tabled_reread()` lookups across 130K+ dynamic slots per frame. Skips
    /// dirtying `self.tabled` cache lines when the slot was already stamped
    /// within the last 4 frames (strictly inside `COPIED_FRAMES = 8` and
    /// `TABLED_FRAMES = 240`, while preserving exact current-frame `TABLED_READ`).
    pub(crate) fn mark_slots_tabled(&self, first: u32, count: u32, frame: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let start = first as usize;
        let end = start.saturating_add(count as usize).min(self.tabled.len());
        if start >= end {
            return;
        }
        // Fast thread-local skip cache matching the 4-frame stamp window below:
        // avoids 170K+ shared atomic loads per frame across 8 worker threads on
        // unchanged fresh-table spans.
        #[derive(Clone, Copy)]
        struct TabledSkip {
            heap_id: u64,
            first: u32,
            count: u32,
            bucket: u64,
        }
        thread_local! {
            static TABLED_SKIP_TLS: [std::cell::Cell<TabledSkip>; 512] =
                const { [const { std::cell::Cell::new(TabledSkip { heap_id: 0, first: 0, count: 0, bucket: u64::MAX }) }; 512] };
        }
        let bucket = frame >> 2;
        let slot_idx = ((first as usize).wrapping_mul(2654435761) >> 23) & 511;
        let hit = TABLED_SKIP_TLS.with(|arr| {
            let e = arr[slot_idx].get();
            e.heap_id == self.id && e.first == first && e.count == count && e.bucket == bucket
        });
        if hit {
            return;
        }
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        for stamp in &self.tabled[start..end] {
            let old = stamp.load(Relaxed);
            let old_f = old & !TABLED_READ;
            if old_f == 0 || (now.wrapping_sub(old_f) & !TABLED_READ) >= 4 {
                stamp.store(now, Relaxed);
            }
        }
        TABLED_SKIP_TLS.with(|arr| {
            arr[slot_idx].set(TabledSkip { heap_id: self.id, first, count, bucket });
        });
    }

    /// The title slots that hold buffer views.
    pub(crate) fn buffer_slots(&self) -> Vec<u32> {
        self.buffers.all(|_| true)
    }

    /// Of [`HostHeap::buffer_slots`], those of one of `parts` parts: every
    /// slot is in the same part each time.
    pub(crate) fn buffer_slots_of(&self, part: u32, parts: u32) -> Vec<u32> {
        if crate::prod_default!("VICTORY_RYZEN_PREP") {
            self.buffers.partition(part, parts)
        } else {
            self.buffers.all(|slot| slot % parts == part)
        }
    }

    /// [`HostHeap::mirror`] for a draw, asked by the heap's buffer-view pass.
    #[allow(dead_code)]
    pub(crate) fn mirror_for_pass(&self, index: u32, handle: u64) -> Option<View> {
        self.mirror(index, handle, true)
    }

    /// The title slots whose buffer view was written, or went, since the
    /// last call.
    pub(crate) fn buffer_changes(&self) -> Vec<u32> {
        self.changed.take()
    }

    /// Records what title slot `index` now holds for shaders that pick
    /// buffers from the heap: its element stride in the table, and whether
    /// it is a buffer view at all.
    /// `seen`: the slot was not written now, a draw or a pass made its
    /// host slot from what it held.
    /// Returns the title slots whose placed texture view the write made
    /// stale ([`Spans`]), each with the record its host slot is made from:
    /// out of the queue of textures already, their host slots are the
    /// caller's to make null when it has let go of its own slot's lock
    /// ([`HostHeap::unmake_stale`]).
    fn note_buffer(&self, index: u32, view: Option<&View>, seen: bool) -> Vec<(u32, u64)> {
        self.note_buffer_inner(index, view, seen, None, true).0
    }

    fn note_buffer_inner(
        &self,
        index: u32,
        view: Option<&View>,
        seen: bool,
        mut batch: Option<&mut QueueBatch>,
        publish_stride: bool,
    ) -> (Vec<(u32, u64)>, u32) {
        if self.sampler {
            return (Vec::new(), 0);
        }
        // Measured for the texture side of the same gap (textures a shader
        // picks by a computed index are neither made, if placed, nor
        // uploaded): slots written with a placed texture view, and with a
        // view of a texture object.
        let texture = match view {
            Some(View::Placed(false, resource, _)) if resource[0] != 1 => {
                PLACED_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }
            Some(View::Shader(r, _)) if crate::resource::buffer_bytes(*r as crate::object::This).is_none() => {
                OBJECT_TEXTURE_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // A texture the host renders to or writes: nothing for the
                // pass to bring up to date ([`queue_host_textures`]).
                queue_host_textures() || crate::resource::title_fills(*r as crate::object::This) || {
                    host_texture_left_out();
                    false
                }
            }
            _ => false,
        };
        self.queue_texture_inner(index, texture, seen, crate::frame::current(), batch.as_deref_mut());
        // The memory a placed texture view describes. Not for a slot
        // tables read (thousands of writes a frame, each read by its
        // draw): no pass looks at it, and the same texture's view in a
        // slot shaders pick by index says what it says.
        let placed_view = match view {
            Some(View::Placed(false, resource, desc))
                if resource[0] != 1 && !self.tabled_lately(index, crate::frame::current()) =>
            {
                // (And the level the view starts at: word 4 of a texture
                // view's description, after format, dimension, mapping
                // and a pad.)
                let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let held = crate::resource::placed_bytes_from(resource, crate::resource::first_mip(desc));
                Some((resource, at, desc[4], held.map_or(u64::MAX, |held| at.saturating_add(held))))
            }
            _ => None,
        };
        // (Under the slot's lock, as every write of it: whether it is in
        // `spanned` changes only here.)
        let in_spans = |index: u32| {
            let bit = 1u64 << (index % 64);
            self.spanned.0.get(index as usize / 64).is_none_or(|w| w.load(std::sync::atomic::Ordering::Acquire) & bit != 0)
        };
        let stale = if placed_view.is_none() && !in_spans(index) && spans_quick() {
            SPANS_QUICK[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Vec::new()
        } else {
            use std::sync::atomic::Ordering::Relaxed;
            SPANS_QUICK[1].fetch_add(1, Relaxed);
            let mut placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            let span = placed_view.and_then(|(resource, start, first, held)| {
                Some((start, start.saturating_add(placed.bytes(resource)?), first, held))
            });
            match span {
                Some((start, end, first, held)) => {
                    SPANNED[0].fetch_min(start, Relaxed);
                    SPANNED[1].fetch_max(end, Relaxed);
                    note_spanned_blocks(start, end);
                    placed.rule = stale_rule();
                    self.spanned.put(index);
                    let stale = placed.note(index, start, end, !seen);
                    placed.shows(index, first, held);
                    // (Under the lock of `placed`: a later write of one of
                    // them comes by here before it makes the slot.)
                    stale.into_iter().map(|slot| (slot, self.made.get(slot).unwrap_or(0))).collect()
                }
                None => {
                    placed.forget(index);
                    self.spanned.remove(index);
                    Vec::new()
                }
            }
        };
        if !stale.is_empty() {
            // Flush any buffered writes from this batch before checking marks
            // and removing stale slots, so an earlier write in the same batch
            // cannot resurrect a stale slot after this removal.
            if let Some(batch) = batch {
                batch.flush(self);
            }
            STALE[0].fetch_add(stale.len() as u64, std::sync::atomic::Ordering::Relaxed);
            for &(slot, _) in &stale {
                if self.slot_state_keeps(slot) {
                    self.bump_slot_state(slot, false);
                }
            }
            // Only the ones the queue may hold.
            let queued: Vec<u32> = stale.iter().map(|&(slot, _)| slot).filter(|&slot| self.queued(slot) != Some(false)).collect();
            if queued.is_empty() {
                not_taken(super::queue_site::STALE);
            } else {
                let mut textures = self.queue(super::queue_site::STALE);
                for slot in queued {
                    textures.remove(slot);
                }
            }
        }
        let (stride, kind) = view.map_or((None, 0), view_stride_and_kind);
        let stride_word = stride.unwrap_or(0) | kind;
        if publish_stride {
            self.write_stride(index, stride_word);
        }
        let was = if stride.is_some() {
            self.buffers.put(index);
            true
        } else {
            self.buffers.remove(index)
        };
        if was {
            self.changed.put(index);
        }
        (stale, stride_word)
    }

    /// Writes `word` (stride | format kind) for view-heap slot `index` into
    /// the host's [`victory_shader::emit::SLOT_STRIDES`] table, skipping the
    /// Write-Combined store when our CPU shadow already holds `word`.
    #[inline]
    fn write_stride(&self, index: u32, word: u32) {
        if let Some((_, _, data)) = &self.strides
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            if let Some(cached) = self.stride_shadow.get(index as usize) {
                if cached.load(std::sync::atomic::Ordering::Relaxed) == word {
                    return;
                }
                cached.store(word, std::sync::atomic::Ordering::Relaxed);
            }
            // SAFETY: inside the mapping; shaders read it while we write (a
            // single aligned dword: either value is one the slot had, and
            // dynamic slots are exclusively owned until submission finishes).
            unsafe { (*data as *mut u32).add(index as usize).write_volatile(word) };
        }
    }

    /// Publishes the address from the guest record even when its D3D12 view
    /// has no backing resource (an acceleration structure). Under the slot lock.
    fn write_view_address(&self, index: u32, address: u64) {
        let Some((_, _, data)) = &self.strides else { return };
        if index >= self.count {
            return;
        }
        if let Some(cached) = self.view_address_shadow.get(index as usize) {
            if cached.load(Ordering::Relaxed) == address {
                return;
            }
            cached.store(address, Ordering::Relaxed);
        }
        if address != 0 {
            self.addressed.put(index);
        } else if !self.addressed.remove(index) {
            return;
        }
        // SAFETY: mirror callers bound index to the title slots. The header
        // and entries are aligned u64s. The final null entry is never written.
        unsafe {
            let table = (*data as *mut u8).add(VIEW_ADDRESSES_OFFSET as usize).cast::<u64>();
            table.add(index as usize + 1).write_volatile(address);
        }
    }

    #[cfg(test)]
    pub(super) fn copied_view_address(&self, index: u32, handle: u64) {
        self.copied_view_address_known(index, handle, [0, 0, 0], false);
    }

    /// Decodes the guest view address for `[VIEW_TAG, i, generation]`, using
    /// lock-free `CONSTANT` and inline `PLACED` buffer fast paths before
    /// falling back to `VIEW_SHARDS`.
    #[inline]
    fn record_view_address(words: [u32; 3]) -> u64 {
        if let Some((addr, _)) = super::constant_from_record(words) {
            return addr;
        }
        if let Some((unordered, base, _len, desc10)) = super::placed_buffer_ref(words[1], words[2]) {
            return placed_view_address(unordered, true, base, desc10).unwrap_or(0);
        }
        super::with_view_at(words[1], words[2], view_address).flatten().unwrap_or(0)
    }

    /// A raw CPU copy can change the guest address before a draw needs the
    /// physical descriptor. Fast-paths already-consistent slots lock-free using
    /// the freshly read `words` (`[VIEW_TAG, i, generation]`) and skips
    /// `soft_read` on in-place descriptor heap pages.
    pub(super) fn copied_view_address_known(&self, index: u32, handle: u64, words: [u32; 3], in_place: bool) {
        let [tag, i, generation] = words;
        let mut precomputed: Option<([u32; 3], u64)> = None;
        if tag == VIEW_TAG {
            let key = u64::from(generation) << 32 | u64::from(i);
            let quick_ok = self.quick.get(index as usize).is_none_or(|q| {
                let cur = q.load(Ordering::Acquire);
                cur == 0 || cur == key
            });
            if quick_ok {
                let addr = Self::record_view_address(words);
                if self.view_address_shadow.get(index as usize).is_some_and(|c| c.load(Ordering::Relaxed) == addr) {
                    return;
                }
                precomputed = Some((words, addr));
            }
        }
        let _held = self.made.lock(index);
        let mut record = [[0; 4]; 3];
        let read_ok = if in_place {
            crate::host::read_plain(handle as *const u8, record.as_flattened_mut().as_mut_ptr(), 12)
                || crate::host::read_into(handle as *const u8, record.as_flattened_mut())
        } else {
            crate::host::read_into(handle as *const u8, record.as_flattened_mut())
        };
        let (key, address) = if read_ok && let w @ [VIEW_TAG, i, generation] = record.map(u32::from_le_bytes) {
            let address = match precomputed {
                Some((pw, addr)) if pw == w => addr,
                _ => Self::record_view_address(w),
            };
            (u64::from(generation) << 32 | u64::from(i), address)
        } else {
            (0, 0)
        };
        if let Some(quick) = self.quick.get(index as usize)
            && quick.load(Ordering::Acquire) != key
        {
            quick.store(0, Ordering::Release);
        }
        self.write_view_address(index, address);
    }

    /// Identity of this host heap instance (see [`release`]).
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Gives back `n` dynamic slots from `first` (an index [`dynamic`]
    /// returned), only if `id` matches this host heap. Retires the resources
    /// the slots were keeping when their recorded commands cannot run again.
    ///
    /// [`dynamic`]: HostHeap::dynamic
    pub(crate) fn release(&self, id: u64, first: u32, n: u32, retire_resources: bool) {
        if id != self.id {
            return;
        }
        let Some(at) = first.checked_sub(self.count) else {
            return;
        };
        let mut retired = Vec::new();
        let mut retired_slabs = Vec::new();
        {
            let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
            if retire_resources {
                self.take_kept(&slots, at, n, &mut retired, &mut retired_slabs);
            }
            slots.release(at, n);
            self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
        }
        // Use the normal submission retirement path with the slot locks
        // and allocator lock released.
        if !retired.is_empty() {
            crate::host::retire_resources(retired);
        }
        for shadow in retired_slabs {
            crate::host::retire(shadow);
        }
    }

    /// Takes the resources the taken dynamic slots `at..at + n` keep into
    /// `retired`, before another allocation can publish a new one in them.
    fn take_kept(
        &self,
        slots: &DynamicSlots,
        at: u32,
        n: u32,
        retired: &mut Vec<ID3D12Resource>,
        retired_slabs: &mut Vec<std::sync::Arc<crate::shadow::Shadow>>,
    ) {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let check_slab = self.has_slab_pins.load(Acquire);
        for slot in at..at.saturating_add(n).min(self.dynamic) {
            let slot_index = self.count + slot;
            let idx = slot_index as usize;
            if check_slab && self.in_slab.contains(slot_index) {
                let mut pins = self.slab_pins.lock().unwrap_or_else(|e| e.into_inner());
                if self.in_slab.remove(slot_index)
                    && let Some(old) = pins.remove(&slot_index)
                {
                    retired_slabs.push(old);
                }
                if pins.is_empty() {
                    self.has_slab_pins.store(false, Release);
                }
            }
            if let Some(hint) = self.kept_raw.get(idx)
                && hint.load(Acquire) == 0
            {
                continue;
            }
            if slots.is_taken(slot) == Some(true)
                && let Some(kept) = self.kept.get(idx)
            {
                let mut guard = kept.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(resource) = guard.take() {
                    if let Some(hint) = self.kept_raw.get(idx) {
                        hint.store(0, Release);
                    }
                    retired.push(resource);
                }
            }
        }
    }

    /// Gives back a batch of `(first, n)` dynamic slot ranges belonging to
    /// `id` under a single lock acquisition, retiring what they keep as
    /// [`HostHeap::release`] does.
    pub(crate) fn release_batch(&self, id: u64, ranges: impl IntoIterator<Item = (u32, u32)>, retire_resources: bool) {
        if id != self.id {
            return;
        }
        let base = self.count;
        let ranges = ranges.into_iter().filter_map(|(first, n)| Some((first.checked_sub(base)?, n)));
        let mut retired = Vec::new();
        let mut retired_slabs = Vec::new();
        {
            let mut slots = self.next.lock().unwrap_or_else(|e| e.into_inner());
            if retire_resources {
                let ranges: Vec<(u32, u32)> = ranges.collect();
                for &(at, n) in &ranges {
                    self.take_kept(&slots, at, n, &mut retired, &mut retired_slabs);
                }
                slots.release_batch(ranges);
            } else {
                slots.release_batch(ranges);
            }
            self.free.store(slots.free(), std::sync::atomic::Ordering::Relaxed);
        }
        if !retired.is_empty() {
            crate::host::retire_resources(retired);
        }
        for shadow in retired_slabs {
            crate::host::retire(shadow);
        }
    }

    /// Number of currently free dynamic slots (for tests).
    #[cfg(test)]
    pub(crate) fn free_dynamic(&self) -> u32 {
        self.free.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Makes slot `index` (a dynamic one) from `view`; a null view if the
    /// host cannot.
    pub(crate) fn make_at(&self, index: u32, view: &View) {
        let made = make_twinned_pinned(view, self.at(index), self.twin(index));
        let (kept, slab_pin) = match made {
            Some((k, pin)) => (Some(k), pin),
            None => (None, None),
        };
        let stand_in = if kept.is_none() {
            neutral_for(view, self.at(index))
        } else {
            None
        };
        self.put(index);
        self.twin_made(index, kept.is_some() && twinned(view));
        self.write_stride(index, if kept.is_some() { view_stride_word(view) } else { 0 });
        self.keep_slab(index, kept.flatten().or(stand_in), slab_pin);
    }

    /// Writes a DXIL-shape-matched null SRV or UAV descriptor into dynamic slot
    /// `index` for promoted table bindings (`PROMOTED_TABLE_SRV_SPACE`), where
    /// `encoded_shape` is `(dxil_shape & 0x7F) | (0x80 if uint)`.
    /// Uses a pre-built non-shader-visible CPU descriptor pool so repeated null
    /// slots copy via `CopyDescriptorsSimple` instead of calling
    /// `CreateShaderResourceView` / `CreateUnorderedAccessView` per draw.
    pub(crate) fn make_promoted_null(&self, index: u32, encoded_shape: u8, uav: bool) {
        let shape = encoded_shape & 0x7F;
        if shape == 11 {
            if uav {
                self.null_raw_uav_at(index);
            } else {
                self.null_raw_batched(index);
            }
            return;
        }
        if let Some(src) = cached_promoted_null(encoded_shape, uav) {
            self.copy_from(index, src);
            self.clear_twin(index);
            if index < self.count {
                self.write_stride(index, 0);
            }
            if index < self.count
                || self.kept_raw.get(index as usize).is_some_and(|h| {
                    h.load(std::sync::atomic::Ordering::Acquire) != 0
                })
            {
                self.keep(index, None);
            }
            return;
        }
        let Some(host) = host() else { return };
        write_promoted_null_desc(&host.device, encoded_shape, uav, self.at(index));
        self.put(index);
        self.clear_twin(index);
        if index < self.count {
            self.write_stride(index, 0);
        }
        if index < self.count
            || self.kept_raw.get(index as usize).is_some_and(|h| {
                h.load(std::sync::atomic::Ordering::Acquire) != 0
            })
        {
            self.keep(index, None);
        }
    }

    /// Writes `view` into dynamic slot `index` for a promoted table SRV/UAV
    /// (`PROMOTED_TABLE_SRV_SPACE`), enforcing descriptor category (SRV vs UAV)
    /// and DXIL `encoded_shape & 0x7F` dimension matching (with `Texture2D ->
    /// 1-slice Texture2DArray` adaptation for `shape == 7`). Any mismatched,
    /// null, or failed view falls back to [`Self::make_promoted_null`] and
    /// returns `false` so `PromotedStageCache` never caches degraded slots.
    pub(crate) fn make_promoted_view(
        &self,
        index: u32,
        view: &View,
        encoded_shape: u8,
        uav: bool,
    ) -> bool {
        let adapted;
        let effective = if promoted_view_matches(view, encoded_shape, uav) {
            view
        } else if let Some(v) = adapt_promoted_array_view(view, encoded_shape, uav) {
            adapted = v;
            &adapted
        } else {
            self.make_promoted_null(index, encoded_shape, uav);
            return false;
        };
        let made = make_twinned_pinned(effective, self.at(index), None);
        // `#2074`: outer `Some((kept, slab_pin))` denotes successful creation;
        // `kept == None` is valid for views that require no extra pinned
        // resource and MUST NOT overwrite the descriptor with a null view.
        let Some((kept, slab_pin)) = made else {
            self.make_promoted_null(index, encoded_shape, uav);
            return false;
        };
        self.put(index);
        self.clear_twin(index);
        if index < self.count {
            self.write_stride(index, view_stride_word(effective));
        }
        if index >= self.count && slab_pin.is_none() {
            if let Some(res) = kept.as_ref() {
                let frame = crate::frame::current();
                let mut retired = Vec::new();
                DYNAMIC_PIN_TLS.with(|tls| {
                    let mut tls = tls.borrow_mut();
                    self.pin_dynamic_ref_with(frame, res, &mut tls, &mut retired);
                });
                if !retired.is_empty() {
                    crate::host::retire_resources(retired);
                }
            }
        } else {
            self.keep_slab(index, kept, slab_pin);
        }
        true
    }

    /// Zero-rebuild counterpart of [`Self::make_promoted_view`]: when `view`
    /// matches `encoded_shape` directly (no `2D -> 2DArray` adaptation) and
    /// `words` identifies a non-CBV, non-TLAS console descriptor record, first
    /// probes the thread-local [`LIST_VIEWS`] read-only and otherwise uses the
    /// dedicated thread-local non-shader-visible [`PROMOTED_CPU_VIEWS`] cache
    /// (`D3D12_DESCRIPTOR_HEAP_FLAG_NONE`) via `CopyDescriptorsSimple` (`#2070`,
    /// `#2078` `P0-R3.3-1`). Never writes into shared `LIST_VIEWS` so non-promoted
    /// table bindings never observe incomplete `ListView` metadata.
    pub(crate) fn make_promoted_view_cached(
        &self,
        index: u32,
        words: Option<[u32; 3]>,
        view: &View,
        encoded_shape: u8,
        uav: bool,
    ) -> bool {
        if !self.sampler
            && let Some(w) = words
            && !matches!(view, View::Constant(..))
            && tlas_view_va(view).is_none()
            && promoted_view_matches(view, encoded_shape, uav)
        {
            let frame = crate::frame::current();
            let epoch = list_views_generation(frame);
            let tex_gen = LIST_VIEWS_TEX_GEN.load(std::sync::atomic::Ordering::Acquire);
            let key = view_key(w);
            // 1. Pure read-only probe of shared `LIST_VIEWS` (zero mutation):
            //    if an earlier non-promoted draw on this thread already created
            //    this exact CPU descriptor, copy it directly.
            let hit_list_views = LIST_VIEWS.with(|cell| {
                let guard = cell.borrow();
                let views = guard.as_ref()?;
                if views.epoch != epoch {
                    return None;
                }
                let made = views.get(key)?;
                if !made.valid_for(frame, tex_gen) {
                    return None;
                }
                let src = views.slot(made.at());
                self.copy_from(index, src);
                self.clear_twin(index);
                if index < self.count {
                    self.write_stride(index, made.stride_word);
                    self.keep_ref(index, made.kept_ref_with(&views.pb_shadows));
                } else if let Some(res) = made.kept_ref_with(&views.pb_shadows) {
                    let mut retired = Vec::new();
                    DYNAMIC_PIN_TLS.with(|tls| {
                        let mut tls = tls.borrow_mut();
                        self.pin_dynamic_ref_with(frame, res, &mut tls, &mut retired);
                    });
                    if !retired.is_empty() {
                        crate::host::retire_resources(retired);
                    }
                }
                Some(true)
            });
            if let Some(ok) = hit_list_views {
                return ok;
            }
            // 2. Dedicated thread-local non-shader-visible `PROMOTED_CPU_VIEWS`
            //    cache: textures validate against `(epoch, tex_gen)`; buffers
            //    validate strictly within the same `(epoch, frame)`.
            let is_tex = is_texture_view(view);
            let copied = PROMOTED_CPU_VIEWS.with(|cell| {
                let mut guard = cell.borrow_mut();
                if guard.is_none() {
                    *guard = PromotedCpuViews::new();
                }
                let cache = guard.as_mut()?;
                if cache.epoch != epoch {
                    cache.epoch = epoch;
                    cache.next = 0;
                    cache.entries.clear();
                }
                if let Some(entry) = cache.entries.get(&key)
                    && promoted_cpu_entry_valid(
                        entry.is_texture,
                        entry.frame,
                        frame,
                        entry.tex_gen,
                        tex_gen,
                    )
                {
                    self.copy_from(index, cache.slot(entry.slot));
                    self.clear_twin(index);
                    if index < self.count {
                        self.write_stride(index, entry.stride_word);
                        self.keep_ref(index, entry.kept.as_ref());
                    } else if let Some(res) = entry.kept.as_ref() {
                        let mut retired = Vec::new();
                        DYNAMIC_PIN_TLS.with(|tls| {
                            let mut tls = tls.borrow_mut();
                            self.pin_dynamic_ref_with(frame, res, &mut tls, &mut retired);
                        });
                        if !retired.is_empty() {
                            crate::host::retire_resources(retired);
                        }
                    }
                    return Some(true);
                }
                if cache.next >= PromotedCpuViews::SLOTS {
                    cache.next = 0;
                    cache.entries.clear();
                }
                let at = cache.next;
                let dst_cpu = cache.slot(at);
                let (kept, slab_pin) = make_twinned_pinned(view, dst_cpu, None)?;
                self.copy_from(index, dst_cpu);
                self.clear_twin(index);
                let stride_word = view_stride_word(view);
                if slab_pin.is_some() {
                    if index < self.count {
                        self.write_stride(index, stride_word);
                    }
                    self.keep_slab(index, kept, slab_pin);
                    return Some(true);
                }
                if index < self.count {
                    self.write_stride(index, stride_word);
                    self.keep_ref(index, kept.as_ref());
                } else if let Some(res) = kept.as_ref() {
                    let mut retired = Vec::new();
                    DYNAMIC_PIN_TLS.with(|tls| {
                        let mut tls = tls.borrow_mut();
                        self.pin_dynamic_ref_with(frame, res, &mut tls, &mut retired);
                    });
                    if !retired.is_empty() {
                        crate::host::retire_resources(retired);
                    }
                }
                cache.next = at + 1;
                cache.entries.insert(
                    key,
                    PromotedCpuEntry {
                        slot: at,
                        frame,
                        tex_gen,
                        is_texture: is_tex,
                        stride_word,
                        kept,
                    },
                );
                Some(true)
            });
            if let Some(ok) = copied {
                return ok;
            }
        }
        self.make_promoted_view(index, view, encoded_shape, uav)
    }

    /// Lock-free check whether title slot `index` is already mirrored in this
    /// heap from the exact console descriptor record `words`.
    #[inline]
    pub(crate) fn slot_quick_matches(&self, index: u32, words: [u32; 3]) -> bool {
        let key = u64::from(words[2]) << 32 | u64::from(words[1]);
        self.quick
            .get(index as usize)
            .is_some_and(|k| k.load(Ordering::Acquire) == key)
    }
}

/// Validity predicate for [`PromotedCpuEntry`]: textures stay valid across
/// frames while `tex_gen` matches; buffers validate strictly within the same
/// frame so next-frame `Shadow` migration/reallocation never reuses stale CPU
/// descriptors (`#2078` `P0-R3.3-1`).
#[inline]
pub(crate) fn promoted_cpu_entry_valid(
    is_texture: bool,
    entry_frame: u64,
    cur_frame: u64,
    entry_tex_gen: u64,
    cur_tex_gen: u64,
) -> bool {
    if is_texture {
        entry_tex_gen == cur_tex_gen
    } else {
        entry_frame == cur_frame
    }
}

struct PromotedCpuEntry {
    slot: u32,
    frame: u64,
    tex_gen: u64,
    is_texture: bool,
    stride_word: u32,
    kept: Option<ID3D12Resource>,
}

struct PromotedCpuViews {
    _heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    epoch: (u64, u64),
    next: u32,
    entries: std::collections::HashMap<u64, PromotedCpuEntry>,
}

impl PromotedCpuViews {
    const SLOTS: u32 = 2048;

    fn new() -> Option<Self> {
        let host = host()?;
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: Self::SLOTS,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: plain non-shader-visible CPU descriptor heap creation.
        let heap: ID3D12DescriptorHeap = unsafe { host.device.CreateDescriptorHeap(&desc).ok()? };
        // SAFETY: live descriptor heap and device.
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        // SAFETY: live device.
        let step = unsafe {
            host.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        } as usize;
        Some(Self {
            _heap: heap,
            start,
            step,
            epoch: (0, 0),
            next: 0,
            entries: std::collections::HashMap::with_capacity(256),
        })
    }

    #[inline]
    fn slot(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + index as usize * self.step }
    }
}

thread_local! {
    static PROMOTED_CPU_VIEWS: std::cell::RefCell<Option<PromotedCpuViews>> =
        const { std::cell::RefCell::new(None) };
}

/// Global descriptor-heap / texture-eviction generation for `PromotedStageCache`
/// keys: stays constant across unrelated draw/buffer/RT barriers and bumps only
/// when resources are released or texture mip-levels/slots are replaced (`#2070`).
#[inline]
pub(crate) fn promoted_heap_gen() -> u64 {
    let g = LIST_VIEWS_GEN.load(std::sync::atomic::Ordering::Acquire);
    let t = LIST_VIEWS_TEX_GEN.load(std::sync::atomic::Ordering::Acquire);
    g.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ t
}

/// Writes a shape-matched null SRV or UAV descriptor into CPU descriptor slot `at`.
fn write_promoted_null_desc(
    device: &ID3D12Device,
    encoded_shape: u8,
    uav: bool,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let shape = encoded_shape & 0x7F;
    let fmt = if encoded_shape & 0x80 != 0 {
        DXGI_FORMAT_R32G32B32A32_UINT
    } else {
        DXGI_FORMAT_R32G32B32A32_FLOAT
    };
    if uav {
        let desc = match shape {
            1 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE1D,
                ..Default::default()
            },
            4 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE3D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture3D: D3D12_TEX3D_UAV { WSize: 1, ..Default::default() },
                },
            },
            6 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE1DARRAY,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture1DArray: D3D12_TEX1D_ARRAY_UAV { ArraySize: 1, ..Default::default() },
                },
            },
            7 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_UAV { ArraySize: 1, ..Default::default() },
                },
            },
            10 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV { NumElements: 1, ..Default::default() },
                },
            },
            _ => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                ..Default::default()
            },
        };
        // SAFETY: valid CPU descriptor slot; null resource is valid with an explicit desc.
        unsafe {
            device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&desc),
                at,
            );
        }
    } else {
        let desc = match shape {
            1 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE1D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture1D: D3D12_TEX1D_SRV { MipLevels: 1, ..Default::default() },
                },
            },
            4 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE3D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture3D: D3D12_TEX3D_SRV { MipLevels: 1, ..Default::default() },
                },
            },
            5 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURECUBE,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    TextureCube: D3D12_TEXCUBE_SRV { MipLevels: 1, ..Default::default() },
                },
            },
            6 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture1DArray: D3D12_TEX1D_ARRAY_SRV {
                        MipLevels: 1,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            },
            7 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MipLevels: 1,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            },
            9 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV {
                        MipLevels: 1,
                        NumCubes: 1,
                        ..Default::default()
                    },
                },
            },
            10 => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV { NumElements: 1, ..Default::default() },
                },
            },
            _ => D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: fmt,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
                },
            },
        };
        // SAFETY: valid CPU descriptor slot; null resource is valid with an explicit desc.
        unsafe {
            device.CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at);
        }
    }
}

struct PromotedNullPool {
    _heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
}

// SAFETY: immutable non-shader-visible CPU descriptor heap initialized once.
unsafe impl Send for PromotedNullPool {}
// SAFETY: read-only source handles for `CopyDescriptorsSimple` across threads.
unsafe impl Sync for PromotedNullPool {}

/// Returns a pre-populated non-shader-visible CPU descriptor handle matching
/// `(encoded_shape, uav)` so `make_promoted_null` copies in one
/// `CopyDescriptorsSimple` instead of calling `Create*View` per slot.
fn cached_promoted_null(encoded_shape: u8, uav: bool) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    static POOL: std::sync::OnceLock<Option<PromotedNullPool>> = std::sync::OnceLock::new();
    const SHAPES: [u8; 8] = [1, 2, 4, 5, 6, 7, 9, 10];
    let shape = encoded_shape & 0x7F;
    let shape_idx = match shape {
        1 => 0,
        4 => 2,
        5 => 3,
        6 => 4,
        7 => 5,
        9 => 6,
        10 => 7,
        _ => 1,
    };
    let uint_bit = usize::from((encoded_shape & 0x80) != 0);
    let uav_bit = usize::from(uav);
    let slot = (uav_bit * 2 + uint_bit) * SHAPES.len() + shape_idx;
    let pool = POOL
        .get_or_init(|| {
            let host = host()?;
            let total = (SHAPES.len() * 4) as u32;
            let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: total,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            };
            // SAFETY: plain non-shader-visible CPU descriptor heap creation.
            let heap: ID3D12DescriptorHeap = unsafe { host.device.CreateDescriptorHeap(&desc).ok()? };
            // SAFETY: live descriptor heap and device.
            let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
            // SAFETY: live device.
            let step = unsafe {
                host.device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            } as usize;
            for is_uav in [false, true] {
                for is_uint in [false, true] {
                    for (si, &sh) in SHAPES.iter().enumerate() {
                        let enc = sh | if is_uint { 0x80 } else { 0 };
                        let idx = (usize::from(is_uav) * 2 + usize::from(is_uint)) * SHAPES.len() + si;
                        let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + idx * step };
                        write_promoted_null_desc(&host.device, enc, is_uav, at);
                    }
                }
            }
            Some(PromotedNullPool { _heap: heap, start, step })
        })
        .as_ref()?;
    Some(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: pool.start + slot * pool.step })
}

/// Maps raw D3D12 resource dimensions `(dimension, depth_or_array_size, sample_count)`
/// (`2 = TEX1D, 3 = TEX2D, 4 = TEX3D`) to the default DXIL resource shape (`1..=8`).
pub(crate) fn texture_dims_to_dxil_shape(
    dimension: u32,
    depth_or_array_size: u32,
    sample_count: u32,
) -> Option<u8> {
    let array = depth_or_array_size > 1;
    let msaa = sample_count > 1;
    match dimension {
        2 => Some(if array { 6 } else { 1 }),
        3 => Some(match (msaa, array) {
            (true, true) => 8,
            (true, false) => 3,
            (false, true) => 7,
            (false, false) => 2,
        }),
        4 => Some(4),
        _ => None,
    }
}

/// Infers the default DXIL resource shape (`1..=8`) from a packed console
/// `D3D12_RESOURCE_DESC` (`[u32; 14]`) used by `View::Placed`.
fn placed_resource_default_shape(resource: &[u32; 14]) -> Option<u8> {
    let dimension = resource[0];
    let depth_or_array = resource[7] & 0xFFFF;
    let sample_count = resource[9].max(1);
    texture_dims_to_dxil_shape(dimension, depth_or_array, sample_count)
}

/// Decodes the DXIL resource shape (`1..=11`) from a 10-dword D3D12 SRV or UAV
/// description (`None` for unsupported/unknown dimensions or buffer/texture mismatch).
fn promoted_view_shape_from_words(words: &[u32; 10], is_buffer_res: bool, uav: bool) -> Option<u8> {
    match words[1] {
        // D3D12_SRV_DIMENSION_BUFFER / D3D12_UAV_DIMENSION_BUFFER
        1 => {
            let raw_or_struct = if uav {
                words[5] > 0 || (words[8] & 1) != 0
            } else {
                words[7] > 0 || (words[8] & 1) != 0
            };
            Some(if raw_or_struct { 11 } else { 10 })
        }
        // TEXTURE1D / TEXTURE1DARRAY
        2 if !is_buffer_res => Some(1),
        3 if !is_buffer_res => Some(6),
        // TEXTURE2D / TEXTURE2DARRAY
        4 if !is_buffer_res => Some(2),
        5 if !is_buffer_res => Some(7),
        // TEXTURE2DMS / TEXTURE2DMSARRAY (SRV only)
        6 if !uav && !is_buffer_res => Some(3),
        7 if !uav && !is_buffer_res => Some(8),
        // TEXTURE3D
        8 if !is_buffer_res => Some(4),
        // TEXTURECUBE / TEXTURECUBEARRAY (SRV only)
        9 if !uav && !is_buffer_res => Some(5),
        10 if !uav && !is_buffer_res => Some(9),
        _ => None,
    }
}

/// Infers the default DXIL resource shape (`1..=8`) of a title texture resource
/// when a `View::Shader(_, None)` or `View::Unordered(_, _, None)` omits an
/// explicit view description. Reads the title's `ResourceDesc` directly so
/// lazily unmaterialized textures never deadlock on `made_copy == None`
/// (`#2073` / `#2074`).
fn default_texture_shape(resource: usize) -> Option<u8> {
    if resource == 0 {
        return None;
    }
    if let Some((dim, depth_or_array, samples)) =
        crate::resource::texture_desc_dims(resource as crate::object::This)
    {
        return texture_dims_to_dxil_shape(dim, u32::from(depth_or_array), samples);
    }
    let copy = crate::resource::made_copy(resource as crate::object::This)?;
    // SAFETY: `copy.texture` is a live `ID3D12Resource`.
    let desc = unsafe { copy.texture.GetDesc() };
    texture_dims_to_dxil_shape(
        desc.Dimension.0 as u32,
        u32::from(desc.DepthOrArraySize),
        desc.SampleDesc.Count,
    )
}

/// Returns `true` iff `view`'s category (SRV vs UAV) and effective DXIL
/// dimension match `encoded_shape & 0x7F` for a promoted root descriptor table
/// (`PROMOTED_TABLE_SRV_SPACE`). Rejects `View::Constant`, samplers, mismatched
/// SRV/UAV categories, and mismatched dimensions.
pub(crate) fn promoted_view_matches(view: &View, encoded_shape: u8, uav: bool) -> bool {
    let expected = encoded_shape & 0x7F;
    let actual = match view {
        View::Shader(res, desc) if !uav && *res != 0 => match desc {
            Some(words) if words[1] != 0 => promoted_view_shape_from_words(words, false, false),
            _ => default_texture_shape(*res),
        },
        View::Unordered(res, _, desc) if uav && *res != 0 => match desc {
            Some(words) if words[1] != 0 => promoted_view_shape_from_words(words, false, true),
            _ => default_texture_shape(*res),
        },
        View::Placed(unordered, resource, desc) if *unordered == uav => {
            let is_buf = resource[0] == 1;
            if desc[1] == 0 && !is_buf {
                // `#2075`: placed textures with omitted explicit ViewDimension
                // infer their default shape directly from the packed resource header.
                placed_resource_default_shape(resource)
            } else {
                let words: [u32; 10] = [
                    desc[0], desc[1], desc[2], desc[3], desc[4], desc[5], desc[6], desc[7],
                    desc[8], desc[9],
                ];
                promoted_view_shape_from_words(&words, is_buf, uav)
            }
        }
        _ => None,
    };
    actual == Some(expected)
}

/// Adapts a `Texture2D` SRV/UAV into a 1-slice `Texture2DArray` view
/// (`FirstArraySlice = 0, ArraySize = 1`, preserving mip, plane, and LOD clamp)
/// when a promoted shader binding declares `Texture2DArray` (`base_shape == 7`).
/// Never adapts buffers or other shapes.
pub(crate) fn adapt_promoted_array_view(view: &View, encoded_shape: u8, uav: bool) -> Option<View> {
    if (encoded_shape & 0x7F) != 7 {
        return None;
    }
    const SRV_TEX2D: u32 = 4;
    const SRV_TEX2D_ARRAY: u32 = 5;
    const UAV_TEX2D: u32 = 4;
    const UAV_TEX2D_ARRAY: u32 = 5;
    let adapt_srv_words = |words: &[u32; 10]| -> [u32; 10] {
        let mut out = *words;
        out[1] = SRV_TEX2D_ARRAY;
        // `D3D12_TEX2D_SRV` `[MostDetailedMip, MipLevels, PlaneSlice, MinLOD]` at `4..8`
        // -> `D3D12_TEX2D_ARRAY_SRV` `[MostDetailedMip, MipLevels, FirstArraySlice, ArraySize, PlaneSlice, MinLOD]` at `4..10`.
        out[6] = 0;
        out[7] = 1;
        out[8] = words[6];
        out[9] = words[7];
        out
    };
    let adapt_uav_words = |words: &[u32; 10]| -> [u32; 10] {
        let mut out = *words;
        out[1] = UAV_TEX2D_ARRAY;
        // `D3D12_TEX2D_UAV` `[MipSlice, PlaneSlice]` at `2..4`
        // -> `D3D12_TEX2D_ARRAY_UAV` `[MipSlice, FirstArraySlice, ArraySize, PlaneSlice]` at `2..6`.
        out[3] = 0;
        out[4] = 1;
        out[5] = words[3];
        out
    };
    match view {
        View::Shader(res, Some(words)) if !uav && *res != 0 && words[1] == SRV_TEX2D => {
            Some(View::Shader(*res, Some(adapt_srv_words(words))))
        }
        View::Shader(res, None) if !uav && *res != 0 && default_texture_shape(*res) == Some(2) => {
            let words = [
                0,
                SRV_TEX2D_ARRAY,
                D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                0,
                0,
                u32::MAX,
                0,
                1,
                0,
                0,
            ];
            Some(View::Shader(*res, Some(words)))
        }
        View::Unordered(res, counter, Some(words))
            if uav && *res != 0 && words[1] == UAV_TEX2D =>
        {
            Some(View::Unordered(*res, *counter, Some(adapt_uav_words(words))))
        }
        View::Unordered(res, counter, None)
            if uav && *res != 0 && default_texture_shape(*res) == Some(2) =>
        {
            let words = [0, UAV_TEX2D_ARRAY, 0, 0, 1, 0, 0, 0, 0, 0];
            Some(View::Unordered(*res, *counter, Some(words)))
        }
        View::Placed(unordered, resource, desc) if *unordered == uav && resource[0] != 1 => {
            let expected_dim = if uav { UAV_TEX2D } else { SRV_TEX2D };
            if desc[1] == 0 && placed_resource_default_shape(resource) == Some(2) {
                let mut out = *desc;
                if uav {
                    out[..10].copy_from_slice(&[desc[0], UAV_TEX2D_ARRAY, 0, 0, 1, 0, 0, 0, 0, 0]);
                } else {
                    out[..10].copy_from_slice(&[
                        desc[0],
                        SRV_TEX2D_ARRAY,
                        D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        0,
                        0,
                        u32::MAX,
                        0,
                        1,
                        0,
                        0,
                    ]);
                }
                return Some(View::Placed(*unordered, *resource, out));
            }
            if desc[1] != expected_dim {
                return None;
            }
            let head: [u32; 10] = [
                desc[0], desc[1], desc[2], desc[3], desc[4], desc[5], desc[6], desc[7], desc[8],
                desc[9],
            ];
            let adapted = if uav {
                adapt_uav_words(&head)
            } else {
                adapt_srv_words(&head)
            };
            let mut out = *desc;
            out[..10].copy_from_slice(&adapted);
            Some(View::Placed(*unordered, *resource, out))
        }
        _ => None,
    }
}

impl HostHeap {

    /// Makes slot `index` (a dynamic one) the view the record `words` names,
    /// from this thread's descriptor of it if the recording `recording` has
    /// made one, else as [`HostHeap::make_at`] does, and keeps that
    /// ([`ListViews`]). What is known of the record in this recording;
    /// `None` (the slot is not made): not a view kept so.
    #[allow(dead_code)]
    pub(crate) fn make_listed(&self, recording: u64, words: [u32; 3], index: u32) -> Option<Listed> {
        if self.sampler {
            return None;
        }
        LIST_VIEWS.with(|views| {
            let mut views = views.borrow_mut();
            if views.is_none() {
                *views = Some(ListViews::new()?);
            }
            let views = views.as_mut()?;
            if views.recording != recording {
                views.recording = recording;
                views.clear_entries();
            }
            let twins = self.twins.get(index as usize).is_some();
            let emit = |made: &ListView, views: &ListViews| -> Listed {
                let at = made.at();
                self.copy_from(index, views.slot(at));
                if made.is_twin() && twins {
                    self.copy_from(self.raw + index, views.slot(at + 1));
                    self.twins[index as usize].store(true, std::sync::atomic::Ordering::Relaxed);
                } else if twins {
                    self.clear_twin(index);
                }
                self.write_stride(index, made.stride_word);
                self.keep_ref(index, made.kept_ref_with(&views.pb_shadows));
                made.to_listed()
            };
            let key = view_key(words);
            if let Some(made) = views.get(key) {
                return Some(emit(made, views));
            }
            let view = super::view_at(words[1], words[2])?;
            // (A constant buffer's bytes are copied for each draw; with
            // `VICTORY_HW_RT=1` an RTAS view's host GPU VA may change after a
            // TLAS build in the same list.)
            if matches!(view, View::Constant(..)) || tlas_view_va(&view).is_some() {
                return None;
            }
            let twin = twins && twinned(&view);
            let slots_needed = 1 + u32::from(twin);
            let at = views.next;
            if at + slots_needed > ListViews::SLOTS {
                return None;
            }
            let twin_slot = twin.then(|| views.slot(at + 1));
            let kept = make_twinned(&view, views.slot(at), twin_slot)?;
            views.next = at + slots_needed;
            let stride_word = view_stride_word(&view);
            let now = crate::frame::current();
            let kind = crate::draw::view_kind(&view);
            let texture = is_texture_view(&view);
            let is_buffer_srv = is_buffer_srv_view(&view);
            let entry = ListView::new_full(
                Some(view),
                None,
                at,
                twin,
                false,
                false,
                false,
                LIST_VIEWS_TEX_GEN.load(std::sync::atomic::Ordering::Acquire),
                false,
                now,
                0,
                stride_word,
                kept,
                kind,
                texture,
                is_buffer_srv,
            );
            let result = emit(&entry, views);
            views.insert(key, entry);
            Some(result)
        })
    }

    /// As [`HostHeap::copy_to`], from the slot `from`, which the card does not
    /// see.
    fn copy_from(&self, to: u32, from: D3D12_CPU_DESCRIPTOR_HANDLE) {
        #[cfg(feature = "diagnostics")]
        if let Some(written) = self.written.get(to as usize) {
            written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
        }
        let Some(host) = host() else { return };
        // SAFETY: a slot of our heap, and one of this thread's heap.
        unsafe { host.device.CopyDescriptorsSimple(1, self.cpu(to), from, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
    }

    /// Makes slot `index` read nothing: a null view, or a plain sampler.
    #[allow(dead_code)]
    pub(crate) fn make_null(&self, index: u32) {
        self.make_null_with(index, None);
    }

    fn make_null_with(&self, index: u32, retired: Option<&mut Vec<ID3D12Resource>>) {
        if self.sampler {
            self.null_sampler(index);
        } else {
            if let Some(src) = cached_null_view() {
                self.copy_from(index, src);
            } else {
                null_view(self.at(index));
                self.put(index);
            }
            self.write_stride(index, 0);
        }
        self.clear_twin(index);
        match retired {
            Some(buf) => self.keep_batched(index, None, buf),
            None => self.keep(index, None),
        }
    }

    /// Where the raw twin of slot `index` is made.
    fn twin(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        (index < self.twins.len() as u32).then(|| staged(self.sampler, 1).unwrap_or_else(|| self.cpu(self.raw + index)))
    }

    /// The raw twin of slot `index` was made by this thread ([`make_twinned`]),
    /// or is a null view if it was not.
    fn twin_made(&self, index: u32, made: bool) {
        if !made {
            return self.clear_twin(index);
        }
        if let Some(shown) = self.twins.get(index as usize) {
            self.put_twin(index);
            shown.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The raw twin of slot `index` is a null view again.
    fn clear_twin(&self, index: u32) {
        if let Some(made) = self.twins.get(index as usize)
            && made.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(src) = cached_null_buffer_view() {
                self.copy_from(self.raw + index, src);
            } else {
                null_buffer_view(self.at(self.raw + index));
                self.put(self.raw + index);
            }
        }
    }

    /// Pins or clears an `ExactSlab` shadow for descriptor slot `index` so
    /// `ExactStore` cannot recycle the slab slot while `index` views it.
    fn note_slab_slot(&self, index: u32, pin: Option<std::sync::Arc<crate::shadow::Shadow>>) {
        use std::sync::atomic::Ordering::{Acquire, Release};
        if let Some(shadow) = pin {
            let old = {
                let mut slots = self.slab_pins.lock().unwrap_or_else(|e| e.into_inner());
                let prev = match slots.get(&index) {
                    Some(cur) if std::sync::Arc::ptr_eq(cur, &shadow) => None,
                    _ => slots.insert(index, shadow),
                };
                self.in_slab.put(index);
                self.has_slab_pins.store(true, Release);
                prev
            };
            if let Some(old) = old {
                crate::host::retire(old);
            }
        } else if self.has_slab_pins.load(Acquire) && self.in_slab.contains(index) {
            let old = {
                let mut slots = self.slab_pins.lock().unwrap_or_else(|e| e.into_inner());
                let prev = if self.in_slab.remove(index) {
                    slots.remove(&index)
                } else {
                    None
                };
                if slots.is_empty() {
                    self.has_slab_pins.store(false, Release);
                }
                prev
            };
            if let Some(old) = old {
                crate::host::retire(old);
            }
        }
    }

    /// Slot `index` now views `resource` (or nothing of the host's).
    fn keep(&self, index: u32, resource: Option<ID3D12Resource>) {
        self.keep_slab(index, resource, None);
    }

    fn keep_slab(
        &self,
        index: u32,
        resource: Option<ID3D12Resource>,
        slab_pin: Option<std::sync::Arc<crate::shadow::Shadow>>,
    ) {
        if let Some(old) = self.swap_kept(index, resource) {
            crate::host::retire_resource(old);
        }
        self.note_slab_slot(index, slab_pin);
    }

    /// As [`HostHeap::keep`], pushing any displaced resource onto `retired`
    /// so bulk descriptor updates retire in one batch outside per-slot work.
    fn keep_batched(&self, index: u32, resource: Option<ID3D12Resource>, retired: &mut Vec<ID3D12Resource>) {
        self.keep_slab_batched(index, resource, None, retired);
    }

    fn keep_slab_batched(
        &self,
        index: u32,
        resource: Option<ID3D12Resource>,
        slab_pin: Option<std::sync::Arc<crate::shadow::Shadow>>,
        retired: &mut Vec<ID3D12Resource>,
    ) {
        if let Some(old) = self.swap_kept(index, resource) {
            retired.push(old);
        }
        self.note_slab_slot(index, slab_pin);
    }

    fn swap_kept(&self, index: u32, resource: Option<ID3D12Resource>) -> Option<ID3D12Resource> {
        let slot = self.kept.get(index as usize)?;
        use windows::core::Interface;
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        // The same again: nothing to retire.
        if slot.as_ref().map(Interface::as_raw) == resource.as_ref().map(Interface::as_raw) {
            return None;
        }
        let raw = resource.as_ref().map_or(0, |r| Interface::as_raw(r) as usize);
        if let Some(hint) = self.kept_raw.get(index as usize) {
            hint.store(raw, std::sync::atomic::Ordering::Release);
        }
        std::mem::replace(&mut *slot, resource)
    }

    /// As [`HostHeap::keep`], borrowing `resource` so a slot that already
    /// holds the same COM object returns without cloning (`AddRef`/`Release`).
    /// Checks [`HostHeap::kept_raw`] lock-free first.
    fn keep_ref(&self, index: u32, resource: Option<&ID3D12Resource>) {
        if let Some(old) = self.swap_kept_ref(index, resource) {
            crate::host::retire_resource(old);
        }
        self.note_slab_slot(index, None);
    }

    /// As [`HostHeap::keep_ref`], pushing any displaced resource onto `retired`
    /// so bulk table writes retire under one lock outside the per-slot loop.
    fn keep_ref_batched(&self, index: u32, resource: Option<&ID3D12Resource>, retired: &mut Vec<ID3D12Resource>) {
        self.keep_ref_slab_batched(index, resource, None, retired);
    }

    fn keep_ref_slab_batched(
        &self,
        index: u32,
        resource: Option<&ID3D12Resource>,
        slab_pin: Option<std::sync::Arc<crate::shadow::Shadow>>,
        retired: &mut Vec<ID3D12Resource>,
    ) {
        if let Some(old) = self.swap_kept_ref(index, resource) {
            retired.push(old);
        }
        self.note_slab_slot(index, slab_pin);
    }

    /// Pins `resource` in this heap's 4-frame [`DynamicPinRing`] for the
    /// current frame using an already-borrowed [`DYNAMIC_PIN_TLS`] table whose
    /// persistent `last_raw` slot elides even the TLS hash lookup across
    /// repeated calls referencing the same buffer.
    #[inline]
    fn pin_dynamic_ref_with(
        &self,
        frame: u64,
        resource: &ID3D12Resource,
        tls: &mut (u64, u64, usize, FastSet<usize>),
        retired: &mut Vec<ID3D12Resource>,
    ) {
        let raw = windows::core::Interface::as_raw(resource) as usize;
        let heap_id = self.id;
        if tls.0 == heap_id && tls.1 == frame && tls.2 == raw {
            return;
        }
        if tls.0 != heap_id || tls.1 != frame {
            tls.0 = heap_id;
            tls.1 = frame;
            tls.2 = 0;
            tls.3.clear();
        }
        tls.2 = raw;
        if !tls.3.insert(raw) {
            return;
        }
        self.dynamic_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pin(frame, raw, resource, retired);
    }

    /// Pins `resource` in this heap's 4-frame [`DynamicPinRing`] for the
    /// current frame using [`DYNAMIC_PIN_TLS`] to elide both mutex locking and
    /// cross-CCD COM refcount traffic on repeated dynamic slot writes.
    fn pin_dynamic_ref(&self, resource: &ID3D12Resource, retired: &mut Vec<ID3D12Resource>) {
        let frame = crate::frame::current();
        DYNAMIC_PIN_TLS.with(|tls| {
            let mut tls = tls.borrow_mut();
            self.pin_dynamic_ref_with(frame, resource, &mut tls, retired);
        });
    }

    fn swap_kept_ref(&self, index: u32, resource: Option<&ID3D12Resource>) -> Option<ID3D12Resource> {
        use windows::core::Interface;
        let raw = resource.map_or(0, |r| Interface::as_raw(r) as usize);
        let hint = self.kept_raw.get(index as usize)?;
        if hint.load(std::sync::atomic::Ordering::Acquire) == raw {
            return None;
        }
        let slot = self.kept.get(index as usize)?;
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        // The same again: nothing to clone or retire.
        if slot.as_ref().map(Interface::as_raw) == resource.map(Interface::as_raw) {
            return None;
        }
        hint.store(raw, std::sync::atomic::Ordering::Release);
        std::mem::replace(&mut *slot, resource.cloned())
    }

    /// What slot `index` views.
    fn kept_in(&self, index: u32) -> Option<ID3D12Resource> {
        self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Returns the permanent shared dynamic slot holding a null raw buffer SRV
    /// on this view heap, allocating and initializing it once lazily.
    fn shared_null_raw_slot(&self) -> Option<u32> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let cur = self.shared_null_raw.load(Acquire);
        if cur != u32::MAX {
            return Some(cur);
        }
        let slot = self.dynamic_back()?;
        if let Some(src) = cached_null_buffer_view() {
            self.copy_from(slot, src);
        } else {
            null_buffer_view(self.at(slot));
            self.put(slot);
        }
        self.clear_twin(slot);
        match self
            .shared_null_raw
            .compare_exchange(u32::MAX, slot, AcqRel, Acquire)
        {
            Ok(_) => Some(slot),
            Err(existing) => {
                self.release_batch(self.id, std::iter::once((slot, 1)), false);
                Some(existing)
            }
        }
    }

    /// Synchronously writes a bounded raw buffer SRV directly into dynamic
    /// slot `slot` so it is immediately shader-visible across all threads
    /// without waiting for `PENDING_TABLE_COPIES::flush`. Returns `false` if
    /// the clamped range is empty (caller should bind `shared_null_raw_slot`).
    fn write_shared_raw_srv_sync(
        &self,
        slot: u32,
        shadow: &crate::shadow::Shadow,
        offset: u64,
        len: u64,
    ) -> bool {
        let Some(host) = host() else { return false };
        let (range, cut) = raw_range(shadow.width(), offset, len);
        if let Some(cut) = cut {
            RAW_SRV_CUTS[cut as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let Some(range) = range else {
            return false;
        };
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: range.first,
                    NumElements: range.elements,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: `slot` is a live dynamic descriptor slot owned exclusively by
        // this thread until published, and `shadow.buffer` is live.
        unsafe {
            host.device
                .CreateShaderResourceView(&shadow.buffer, Some(&desc), self.at(slot));
        }
        self.put(slot);
        self.clear_twin(slot);
        true
    }

    /// Evicts idle entries from [`HostHeap::shared_root_srvs`] and graduates
    /// GPU-retired slots back to `HostHeap::next`.
    pub(crate) fn prune_shared_root_srvs(&self, cur_frame: u64, force: bool) {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        let shared = &self.shared_root_srvs;
        let last = shared.last_prune_frame.load(Relaxed);
        if !force && cur_frame < last.saturating_add(16) {
            return;
        }
        if !force
            && shared
                .last_prune_frame
                .compare_exchange(last, cur_frame, Acquire, Relaxed)
                .is_err()
        {
            return;
        }
        let idle_limit = if force { 4 } else { SHARED_ROOT_IDLE_FRAMES };
        let mut evicted: Vec<(u64, u32, std::sync::Arc<crate::shadow::Shadow>)> = Vec::new();
        if force || shared.count.load(Relaxed) > 4096 {
            for shard in &shared.shards {
                let mut map = shard.write().unwrap_or_else(|e| e.into_inner());
                map.retain(|_, entry| {
                    let used = entry.last_used_frame.load(Relaxed);
                    if used.saturating_add(idle_limit) < cur_frame {
                        evicted.push((cur_frame, entry.slot, entry.shadow.clone()));
                        false
                    } else {
                        true
                    }
                });
            }
        }
        if !evicted.is_empty() {
            shared.count.fetch_sub(evicted.len(), Relaxed);
            shared.evict_gen.fetch_add(1, Release);
        }
        let (started, finished) = crate::host::submissions();
        let mut freed_slots: Vec<(u32, u32)> = Vec::new();
        let mut dropped_shadows: Vec<std::sync::Arc<crate::shadow::Shadow>> = Vec::new();
        {
            let mut q = shared.quarantine.lock().unwrap_or_else(|e| e.into_inner());
            q.draining.extend(evicted);
            while let Some(&(evict_frame, _, _)) = q.draining.front() {
                if cur_frame < evict_frame.saturating_add(2) {
                    break;
                }
                if let Some((_, slot, shadow)) = q.draining.pop_front() {
                    q.gpu_wait.push_back((started, slot, shadow));
                }
            }
            while let Some(&(retired_sub, _, _)) = q.gpu_wait.front() {
                if finished < retired_sub {
                    break;
                }
                if let Some((_, slot, shadow)) = q.gpu_wait.pop_front() {
                    freed_slots.push((slot, 1));
                    dropped_shadows.push(shadow);
                }
            }
        }
        if !freed_slots.is_empty() {
            self.release_batch(self.id, freed_slots, false);
        }
        drop(dropped_shadows);
    }

    /// Resolves a read-only bounded root SRV `(address, biased)` through this
    /// heap's cross-list persistent [`SharedRootSrvs`] cache, invoking `f` with
    /// `(dynamic_slot, Option<&Arc<Shadow>>)` without cloning `Arc<Shadow>` on
    /// hot hits. Returns `None` if this heap cannot use shared root SRV slots
    /// (sampler heap, raw-twinned heap, or dynamic slots exhausted).
    pub(crate) fn with_shared_root_srv<R>(
        &self,
        address: Option<u64>,
        biased: bool,
        f: impl FnOnce(u32, Option<&std::sync::Arc<crate::shadow::Shadow>>) -> R,
    ) -> Option<R> {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        if self.sampler || self.raw != 0 || host().is_none() {
            return None;
        }
        let a = match address {
            Some(a) if a != 0 => a,
            _ => {
                let slot = self.shared_null_raw_slot()?;
                return Some(f(slot, None));
            }
        };
        let key = a | (u64::from(biased) << 63);
        let shared = &self.shared_root_srvs;
        let cur_frame = crate::frame::current();
        let evict_gen = shared.evict_gen.load(Acquire);
        let cur_egen = crate::shadow::buf_exist_generation();

        // 1. Lock-free thread-local fast path (zero mutex, zero Arc clone/drop).
        // Placed-buffer shadows (`!is_window`) only revalidate when an existing
        // buffer is unregistered or overlapped (`cur_egen`), avoiding global
        // revalidation storms and avoiding loading `buf_layout_generation()` on
        // the ~99% placed-buffer hot path.
        enum TlsState<T> {
            Hit(T),
            Revalidate(std::sync::Arc<SharedRootSlot>),
            Miss,
        }
        let mut f_opt = Some(f);
        let tls_state = TLS_SHARED_ROOT_SRVS.with(|cell| {
            let mut tls = cell.borrow_mut();
            if tls.heap_id != self.id || tls.evict_gen != evict_gen {
                tls.clear();
                tls.heap_id = self.id;
                tls.evict_gen = evict_gen;
                return TlsState::Miss;
            }
            let Some(entry) = tls.get(key) else {
                return TlsState::Miss;
            };
            let gen_ok = if entry.is_window {
                entry.bgen.load(Relaxed) == crate::shadow::buf_layout_generation()
                    && entry.lgen.load(Relaxed) == crate::shadow::loose_generation()
            } else {
                entry.bgen.load(Relaxed) == cur_egen
            };
            if gen_ok {
                if entry.last_used_frame.load(Relaxed).saturating_add(4) <= cur_frame {
                    entry.last_used_frame.store(cur_frame, Relaxed);
                }
                if entry.is_window {
                    crate::shadow::note_loose_root_use(&entry.shadow, a);
                }
                let res = f_opt.take().expect("consumed once")(entry.slot, Some(&entry.shadow));
                TlsState::Hit(res)
            } else {
                TlsState::Revalidate(entry.clone())
            }
        });
        let stale_candidate = match tls_state {
            TlsState::Hit(res) => return Some(res),
            TlsState::Revalidate(entry) => {
                let (chk_bgen, chk_egen, chk_lgen) = crate::shadow::all_layout_generations();
                if let Some(s) = crate::shadow::find(a, 1) {
                    if s.id() == entry.shadow.id() {
                        entry.bgen.store(if entry.is_window { chk_bgen } else { chk_egen }, Relaxed);
                        if entry.is_window {
                            entry.lgen.store(chk_lgen, Relaxed);
                            crate::shadow::note_loose_root_use(&entry.shadow, a);
                        }
                        if entry.last_used_frame.load(Relaxed).saturating_add(4) <= cur_frame {
                            entry.last_used_frame.store(cur_frame, Relaxed);
                        }
                        return Some(f_opt.take().expect("consumed once")(entry.slot, Some(&entry.shadow)));
                    }
                    Some((chk_bgen, chk_egen, chk_lgen, Some(s)))
                } else {
                    Some((chk_bgen, chk_egen, chk_lgen, None))
                }
            }
            TlsState::Miss => None,
        };
        let f = f_opt.take().expect("not consumed on miss");
        let shard_idx = SharedRootSrvs::shard_of(key);

        // 2. Shared shard read path (only when TLS missed, not when revalidating a changed shadow).
        let cur_bgen = crate::shadow::buf_layout_generation();
        if stale_candidate.is_none() {
            let shared_hit = {
                let map = shared.shards[shard_idx].read().unwrap_or_else(|e| e.into_inner());
                map.get(&key).cloned()
            };
            if let Some(entry) = shared_hit {
                let valid = if (entry.is_window
                    && entry.bgen.load(Relaxed) == cur_bgen
                    && entry.lgen.load(Relaxed) == crate::shadow::loose_generation())
                    || (!entry.is_window && entry.bgen.load(Relaxed) == cur_egen)
                {
                    true
                } else {
                    let (chk_bgen, chk_egen, chk_lgen) = crate::shadow::all_layout_generations();
                    if let Some(s) = crate::shadow::find(a, 1)
                        && s.id() == entry.shadow.id()
                    {
                        entry.bgen.store(if entry.is_window { chk_bgen } else { chk_egen }, Relaxed);
                        if entry.is_window {
                            entry.lgen.store(chk_lgen, Relaxed);
                        }
                        true
                    } else {
                        false
                    }
                };
                if valid {
                    if entry.last_used_frame.load(Relaxed).saturating_add(4) <= cur_frame {
                        entry.last_used_frame.store(cur_frame, Relaxed);
                    }
                    if entry.is_window {
                        crate::shadow::note_loose_root_use(&entry.shadow, a);
                    }
                    let res = f(entry.slot, Some(&entry.shadow));
                    let cur_ev = shared.evict_gen.load(Acquire);
                    TLS_SHARED_ROOT_SRVS.with(|cell| {
                        let mut tls = cell.borrow_mut();
                        if tls.heap_id == self.id && tls.evict_gen == cur_ev {
                            tls.insert(key, entry);
                        }
                    });
                    return Some(res);
                }
            }
        }

        // 3. Global cache miss or replaced shadow: resolve & build descriptor outside shard lock.
        let (find_bgen, find_egen, find_lgen, shadow) = match stale_candidate {
            Some((bg, eg, lg, found)) => (bg, eg, lg, found),
            None => {
                let (bg, eg, lg) = crate::shadow::all_layout_generations();
                (bg, eg, lg, crate::shadow::find(a, 1))
            }
        };
        let Some(shadow) = shadow else {
            let slot = self.shared_null_raw_slot()?;
            return Some(f(slot, None));
        };
        let offset = shadow.offset(a);
        let (start_off, raw_len) = if biased {
            let bias = offset & 15;
            (offset - bias, shadow.left(a) + bias)
        } else if offset.is_multiple_of(16) {
            (offset, shadow.left(a))
        } else {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    address = format_args!("{a:#x}"),
                    "a root SRV not on 16 bytes reads zeros"
                );
            });
            let slot = self.shared_null_raw_slot()?;
            return Some(f(slot, Some(&shadow)));
        };
        let force_prune = shared.count.load(Relaxed) >= SHARED_ROOT_MAX_SLOTS;
        self.prune_shared_root_srvs(cur_frame, force_prune);
        let slot = match self.dynamic_back() {
            Some(s) => s,
            None => {
                self.prune_shared_root_srvs(cur_frame, true);
                self.dynamic_back()?
            }
        };
        if !self.write_shared_raw_srv_sync(slot, &shadow, start_off, raw_len) {
            self.release_batch(self.id, std::iter::once((slot, 1)), false);
            let null_slot = self.shared_null_raw_slot()?;
            return Some(f(null_slot, Some(&shadow)));
        }
        let is_window = shadow.is_window();
        let store_bgen = if is_window { find_bgen } else { find_egen };
        let candidate = std::sync::Arc::new(SharedRootSlot {
            slot,
            is_window,
            shadow,
            bgen: std::sync::atomic::AtomicU64::new(store_bgen),
            lgen: std::sync::atomic::AtomicU64::new(find_lgen),
            last_used_frame: std::sync::atomic::AtomicU64::new(cur_frame),
        });
        let mut unused_slot: Option<u32> = None;
        let mut replaced: Option<std::sync::Arc<SharedRootSlot>> = None;
        let chosen = {
            let mut map = shared.shards[shard_idx].write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key)
                && existing.shadow.id() == candidate.shadow.id()
            {
                existing.bgen.store(store_bgen, Relaxed);
                existing.lgen.store(find_lgen, Relaxed);
                existing.last_used_frame.store(cur_frame, Relaxed);
                unused_slot = Some(slot);
                existing.clone()
            } else {
                replaced = map.insert(key, candidate.clone());
                if replaced.is_none() {
                    shared.count.fetch_add(1, Relaxed);
                }
                candidate
            }
        };
        if let Some(extra) = unused_slot {
            self.release_batch(self.id, std::iter::once((extra, 1)), false);
        }
        if let Some(old) = replaced {
            shared.evict_gen.fetch_add(1, Release);
            let mut q = shared.quarantine.lock().unwrap_or_else(|e| e.into_inner());
            q.draining.push_back((cur_frame, old.slot, old.shadow.clone()));
        }
        let res = f(chosen.slot, Some(&chosen.shadow));
        let cur_ev = shared.evict_gen.load(Acquire);
        TLS_SHARED_ROOT_SRVS.with(|cell| {
            let mut tls = cell.borrow_mut();
            if tls.heap_id != self.id || tls.evict_gen != cur_ev {
                tls.clear();
                tls.heap_id = self.id;
                tls.evict_gen = cur_ev;
            }
            tls.insert(key, chosen);
        });
        Some(res)
    }

    /// Batched, thread-local-cached counterpart of [`HostHeap::raw_at`] for
    /// [`crate::draw::State::root_srv_table`]: avoids per-call `GetDesc()`,
    /// caches the CPU-only raw SRV in [`LIST_VIEWS`] keyed by
    /// `(shadow.id(), first, elements, false)`, coalesces copies into
    /// [`PENDING_TABLE_COPIES`], and pins dynamic slots via [`DYNAMIC_PIN_TLS`]
    /// instead of locking `self.kept[index]` + global `RETIRED`.
    pub(crate) fn raw_srv_batched(
        &self,
        index: u32,
        shadow: &crate::shadow::Shadow,
        offset: u64,
        len: u64,
    ) {
        let Some(host) = host() else { return };
        let (range, cut) = raw_range(shadow.width(), offset, len);
        if let Some(cut) = cut {
            RAW_SRV_CUTS[cut as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let Some(range) = range else {
            self.null_raw_batched(index);
            return;
        };
        if !self.sampler && self.raw == 0 && staged_batch(false).is_some() {
            let frame = crate::frame::current();
            let epoch = list_views_generation(frame);
            let cur_pin = (self.id << 32) | (frame & 0xFFFF_FFFF);
            let mut need_pin = index < self.count;
            let staged_ok = PENDING_TABLE_COPIES.with(|pending_cell| {
                let mut pending = pending_cell.borrow_mut();
                LIST_VIEWS.with(|views_cell| {
                    let mut views_guard = views_cell.borrow_mut();
                    if views_guard.is_none() {
                        *views_guard = ListViews::new();
                    }
                    let Some(views) = views_guard.as_mut() else {
                        return false;
                    };
                    if views.epoch != epoch {
                        pending.flush();
                        views.epoch = epoch;
                        views.last_frame = frame;
                        views.clear_entries();
                        views.cbv_next = 0;
                        views.cbv_made.clear();
                        views.raw_next = 0;
                        views.raw_made.clear();
                    }
                    let key = (shadow.id(), range.first, u64::from(range.elements), false);
                    let src_h = if let Some((slot, pinned)) = views.raw_made.get_mut(&key) {
                        let s = *slot;
                        if !need_pin && *pinned != cur_pin {
                            *pinned = cur_pin;
                            need_pin = true;
                        }
                        views.raw_slot(s)
                    } else {
                        if views.raw_next >= ListViews::RAW_SLOTS {
                            pending.flush();
                            views.raw_next = 0;
                            views.raw_made.clear();
                        }
                        let slot = views.raw_next;
                        views.raw_next = slot + 1;
                        let h = views.raw_slot(slot);
                        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV {
                                    FirstElement: range.first,
                                    NumElements: range.elements,
                                    StructureByteStride: 0,
                                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                                },
                            },
                        };
                        // SAFETY: valid CPU-only slot inside this thread's `ListViews::heap`.
                        unsafe {
                            host.device
                                .CreateShaderResourceView(&shadow.buffer, Some(&desc), h);
                        }
                        views.raw_made.insert(key, (slot, if index >= self.count { cur_pin } else { 0 }));
                        need_pin = true;
                        h
                    };
                    pending.push_src(self, Some(&host.device), index, src_h);
                    if !DEFER_TABLE_BATCH.get() {
                        pending.flush();
                    }
                    true
                })
            });
            if staged_ok {
                // One-view root SRV tables bound via `Set*RootDescriptorTable` are
                // never indexed through `SLOT_STRIDES`/`SLOT_TABLE_STRIDES`.
                if index < self.count {
                    self.write_stride(index, 1);
                }
                if need_pin {
                    let mut retired = Vec::new();
                    if index >= self.count {
                        DYNAMIC_PIN_TLS.with(|tls| {
                            let mut tls = tls.borrow_mut();
                            self.pin_dynamic_ref_with(frame, &shadow.buffer, &mut tls, &mut retired);
                        });
                    } else {
                        self.keep_ref_batched(index, Some(&shadow.buffer), &mut retired);
                    }
                    if !retired.is_empty() {
                        crate::host::retire_resources(retired);
                    }
                }
                return;
            }
        }
        self.raw_at(index, &shadow.buffer, offset, len);
    }

    /// Batched counterpart of [`HostHeap::null_raw_at`] using [`PENDING_TABLE_COPIES`].
    pub(crate) fn null_raw_batched(&self, index: u32) {
        if !self.sampler
            && self.raw == 0
            && staged_batch(false).is_some()
            && let Some(src_h) = cached_null_buffer_view()
            && let Some(host) = host()
        {
            PENDING_TABLE_COPIES.with(|pending_cell| {
                let mut pending = pending_cell.borrow_mut();
                pending.push_src(self, Some(&host.device), index, src_h);
                if !DEFER_TABLE_BATCH.get() {
                    pending.flush();
                }
            });
            if index < self.count {
                self.write_stride(index, 0);
            }
            if index < self.count
                || self.kept_raw.get(index as usize).is_some_and(|h| {
                    h.load(std::sync::atomic::Ordering::Acquire) != 0
                })
            {
                self.keep(index, None);
            }
            return;
        }
        self.null_raw_at(index);
    }

    /// Batched, thread-local-cached counterpart of [`HostHeap::raw_uav_at`].
    pub(crate) fn raw_uav_batched(
        &self,
        index: u32,
        shadow: &crate::shadow::Shadow,
        offset: u64,
        len: u64,
    ) {
        let Some(host) = host() else { return };
        let (range, cut) = raw_range(shadow.width(), offset, len);
        if let Some(cut) = cut {
            RAW_UAV_CUTS[cut as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let Some(range) = range else {
            self.null_raw_uav_at(index);
            return;
        };
        if !self.sampler && self.raw == 0 && staged_batch(false).is_some() {
            let frame = crate::frame::current();
            let epoch = list_views_generation(frame);
            let cur_pin = (self.id << 32) | (frame & 0xFFFF_FFFF);
            let mut need_pin = index < self.count;
            let staged_ok = PENDING_TABLE_COPIES.with(|pending_cell| {
                let mut pending = pending_cell.borrow_mut();
                LIST_VIEWS.with(|views_cell| {
                    let mut views_guard = views_cell.borrow_mut();
                    if views_guard.is_none() {
                        *views_guard = ListViews::new();
                    }
                    let Some(views) = views_guard.as_mut() else {
                        return false;
                    };
                    if views.epoch != epoch {
                        pending.flush();
                        views.epoch = epoch;
                        views.last_frame = frame;
                        views.clear_entries();
                        views.cbv_next = 0;
                        views.cbv_made.clear();
                        views.raw_next = 0;
                        views.raw_made.clear();
                    }
                    let key = (shadow.id(), range.first, u64::from(range.elements), true);
                    let src_h = if let Some((slot, pinned)) = views.raw_made.get_mut(&key) {
                        let s = *slot;
                        if !need_pin && *pinned != cur_pin {
                            *pinned = cur_pin;
                            need_pin = true;
                        }
                        views.raw_slot(s)
                    } else {
                        if views.raw_next >= ListViews::RAW_SLOTS {
                            pending.flush();
                            views.raw_next = 0;
                            views.raw_made.clear();
                        }
                        let slot = views.raw_next;
                        views.raw_next = slot + 1;
                        let h = views.raw_slot(slot);
                        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32_TYPELESS,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV {
                                    FirstElement: range.first,
                                    NumElements: range.elements,
                                    StructureByteStride: 0,
                                    CounterOffsetInBytes: 0,
                                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                                },
                            },
                        };
                        // SAFETY: valid CPU-only slot inside this thread's `ListViews::heap`.
                        unsafe {
                            host.device.CreateUnorderedAccessView(
                                &shadow.buffer,
                                None::<&ID3D12Resource>,
                                Some(&desc),
                                h,
                            );
                        }
                        views.raw_made.insert(key, (slot, if index >= self.count { cur_pin } else { 0 }));
                        need_pin = true;
                        h
                    };
                    pending.push_src(self, Some(&host.device), index, src_h);
                    if !DEFER_TABLE_BATCH.get() {
                        pending.flush();
                    }
                    true
                })
            });
            if staged_ok {
                if index < self.count {
                    self.write_stride(index, 1);
                }
                if need_pin {
                    let mut retired = Vec::new();
                    if index >= self.count {
                        DYNAMIC_PIN_TLS.with(|tls| {
                            let mut tls = tls.borrow_mut();
                            self.pin_dynamic_ref_with(frame, &shadow.buffer, &mut tls, &mut retired);
                        });
                    } else {
                        self.keep_ref_batched(index, Some(&shadow.buffer), &mut retired);
                    }
                    if !retired.is_empty() {
                        crate::host::retire_resources(retired);
                    }
                }
                return;
            }
        }
        self.raw_uav_at(index, &shadow.buffer, offset, len);
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view of `len` bytes
    /// of `buffer` from byte `offset` (a multiple of 16): a root SRV with a
    /// size, whose reads past it return zeros instead of reaching whatever
    /// the host placed after the buffer.
    pub(crate) fn raw_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        let Some(host) = host() else { return };
        let Some(range) = raw_view_range(buffer, offset, len, &RAW_SRV_CUTS) else {
            self.null_raw_at(index);
            return;
        };
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: range.first,
                    NumElements: range.elements,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: a slot of our heap and a live buffer covering the range.
        unsafe {
            host.device
                .CreateShaderResourceView(buffer, Some(&desc), self.at(index))
        };
        self.put(index);
        // (Bound by its handle, not read by index.)
        self.clear_twin(index);
        self.write_stride(index, 1);
        self.keep_ref(index, Some(buffer));
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view that reads
    /// zeros.
    pub(crate) fn null_raw_at(&self, index: u32) {
        if let Some(src) = cached_null_buffer_view() {
            self.copy_from(index, src);
        } else {
            null_buffer_view(self.at(index));
            self.put(index);
        }
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.keep(index, None);
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// `len` bytes of `buffer` from byte `offset` (a multiple of 16): a
    /// root UAV with a size, whose accesses past it do nothing instead of
    /// reaching whatever the host placed after the buffer.
    pub(crate) fn raw_uav_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        let Some(host) = host() else { return };
        let Some(range) = raw_view_range(buffer, offset, len, &RAW_UAV_CUTS) else {
            self.null_raw_uav_at(index);
            return;
        };
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: range.first,
                    NumElements: range.elements,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        // SAFETY: a slot of our heap and a live buffer covering the range.
        unsafe {
            host.device.CreateUnorderedAccessView(
                buffer,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 1);
        self.keep_ref(index, Some(buffer));
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// nothing: reads give zeros, writes are dropped.
    pub(crate) fn null_raw_uav_at(&self, index: u32) {
        let Some(host) = host() else { return };
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    NumElements: 1,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        // SAFETY: a slot of our heap; a null resource is allowed with a desc.
        unsafe {
            host.device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.keep(index, None);
    }

    /// The shader-visible handle of slot `index`.
    pub(crate) fn gpu_handle(&self, index: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: self.gpu + u64::from(index) * u64::from(self.step),
        }
    }

    /// Makes slot `index` (a dynamic one) a constant buffer view of host
    /// memory, `size` bytes at `gpu` of `buffer`, which the slot holds.
    ///
    /// The list holds it too, until it is reset; the slot shows it until it
    /// is made again, and a shader that picks the slot by an index it
    /// computes from wrong data reads it through there. The list's scratch
    /// chunks go back to the pool and are freed past its limit: session n02
    /// lost the device to a page fault in the memory of three freed ones.
    pub(crate) fn constant_at(&self, index: u32, buffer: &ID3D12Resource, gpu: u64, size: u32) {
        let Some(host) = host() else { return };
        let bytes = constant_bytes(size);
        let as_raw = self.raw == 0 && victory_shader::emit::heap_cbv_raw();
        let buffer_gpu = if as_raw && bytes > 0 {
            // SAFETY: a live buffer that holds the range.
            unsafe { buffer.GetGPUVirtualAddress() }
        } else {
            0
        };
        write_heap_cbv(&host.device, buffer, buffer_gpu, gpu, bytes, as_raw, self.at(index));
        self.put(index);
        // A program that reads it as raw bytes reads its twin.
        let twin = self.twin(index).filter(|_| bytes > 0);
        if let Some(twin) = twin {
            // SAFETY: a live buffer that holds the range.
            let first = (gpu - unsafe { buffer.GetGPUVirtualAddress() }) / 4;
            let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: first,
                        NumElements: bytes / 4,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            // SAFETY: as above, and a slot of our heaps.
            unsafe { host.device.CreateShaderResourceView(buffer, Some(&raw), twin) };
        }
        self.twin_made(index, twin.is_some());
        self.write_stride(index, heap_cbv_stride_word(bytes, as_raw));
        // After the descriptor: what it showed is let go when nothing shows
        // it any more.
        self.keep_ref(index, Some(buffer));
    }

    /// Batched [`HostHeap::constant_at`] for slots sharing the same `buffer`
    /// (with precomputed `buffer_gpu`). Stages up to 64 consecutive slots in
    /// a thread-local CPU-only heap and flushes each contiguous run with one
    /// `CopyDescriptorsSimple` (plus one for raw twins), preserving exact slot
    /// order when an index repeats.
    pub(crate) fn constant_slots_batch(
        &self,
        buffer: &ID3D12Resource,
        buffer_gpu: u64,
        slots: &[(u32, u64, u32)],
    ) {
        if slots.is_empty() {
            return;
        }
        let Some(host) = host() else { return };
        let Some((stage_start, stage_step)) = staged_batch(self.sampler) else {
            for &(index, gpu, size) in slots {
                self.constant_at(index, buffer, gpu, size);
            }
            return;
        };
        const BATCH: u32 = 64;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let twins_len = self.twins.len() as u32;
        let as_raw = self.raw == 0 && victory_shader::emit::heap_cbv_raw();
        let mut run_start = 0u32;
        let mut run_len = 0u32;
        let mut run_twin = false;
        let mut retired = Vec::new();
        let mut flush = |start: u32, len: u32, has_twin: bool| {
            if len == 0 {
                return;
            }
            #[cfg(feature = "diagnostics")]
            {
                let now = crate::host::coarse_ms() as u32;
                for k in 0..len {
                    if let Some(w) = self.written.get((start + k) as usize) {
                        w.store(now, std::sync::atomic::Ordering::Relaxed);
                    }
                    if has_twin
                        && let Some(w) = self.written.get((self.raw + start + k) as usize)
                    {
                        w.store(now, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            let cbv_src = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: stage_start };
            let cbv_dst = self.cpu(start);
            // SAFETY: `len <= BATCH` staged CBVs exist in this thread's heap and fit in `self`.
            unsafe { host.device.CopyDescriptorsSimple(len, cbv_dst, cbv_src, kind) };
            if has_twin {
                let twin_src = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: stage_start + BATCH as usize * stage_step,
                };
                let twin_dst = self.cpu(self.raw + start);
                // SAFETY: `len <= BATCH` staged raw SRV twins exist and fit in `self.raw`.
                unsafe { host.device.CopyDescriptorsSimple(len, twin_dst, twin_src, kind) };
            }
            for k in 0..len {
                let idx = start + k;
                if has_twin {
                    if let Some(shown) = self.twins.get(idx as usize) {
                        shown.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                } else {
                    self.clear_twin(idx);
                }
                self.keep_ref_batched(idx, Some(buffer), &mut retired);
            }
        };
        for &(index, gpu, size) in slots {
            let bytes = constant_bytes(size);
            let want_twin = index < twins_len && bytes > 0;
            if run_len > 0 && (run_len == BATCH || index != run_start + run_len || want_twin != run_twin) {
                flush(run_start, run_len, run_twin);
                run_len = 0;
            }
            if run_len == 0 {
                run_start = index;
                run_twin = want_twin;
            }
            let k = run_len as usize;
            let cbv_handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: stage_start + k * stage_step,
            };
            write_heap_cbv(&host.device, buffer, buffer_gpu, gpu, bytes, as_raw, cbv_handle);
            if want_twin {
                let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: (gpu - buffer_gpu) / 4,
                            NumElements: bytes / 4,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                let twin_handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: stage_start + (BATCH as usize + k) * stage_step,
                };
                // SAFETY: live buffer covering range and valid staging slot.
                unsafe { host.device.CreateShaderResourceView(buffer, Some(&raw), twin_handle) };
            }
            self.write_stride(index, heap_cbv_stride_word(bytes, as_raw));
            run_len += 1;
        }
        flush(run_start, run_len, run_twin);
        let _ = flush;
        if !retired.is_empty() {
            crate::host::retire_resources(retired);
        }
    }

    /// Renderer port 5 (`crate::port_cbv`): makes slot `index` (a dynamic
    /// one) show the constant buffer of `size` bytes at `gpu` of `buffer`
    /// (title memory in place) with nothing copied: its raw twin a raw view
    /// of those bytes, which translated shaders read; the slot itself a
    /// constant buffer view of them where that can be (on 256 bytes), else a
    /// null one. Whether the twin was made (`false`: the caller copies the
    /// bytes as before).
    pub(crate) fn constant_raw_at(&self, index: u32, buffer: &ID3D12Resource, gpu: u64, size: u32) -> bool {
        let Some(host) = host() else { return false };
        let Some(twin) = self.twin(index) else { return false };
        // SAFETY: a live buffer.
        let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
        let Some((cbv, Some(raw))) = constant_descs(base, width, gpu, size) else {
            return false;
        };
        // SAFETY: slots of our heaps; the ranges lie in the live buffer (a
        // zero location makes a null constant buffer view).
        unsafe {
            host.device.CreateConstantBufferView(Some(&cbv), self.at(index));
            host.device.CreateShaderResourceView(buffer, Some(&raw), twin);
        }
        self.put(index);
        self.twin_made(index, true);
        self.write_stride(index, 0);
        self.keep(index, Some(buffer.clone()));
        true
    }

    /// Where a descriptor for slot `index` is made, then [`HostHeap::put`]:
    /// a slot of this thread's in a heap the card does not see
    /// ([`staged`]), or the slot itself.
    fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
    }

    /// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
    /// `index`.
    fn put(&self, index: u32) {
        self.copy_to(index, 0);
    }

    /// The raw twin this thread made last goes to that of slot `index`.
    fn put_twin(&self, index: u32) {
        if self.twin(index).is_some() {
            self.copy_to(self.raw + index, 1);
        }
    }

    fn copy_to(&self, to: u32, which: u32) {
        #[cfg(feature = "diagnostics")]
        if let Some(written) = self.written.get(to as usize) {
            written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
        }
        let (Some(from), Some(host)) = (staged(self.sampler, which), host()) else {
            return; // made in place
        };
        let kind = if self.sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        // SAFETY: a slot of our heap, and one of this thread's heap slots.
        unsafe { host.device.CopyDescriptorsSimple(1, self.cpu(to), from, kind) };
    }

    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.cpu + index as usize * self.step as usize,
        }
    }

    /// The records last seen of the title's heap, `step` bytes each, held for
    /// threads that compare what they read of its changed pages beside one
    /// another ([`Copied::changes`]; `super::sync_heaps`: the title copies
    /// records into its heap as bytes).
    ///
    /// The page says only that something on it was written, and `mirror`
    /// by itself would take every buffer or placed-texture record on it for
    /// newly written each time (it leaves such a slot unmade until a draw
    /// or a pass uses it): the texture queue's entry for the slot would
    /// start again, and the buffer pass would look at 2,048 slots for one
    /// that changed.
    pub(crate) fn copied_begin(&self, step: usize) -> Copied<'_> {
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        if copied.is_empty() {
            // Nothing there: a slot never looked at that holds nothing is
            // as it was.
            copied.resize(self.count as usize * step, 0);
        }
        let (at, len) = (copied.as_mut_ptr(), copied.len());
        Copied { at, len, step, _held: copied }
    }

    /// Whether new records of draws' tables are left to the draws
    /// (`VICTORY_HEAP_SYNC=all`: every new record is mirrored at once, as
    /// it first was).
    ///
    /// Whether a draw read title slot `index` through a table within the
    /// last few frames before `frame` ([`HostHeap::tabled`]): what it holds
    /// is such a draw's to make.
    pub(crate) fn copied_tabled(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        stamp != 0 && now.wrapping_sub(stamp) & !TABLED_READ <= COPIED_FRAMES
    }

    /// New records the title copied into slots `slots` in `frame` wait for
    /// the draw that may read them through a table.
    pub(crate) fn copied_wait(&self, frame: u64, slots: Vec<u32>) {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).push_back((frame, slots));
    }

    /// The slots that have waited long enough at `frame`
    /// ([`HostHeap::copied_wait`]), each once.
    pub(crate) fn copied_before(&self, frame: u64) -> Vec<u32> {
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while waiting.front().is_some_and(|(written, _)| written + COPIED_GRACE <= frame) {
            out.extend(waiting.pop_front().into_iter().flat_map(|(_, slots)| slots));
        }
        drop(waiting);
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Makes host slot `index` from the record the title has at `handle`
    /// if it changed since, and returns the view recorded there. Buffer
    /// views are made only for draws (`for_draw`), which also copy their
    /// data: a host copy of a buffer is made on first use.
    pub(crate) fn mirror(&self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
        self.mirror_inner(index, handle, for_draw, None, None)
    }

    /// Zero-clone counterpart of [`HostHeap::mirror`]: borrows `&View` directly
    /// from the descriptor store on the lock-free `self.quick` fast path (the
    /// 99% direct-table hit case) instead of cloning a 128-byte [`View`].
    pub(crate) fn mirror_with<R>(
        &self,
        index: u32,
        handle: u64,
        for_draw: bool,
        mut f: impl FnMut(&View) -> R,
    ) -> Option<R> {
        if index < self.count
            && let Some([_, i, generation]) = super::record_at(handle)
            && self.quick.get(index as usize).is_some_and(|k| {
                k.load(Ordering::Acquire) == (u64::from(generation) << 32 | u64::from(i))
            })
            && let Some(out) = super::with_view_at(i, generation, &mut f)
        {
            return Some(out);
        }
        self.mirror(index, handle, for_draw).map(|v| f(&v))
    }

    /// As [`HostHeap::mirror`], buffering [`TextureQueue`] `WRITE` updates into
    /// `batch` to reduce lock contention across bulk descriptor loops.
    #[allow(dead_code)]
    pub(crate) fn mirror_batched(
        &self,
        index: u32,
        handle: u64,
        for_draw: bool,
        batch: &mut QueueBatch,
    ) -> Option<View> {
        self.mirror_inner(index, handle, for_draw, Some(batch), None)
    }

    fn mirror_inner(
        &self,
        index: u32,
        handle: u64,
        for_draw: bool,
        batch: Option<&mut QueueBatch>,
        retired: Option<&mut Vec<ID3D12Resource>>,
    ) -> Option<View> {
        if index >= self.count {
            // Diagnostic (NVIDIA heap cap): the highest title slot past the
            // host heap seen so far.
            static HIGHEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if HIGHEST.fetch_max(index, std::sync::atomic::Ordering::Relaxed) < index {
                tracing::warn!(
                    index,
                    count = self.count,
                    for_draw,
                    "title slot past the host heap"
                );
            }
            return None;
        }
        // Made from this record, and nothing has changed it: most of the
        // asks, from five recording threads, behind one lock while another
        // held it to make a descriptor (15 % of a recording thread's time in
        // the opening, profile cpu-1).
        if let Some([_, i, generation]) = super::record_at(handle)
            && self.quick.get(index as usize).is_some_and(|k| {
                k.load(Ordering::Acquire) == (u64::from(generation) << 32 | u64::from(i))
            })
            && let Some(view) = view_at(i, generation)
        {
            return Some(view);
        }
        let held = self.made.lock(index);
        // A competing mirror may have published a newer record while we waited.
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let key = u64::from(generation) << 32 | u64::from(i);
        let shown = self.made.get(index).unwrap_or(0);
        let record = (tag == VIEW_TAG).then(|| super::with_view_at(i, generation, |v| {
            (v.clone(), view_address(v).unwrap_or(0))
        })).flatten();
        self.write_view_address(index, record.as_ref().map_or(0, |r| r.1));
        let Some((view, _)) = record else {
            // Not a view of ours (never written, or of a resource the
            // title released): nothing to read.
            if shown != 0 {
                self.quick_is(index, 0);
                self.made.set(index, 0);
                self.write_stride(index, 0);
                self.make_null_with(index, retired);
                self.note_tlas_slot(index, None);
                let _ = self.note_buffer_inner(index, None, false, batch, true);
            } else if for_draw {
                // Left for later and stale since: out of the sets and the stride table.
                let _ = self.note_buffer_inner(index, None, false, batch, true);
            }
            return None;
        };
        if shown != key {
            // Views of other textures in the memory this one describes
            // are stale: their host slots read nothing from here on, and
            // let go of the host copies they held.
            // (When this slot's lock is let go: a lock at a time.)
            let (stale, stride_word) = self.note_buffer_inner(index, Some(&view), for_draw, batch, false);
            // A view of a texture object that has no host copy yet waits
            // for it, as buffer views wait for a draw: the slot is made
            // when the texture is first used (`super::make_waiting`), or
            // here when a draw reads the slot through a table.
            let waiting = if for_draw { None } else { view.waiting_texture() };
            if let Some(texture) = waiting {
                super::wait_for(texture, handle);
            }
            let later = !for_draw && (view.is_buffer() || waiting.is_some());
            // Another view of the placed texture the slot shows already (a
            // title that streams a texture in writes its view again with
            // more mips each time some arrive): the slot goes on showing
            // the old view until a draw or the texture pass makes the new
            // one and uploads what it shows. Made null here, the texture
            // read as nothing for as long as it waited in the queue, every
            // time it got sharper.
            if later
                && let Some(old) = view_at(shown as u32, (shown >> 32) as u32)
            {
                let kin = kin(&old, &view);
                if kin == Kin::Same {
                    KEPT_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                // And of another texture that can stand for it
                // ([`keep_shown`]): black, then grey for a frame or two is
                // what popped.
                if is_texture_view(&old) {
                    let kept = kept_meanwhile(&old, &view);
                    rewritten(kin, kept);
                    if kept {
                        drop(held);
                        self.unmake_stale(index, stale);
                        return Some(view);
                    }
                }
            }
            // A texture made while lists sent before it may still run: those
            // read this slot by index, and must not find it ([`show_new_later`]).
            // The slot shows what it showed (or the neutral texture), and the
            // new view when they have all run.
            if !later
                && !self.sampler
                && show_new_later()
                && is_texture_view(&view)
                && let Some(after) = begun_before(&view)
            {
                // Asked again (each draw that reads the slot, each pass)
                // while it waits: nothing more to do.
                let own = (std::ptr::from_ref(self) as usize, index, key);
                if !NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner()).insert(own) {
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                let old = view_at(shown as u32, (shown >> 32) as u32);
                let kept = old.is_some_and(|old| kept_meanwhile(&old, &view));
                if shown == 0 || !kept {
                    #[cfg(feature = "diagnostics")]
                    note_before(index, shown, "neutral, new texture");
                    self.quick_is(index, 0);
                    self.made.set(index, 0);
                    self.write_stride(index, 0);
                    let kept = neutral_for(&view, self.at(index));
                    self.put(index);
                    self.clear_twin(index);
                    self.keep(index, kept);
                }
                let late = Some(crate::frame::current());
                let flip = Flip { after, heap: std::ptr::from_ref(self) as usize, index, handle, key, late };
                FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
                NEW_LATER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                drop(held);
                self.unmake_stale(index, stale);
                return Some(view);
            }
            #[cfg(feature = "diagnostics")]
            if !self.sampler && is_texture_view(&view) {
                note_before(index, shown, if later { "null, waits" } else { "at once" });
            }
            self.quick_is(index, 0);
            self.made.set(index, if later { 0 } else { key });
            if !self.sampler {
                // Clear before replacing the GPU heap descriptor so no shader
                // running concurrently sees a stale or deferred type/stride
                // paired with an incompatible or null stand-in view.
                self.write_stride(index, 0);
            }
            let is_sampler_view = matches!(view, View::Sampler(_) | View::ConsoleSampler(_));
            let kind_mismatch = is_sampler_view != self.sampler;
            let (kept, slab_pin) = if later || kind_mismatch {
                (None, None)
            } else {
                match make_twinned_pinned(&view, self.at(index), self.twin(index)) {
                    Some((k, pin)) => (Some(k), pin),
                    None => (None, None),
                }
            };
            let stand_in = if kept.is_none() && !self.sampler {
                neutral_for(&view, self.at(index))
            } else {
                None
            };
            if kept.is_some() || !self.sampler {
                self.put(index);
            }
            self.twin_made(index, kept.is_some() && twinned(&view));
            if !self.sampler && kept.is_some() {
                self.write_stride(index, stride_word);
            }
            match retired {
                Some(buf) => self.keep_slab_batched(index, kept.flatten().or(stand_in), slab_pin, buf),
                None => self.keep_slab(index, kept.flatten().or(stand_in), slab_pin),
            }
            self.note_tlas_slot(index, if later || kind_mismatch { None } else { tlas_view_va(&view) });
            if kind_mismatch {
                self.made.set(index, 0);
            }
            self.quick_is(index, if later || kind_mismatch { 0 } else { key });
            drop(held);
            self.unmake_stale(index, stale);
        }
        Some(view)
    }

    /// Tracks or removes a slot holding a `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE`
    /// view for live host-TLAS descriptor refresh. Guarded by lock-free `in_tlas`
    /// so non-TLAS descriptor mirrors never touch `tlas_slots`.
    fn note_tlas_slot(&self, index: u32, console_va: Option<u64>) {
        if let Some(va) = console_va {
            let mut slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            slots.insert(index, va);
            self.in_tlas.put(index);
            self.has_tlas_slots.store(true, std::sync::atomic::Ordering::Release);
        } else if self.has_tlas_slots.load(std::sync::atomic::Ordering::Acquire) && self.in_tlas.contains(index) {
            let mut slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            if self.in_tlas.remove(index) {
                slots.remove(&index);
                if slots.is_empty() {
                    self.has_tlas_slots.store(false, std::sync::atomic::Ordering::Release);
                }
            }
        }
    }

    /// Appends every console TLAS GPU VA currently referenced by a live slot in
    /// this heap.
    pub(crate) fn collect_tlas_views(&self, out: &mut std::collections::HashSet<u64>) {
        if self.sampler || !self.has_tlas_slots.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
        out.extend(slots.values().copied());
    }

    /// Rewrites every live RTAS descriptor slot targeting `console_va` to point
    /// at the newly built or resized host DXR TLAS `host_va`.
    pub(crate) fn refresh_tlas(&self, console_va: u64, host_va: u64, kept: &ID3D12Resource) {
        if self.sampler || !self.has_tlas_slots.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let matching: Vec<u32> = {
            let slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
            slots
                .iter()
                .filter_map(|(&idx, &va)| (va == console_va).then_some(idx))
                .collect()
        };
        if matching.is_empty() {
            return;
        }
        let Some(host) = host() else { return };
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV {
                    Location: host_va,
                },
            },
        };
        for index in matching {
            let _held = self.made.lock(index);
            let still_matches = {
                let slots = self.tlas_slots.lock().unwrap_or_else(|e| e.into_inner());
                slots.get(&index) == Some(&console_va)
            };
            if !still_matches {
                continue;
            }
            // SAFETY: valid heap slot and live host TLAS GPU VA.
            unsafe {
                host.device.CreateShaderResourceView(
                    None::<&ID3D12Resource>,
                    Some(&desc),
                    self.at(index),
                );
            }
            self.put(index);
            self.keep(index, Some(kept.clone()));
        }
    }

    /// Whether slot `index` was made from no record: what [`HostHeap::mirror`]
    /// would find before it did nothing for one that holds no view.
    pub(crate) fn shows_none(&self, index: u32) -> bool {
        self.made.get(index).unwrap_or(0) == 0 && !self.addressed.contains(index)
    }

    /// Slot `index` is made from record `key` and stays so (0: not). Under
    /// the lock of `made`.
    fn quick_is(&self, index: u32, key: u64) {
        if let Some(quick) = self.quick.get(index as usize) {
            quick.store(key, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether slot `index` is backed by a made host descriptor (tests).
    #[cfg(test)]
    pub(crate) fn made(&self, index: u32) -> bool {
        self.made.get(index).is_some_and(|key| key != 0)
    }

    /// Whether host slot `index` shows `buffer`; `None` if it shows no
    /// resource (diagnostics).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn shows(&self, index: u32, buffer: &ID3D12Resource) -> Option<bool> {
        use windows::core::Interface;
        let kept = self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner());
        Some(kept.as_ref()?.as_raw() == buffer.as_raw())
    }

    /// What the queue of textures picked by index knows of title slot
    /// `index` at `frame`, in a few words (diagnostics).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn texture_slot_state(&self, index: u32, frame: u64) -> String {
        self.queue(super::queue_site::OTHER).slot_state(index, frame)
    }

    /// The view host slot `index` was made from, in a few words, with the
    /// title and host addresses of a buffer view (diagnostics). "null" for
    /// a slot never made or left null.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn describe_slot(&self, index: u32) -> Option<String> {
        let key = self.made.get(index)?;
        if key == 0 {
            return Some("null".into());
        }
        let view = view_at(key as u32, (key >> 32) as u32)?;
        let mut text: String = format!("{view:?}").chars().take(120).collect();
        if let Some((address, len)) = buffer_range(&view) {
            let host = crate::shadow::find(address, len.max(1)).map(|s| s.gpu(address));
            text.push_str(&format!(" title {address:#x}+{len:#x} host {host:#x?}"));
        }
        Some(text)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/descriptor/host.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/descriptor/host/zero_alloc_tests.rs"]
mod zero_alloc_tests;

#[cfg(test)]
#[path = "../../tests/unit/descriptor/host/bake_flip_tests.rs"]
mod bake_flip_tests;

#[cfg(all(test, windows))]
#[path = "../../tests/unit/descriptor/host/shared_placed_tests.rs"]
mod shared_placed_tests;

#[cfg(all(test, windows))]
#[path = "../../tests/unit/descriptor/host/audit_regressions.rs"]
mod audit_regressions;

#[cfg(test)]
#[path = "../../tests/unit/descriptor/host/view_limit_tests.rs"]
mod view_limit_tests;

#[cfg(test)]
#[path = "../../tests/unit/descriptor/host/changed_records_tests.rs"]
mod changed_records_tests;

#[cfg(test)]
#[path = "../../tests/unit/descriptor/host/perf_screen.rs"]
mod perf_screen;
