//! Command allocators and command lists.
//!
//! The title's inlined code writes packets into a list only while its put
//! pointer is below a limit, and calls the list's method otherwise. Our
//! lists keep the pointer and every limit at zero, so every command reaches
//! the table as a call.
//!
//! Each list records onto a host command list as its methods are called
//! (decision 0007); draw state lives in `crate::draw`. Methods not
//! written yet log once with their caller, so a run lists what to do next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::mem::offset_of;

use crate::object::{
    self, ALLOCATOR, E_INVALIDARG, HRESULT, Iid, LIST, Object, S_OK, Table, This, guid,
};
use crate::queue::Written;
use crate::resource::PAGEABLE_IIDS;

#[cfg(windows)]
pub(crate) mod thin;

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Allocator {
    object: Object,
    kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
struct List {
    object: Object,
    kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    put: [u64; 5],
    reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; the host list the
    /// calls record into (decision 0007), and the draw state the title set.
    uploads: std::sync::Mutex<Vec<Upload>>,
    #[cfg(windows)]
    host: Option<crate::host::HostList>,
    #[cfg(windows)]
    state: std::sync::Mutex<crate::draw::State>,
    /// The parts of the recording before `host`, in order, each closed: the
    /// list is cut at its waits for memory values ([`cut`]).
    #[cfg(windows)]
    earlier: Vec<Part>,
    /// The waits recorded before the first work of `host`: the queue stands
    /// at them before it runs `host`.
    #[cfg(windows)]
    gate: Vec<ValueWait>,
    /// With `VICTORY_THIN=1`, of a list the title has: what it wrote down
    /// ([`thin`]; then there is no `host`).
    #[cfg(windows)]
    thin: thin::Front,
    /// Adjacent narrowed enhanced barriers buffered until the next GPU work
    /// command, `cut`, or `close` (`VICTORY_LIST_COALESCE_BARRIERS`).
    #[cfg(windows)]
    pending_narrow: Vec<CompactBarrier>,
}

/// One part of a title list cut at its waits: the waits the queue stands
/// at, then the host list that runs once they are met.
#[cfg(windows)]
struct Part {
    waits: Vec<ValueWait>,
    host: crate::host::HostList,
}
const _: () = assert!(offset_of!(List, put) == 0x18);
const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU.
#[cfg(windows)]
pub(crate) fn with_state(
    this: This,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    with_state_on(host_list(this), this, std::any::type_name_of_val(&f), f);
}

/// As [`with_state`], for a call that only changes what the next draw or
/// dispatch binds, which records nothing until then: not counted as a title
/// call ([`crate::host::HostList::title_call`]); an indirect execution held
/// back may still be joined if the binding stays as it was
/// ([`crate::indirect::merge`]).
#[cfg(windows)]
fn with_binding(this: This, f: impl FnOnce(&mut crate::draw::State)) {
    with_state_on(host_list_held(this), this, std::any::type_name_of_val(&f), |_, s| f(s));
}

/// As [`with_state`], for a call that sets state straight onto the host
/// list and records no work (viewports, scissors, targets, the topology): a
/// mesh pipeline bound stays bound (`crate::mesh_rest`), so the state set
/// between mesh dispatches binds nothing again.
#[cfg(windows)]
fn with_set_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    let list = host_list_held(this);
    if let Some(list) = list {
        list.title_call_keeping_mesh();
    }
    with_state_on(list, this, std::any::type_name_of_val(&f), f);
}

/// As [`with_state`], with `list`, the host list of `this` as it was taken.
/// `method`: the type name of the call's closure, which names the method
/// (`VICTORY_CALL_STATS=1`, [`crate::copystat::by_method`]).
#[cfg(windows)]
fn with_state_on(
    list: Option<&crate::host::HostList>,
    this: This,
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))] method: &'static str,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    let Some(list) = list else { return };
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    f(list, &mut state.lock().unwrap_or_else(|e| e.into_inner()));
    #[cfg(feature = "diagnostics")]
    {
        crate::copystat::recorded(started);
        crate::copystat::by_method(method, started);
    }
}

/// Work of ours at a place in a title list (DLSS in place of the title's
/// FidelityFX upscaling, `crate::streamline`): it is given the host list
/// there and says whether it recorded into it; if it did, what the title set
/// is set again before the title's next draw or dispatch.
#[cfg(windows)]
pub(crate) type External = Box<dyn FnOnce(&crate::host::HostList) -> bool + Send>;

/// Runs `work` at this place of title list `this`: now, or, with
/// `VICTORY_THIN=1`, when the list's calls are translated (in their order).
/// False if the list records nowhere.
#[cfg(windows)]
pub(crate) fn external(this: This, work: External) -> bool {
    if this.is_null() {
        return false;
    }
    let work = match thin::put_external(this, work) {
        Ok(()) => return true,
        Err(work) => work,
    };
    if host_list(this).is_none() {
        return false;
    }
    run_external(this, work);
    true
}

/// [`external`]'s work on the list that records `this`'s calls.
#[cfg(windows)]
fn run_external(this: This, work: External) {
    with_state(this, |host, state| {
        host.flush_pending_barriers();
        if work(host) {
            state.replay(host);
        }
    });
}

/// The submission of `lists` has run: each gives its descriptor tables'
/// slots back ([`crate::draw::State::tables_done`]). A list cut at waits
/// keeps them: its state goes with its last part.
#[cfg(windows)]
pub(crate) fn tables_done(lists: &[This]) {
    for &this in lists {
        if this.is_null() {
            continue;
        }
        // SAFETY: the title passes our lists.
        let list = unsafe { &*this.cast::<List>() };
        if list.earlier.is_empty() {
            // An attached recording can still be submitted again. Preserve
            // owners until the recycled slots are overwritten, as before.
            list.state.lock().unwrap_or_else(|e| e.into_inner()).tables_done(false);
        }
    }
}

/// The host list behind a title list, if there is a host GPU, for a call
/// that records into it: counted as a title call, which records an
/// indirect execution held back first ([`crate::host::HostList::title_call`]).
#[cfg(windows)]
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    flush_pending_narrow(this);
    let list = host_list_held(this)?;
    list.title_call();
    Some(list)
}

/// As [`host_list`], not counted as a title call and recording nothing:
/// for an indirect execution, which may join the one held back
/// ([`crate::indirect::merge`]), and for calls that only change the binding
/// ([`with_binding`]).
#[cfg(windows)]
fn host_list_held<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

/// Records a hardware RT acceleration-structure operation onto title list
/// `this`, honouring `VICTORY_THIN=1` ordering when enabled.
#[cfg(windows)]
pub(crate) fn record_hwrt(this: This, op: crate::hwrt::HwRtOp) {
    if this.is_null() {
        return;
    }
    if thin::on() {
        thin::record_hwrt(this, op);
    } else {
        with_state(this, |list, state| crate::hwrt::execute_op(list, state, op));
    }
}

/// The host side of a submitted list, taken from it: a queue that waits
/// for a fence runs it later, and the title may reset the list meanwhile.
/// With it go the upload memory and the dynamic descriptor slots its
/// commands name, kept until it has run.
#[cfg(windows)]
pub(crate) struct Detached {
    host: crate::host::HostList,
    _uploads: Vec<Upload>,
    _state: crate::draw::State,
}

#[cfg(windows)]
impl Detached {
    pub(crate) fn from_host(host: crate::host::HostList) -> Self {
        Self { host, _uploads: Vec::new(), _state: Default::default() }
    }

    pub(crate) fn host(&self) -> &crate::host::HostList {
        &self.host
    }

    /// Releases only dynamic descriptor slots after the host fence completes.
    pub(crate) fn release_landed_slots(&mut self) {
        self._state.release_landed_slots();
    }

    /// Releases this list's dynamic descriptor slots once its GPU submission
    /// has completed, without waiting for the full `bury_lag` allocator delay.
    pub(crate) fn release_tables(&mut self) {
        // The submitted host recording was taken from the title list.
        self._state.tables_done(true);
    }

    /// Drains this list's dynamic descriptor ranges into `out` so a relay wave
    /// can coalesce and release all completed lists' slots in one batch.
    pub(crate) fn take_tables(&mut self, out: &mut Vec<(usize, u64, u32, u32)>) {
        self._state.take_tables(out, true);
    }

    /// Gives the list's scratch chunks to the next lists once its submission has landed
    /// ([`crate::host::HostList::release_scratch`]), like [`Self::release_tables`].
    pub(crate) fn release_scratch(&self) {
        self.host.release_scratch();
    }
}

/// Sorts `(heap, id, first, count)` dynamic descriptor releases and merges
/// strictly adjacent spans on the same `(heap, id)` so `HostHeap::release_batch`
/// acquires locks once per contiguous run instead of once per slab/list.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn coalesce_dynamic_ranges(ranges: &mut Vec<(usize, u64, u32, u32)>) {
    ranges.retain(|&(_, _, _, n)| n > 0);
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|&(heap, id, first, _)| (heap, id, first));
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (heap, id, first, n) = ranges[read];
        let (p_heap, p_id, p_first, p_n) = ranges[write];
        if p_heap == heap
            && p_id == id
            && p_first.checked_add(p_n) == Some(first)
            && let Some(merged) = p_n.checked_add(n)
        {
            ranges[write].3 = merged;
        } else {
            write += 1;
            ranges[write] = (heap, id, first, n);
        }
    }
    ranges.truncate(write + 1);
}

/// A host list that has run and waits to be used again, the bytes of
/// upload memory it keeps, and when it was put there ([`idle_trim`]).
#[cfg(windows)]
struct Idle(crate::host::HostList, u64, u64);

// SAFETY: D3D12 objects are free-threaded, and an idle list is touched by
// nobody until it is taken out again.
#[cfg(windows)]
unsafe impl Send for Idle {}

/// Host lists that have run, reset and ready to record: the host side of
/// a list a queue held, or of a part of a list cut at a wait, is taken
/// from the title's list at its submission, and the title's list needs
/// another. Each was made new and thrown away after its run: a hundred a
/// frame in gameplay, each two command allocators and two lists, and for
/// four in ten a budget and an argument buffer (run 61: "104 host lists
/// made 21.2 ms" a frame, and the graphics kernel's time to free them).
#[cfg(windows)]
static IDLE: std::sync::Mutex<(Vec<Idle>, u64)> = std::sync::Mutex::new((Vec::new(), 0));

/// Separate idle pool for `D3D12_COMMAND_LIST_TYPE_COMPUTE` host lists
/// (`VICTORY_ASYNC_COMPUTE=1`). Direct and Compute lists are never mixed.
#[cfg(windows)]
static COMPUTE_IDLE: std::sync::Mutex<(Vec<Idle>, u64)> = std::sync::Mutex::new((Vec::new(), 0));

/// Returns `true` when guest command list `kind` should execute on the host's
/// dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue (`VICTORY_ASYNC_COMPUTE=1`).
#[cfg(windows)]
#[inline]
fn want_compute_list(kind: u32) -> bool {
    kind == 2 && crate::host::async_compute_enabled()
}

/// The most host lists kept idle (128 were too few: flights land several at
/// a time, so lists were thrown away and others made in the same frame, with
/// their preludes and buffers, 12 % of the submitting thread in the opening,
/// profile cpu-1), and the most upload memory they may keep
/// between them (a list keeps scratch chunks over a reset only while lists
/// do not share them, `VICTORY_SCRATCH_POOL=0`).
#[cfg(windows)]
const IDLE_MOST: (usize, u64) = (1024, 256 << 20);

/// Maximum pooled idle [`HostList`] count: tightened on <= 32 GiB hosts (`M4`)
/// so bursts do not retain hundreds of bloated `ID3D12CommandAllocator`s.
#[cfg(windows)]
fn idle_list_limit() -> usize {
    if crate::residency::limited_host_ram() {
        256
    } else {
        IDLE_MOST.0
    }
}

/// For the memory bench (`crate::host::membench`): the host lists idle in
/// [`IDLE`] and the scratch bytes they keep.
#[cfg(all(windows, test))]
pub(crate) fn idle() -> (usize, u64) {
    let idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
    (idle.0.len(), idle.1)
}

/// Warm reserve count and idle age threshold (ms) for [`trim_idle`].
/// When host commit is not critical, RAM is > 16 GiB, and `physical_free >= 2 GiB`,
/// retain a bounded warm working set (`64` lists, `6 s` rest); when `physical_free < 2 GiB`,
/// `critical_commit`, or `small_ram`, drop to `(16, 2_000)` to reclaim `ID3D12CommandAllocator`
/// physical RAM before Windows hard-faults the title/DirectStorage (`#204`).
#[cfg(windows)]
#[inline]
pub(crate) fn trim_idle_params(critical_commit: bool, small_ram: bool, physical_free: u64) -> (usize, u64) {
    let low_phys = physical_free > 0 && physical_free < (2 << 30);
    if critical_commit || small_ram || low_phys {
        (16, 2_000)
    } else {
        (64, 6_000)
    }
}

/// Drop old excess lists only under pressure. Recent lists and a warm
/// reserve stay reusable; only reset, GPU-complete lists are in IDLE. Also
/// trims cold backing lists sitting at the bottom of `list/thin::BACKS`.
#[cfg(windows)]
pub(crate) fn trim_idle(now: u64) {
    let critical = crate::residency::critical_commit();
    let small_ram = crate::residency::small_host_ram();
    let phys_free = crate::residency::physical_free();
    let low_phys = phys_free > 0 && phys_free < (2 << 30);
    let (warm, rest_ms) = trim_idle_params(critical, small_ram, phys_free);
    let limit = idle_list_limit();
    let retired = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        // Share the upstream age calculation; pressure adds a warm reserve
        // and enforces the RAM-aware pool ceiling.
        let by_age = stale(idle.0.iter().map(|entry| entry.2), now, rest_ms)
            .min(idle.0.len().saturating_sub(warm));
        let by_cap = idle.0.len().saturating_sub(limit);
        let n = by_age.max(by_cap);
        let retired: Vec<Idle> = idle.0.drain(..n).collect();
        idle.1 -= retired.iter().map(|entry| entry.1).sum::<u64>();
        retired
    };
    TRIMMED_LISTS.fetch_add(retired.len() as u64, std::sync::atomic::Ordering::Relaxed);
    // Releasing D3D12 objects and command allocators off critical threads.
    if !retired.is_empty() {
        crate::host::drop_async(retired);
    }
    let retired_compute = {
        let mut idle = COMPUTE_IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let compute_warm = warm.min(16);
        let by_age = stale(idle.0.iter().map(|entry| entry.2), now, rest_ms)
            .min(idle.0.len().saturating_sub(compute_warm));
        let by_cap = idle.0.len().saturating_sub(limit);
        let n = by_age.max(by_cap);
        let retired: Vec<Idle> = idle.0.drain(..n).collect();
        idle.1 -= retired.iter().map(|entry| entry.1).sum::<u64>();
        retired
    };
    TRIMMED_LISTS.fetch_add(retired_compute.len() as u64, std::sync::atomic::Ordering::Relaxed);
    if !retired_compute.is_empty() {
        crate::host::drop_async(retired_compute);
    }
    let backs_keep = if critical || small_ram || low_phys {
        96
    } else {
        256
    };
    thin::trim_backs(backs_keep);
}

// Idle-list trim: memory stack by skornuta (skornuta/victory-memory-stack 57fb136, GPL-3.0),
// patch 13 (and the idle trim of its base).

/// Idle lists destroyed by [`idle_trim`] since the start.
#[cfg(windows)]
pub(crate) static TRIMMED_LISTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// After how many seconds an idle list nobody took is destroyed, with its
/// command allocators: `VICTORY_LIST_POOL_IDLE_S=<seconds>`, or with
/// `VICTORY_ALLOCATOR_TRIM=1` its time (`crate::host::allocator_trim`);
/// neither: never, as before. The pool is last in, first out, so the
/// oldest entries are the surplus of a spike.
#[cfg(windows)]
fn idle_trim() -> Option<u64> {
    static S: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        std::env::var("VICTORY_LIST_POOL_IDLE_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&s| s > 0)
            .or_else(crate::host::allocator_trim)
    })
}

/// How many of the first of `pushed_at` (oldest first) are older than
/// `max_age` at `now`.
#[cfg(windows)]
fn stale(pushed_at: impl Iterator<Item = u64>, now: u64, max_age: u64) -> usize {
    pushed_at.take_while(|&t| now.saturating_sub(t) > max_age).count()
}

/// A host list open for recording: one that has run, as a title's list is
/// after its reset, or a new one.
#[cfg(windows)]
pub(crate) fn fresh_list() -> Option<crate::host::HostList> {
    let idle = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let taken = idle.0.pop();
        if let Some(Idle(_, bytes, _)) = &taken {
            idle.1 -= bytes;
        }
        taken
    };
    match idle {
        Some(Idle(list, _, _)) => Some(list),
        None => crate::host::host().and_then(|h| match h.new_list() {
            Ok(list) => Some(list),
            Err(e) => {
                tracing::warn!(error = %e, "no host command list");
                None
            }
        }),
    }
}

/// A compute host list open for recording (`D3D12_COMMAND_LIST_TYPE_COMPUTE`),
/// kept in [`COMPUTE_IDLE`] strictly separated from [`IDLE`].
#[cfg(windows)]
pub(crate) fn fresh_compute_list() -> Option<crate::host::HostList> {
    let idle = {
        let mut idle = COMPUTE_IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let taken = idle.0.pop();
        if let Some(Idle(_, bytes, _)) = &taken {
            idle.1 -= bytes;
        }
        taken
    };
    match idle {
        Some(Idle(list, _, _)) => Some(list),
        None => crate::host::host().and_then(|h| h.new_compute_list()),
    }
}

/// Returns an open host list matching guest command list `kind` (dedicated
/// compute list when `kind == 2 && VICTORY_ASYNC_COMPUTE=1`, else Direct).
#[cfg(windows)]
pub(crate) fn fresh_list_for(kind: u32) -> Option<crate::host::HostList> {
    if want_compute_list(kind) {
        fresh_compute_list()
    } else {
        fresh_list()
    }
}

/// Returns an unused, already-completed (or never-submitted) host list to
/// [`IDLE`] (or [`COMPUTE_IDLE`] for compute lists) so dropping an overflow
/// backing list in `list/thin` never destroys a warm `HostList` and its pooled
/// VRAM buffers.
#[cfg(windows)]
pub(super) fn return_idle_host(host: crate::host::HostList) {
    let pool = if host.is_compute { &COMPUTE_IDLE } else { &IDLE };
    let limit = idle_list_limit();
    let has_room = {
        let idle = pool.lock().unwrap_or_else(|e| e.into_inner());
        idle.0.len() < limit
    };
    if !has_room {
        crate::host::drop_async(Idle(host, 0, 0));
        return;
    }
    host.reset();
    let bytes = host.scratch_kept();
    let overflow = {
        let mut idle = pool.lock().unwrap_or_else(|e| e.into_inner());
        if idle.0.len() < limit && idle.1 + bytes <= IDLE_MOST.1 {
            idle.1 += bytes;
            idle.0.push(Idle(host, bytes, crate::host::now_ms()));
            None
        } else {
            Some(Idle(host, 0, 0))
        }
    };
    if let Some(host) = overflow {
        crate::host::drop_async(host);
    }
}

/// Drops a batch of excess `HostList`s asynchronously off frame-critical threads.
#[cfg(all(windows, not(test)))]
pub(super) fn drop_idle_hosts(hosts: Vec<crate::host::HostList>) {
    if hosts.is_empty() {
        return;
    }
    let wrapped: Vec<Idle> = hosts.into_iter().map(|h| Idle(h, 0, 0)).collect();
    crate::host::drop_async(wrapped);
}

/// The host sides of lists whose submission has run (submissions are
/// waited for; `ran` names the ones it ran, by their place in `lists`):
/// what they held is let go, as before, and the host lists are reset and
/// kept for [`fresh_list`].
#[cfg(windows)]
pub(crate) fn recycle(lists: Vec<Detached>, ran: &[usize]) {
    for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
        // The descriptor slots and the upload memory its commands named.
        drop(_state);
        drop(_uploads);
        if !ran.contains(&i) {
            continue;
        }
        let pool = if host.is_compute { &COMPUTE_IDLE } else { &IDLE };
        let limit = idle_list_limit();
        if pool.lock().unwrap_or_else(|e| e.into_inner()).0.len() >= limit {
            // Its submission has run: its prelude and read-backs serve another list.
            host.give_prelude();
            host.recycle_read_backs();
            crate::host::drop_async(Idle(host, 0, 0));
            continue;
        }
        // As the title's reset does: what the list kept for its commands
        // goes, its allocators stay (unless peak-command refresh swapped it).
        host.reset();
        let bytes = host.scratch_kept();
        let mut idle = pool.lock().unwrap_or_else(|e| e.into_inner());
        if idle.0.len() < limit && idle.1 + bytes <= IDLE_MOST.1 {
            let now = crate::host::now_ms();
            idle.0.push(Idle(host, bytes, now));
            idle.1 += bytes;
            // With `VICTORY_ALLOCATOR_TRIM=1` (memory stack by skornuta,
            // skornuta/victory-memory-stack 57fb136, GPL-3.0): lists the
            // frames did not need for that long are destroyed, with their
            // allocators. Their submissions have run, as every idle list's.
            if let Some(secs) = idle_trim() {
                let n = stale(idle.0.iter().map(|i| i.2), now, secs * 1000);
                let gone: Vec<Idle> = idle.0.drain(..n).collect();
                idle.1 -= gone.iter().map(|i| i.1).sum::<u64>();
                TRIMMED_LISTS.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                drop(idle);
                if !gone.is_empty() {
                    crate::host::drop_async(gone);
                }
            }
        } else {
            drop(idle);
            crate::host::drop_async(Idle(host, 0, 0));
        }
    }
}

/// A wait for a memory value recorded into list `this`, with waits cut
/// into lists (`crate::queue::cuts`). On the console the queue runs the
/// list up to the wait, stands there until the value is in memory, and
/// runs on; the list's bottom-of-pipe writes before the wait are done by
/// then, and other queues may be waiting for exactly those. So the
/// recording is cut here: the host list so far is closed and kept as a
/// part of its own ([`Part`]), the title's calls record into a new host
/// list from here on, and the wait stands before that one. A submission
/// then gives the queue the parts in order ([`detach_parts`]).
///
/// A wait before any work (the first call after a reset, or a wait right
/// after another) cuts nothing: it joins the waits before the current
/// host list.
/// shortcut: a bottom-of-pipe write is done when its part has run, not at
/// its place in the part: a queue waiting for it starts later than on the
/// console, never earlier, and nothing can wait for itself that way (a
/// part has no wait after its first work).
#[cfg(windows)]
fn cut(this: This, wait: ValueWait) {
    if this.is_null() {
        return;
    }
    flush_pending_narrow(this);
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if current.untouched() {
        list.gate.push(wait);
        return;
    }
    let Some(fresh) = fresh_list_for(list.kind) else {
        // shortcut: without a new host list the wait stands before the part
        // it was recorded in.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("no host list for the part after a wait: the wait moves to the part's start"));
        list.gate.push(wait);
        return;
    };
    crate::descriptor::host::flush_thread_table_batch();
    current.close();
    static CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::info!(parts = list.earlier.len() + 2, "a list is cut at a wait for a memory value");
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::replace(&mut list.gate, vec![wait]);
        list.earlier.push(Part { waits, host: done });
    }
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
    }
}

/// Whether list `this` recorded a wait for a memory value (with waits cut
/// into lists).
#[cfg(windows)]
pub(crate) fn cut_list(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: one of our lists, closed and submitted: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    !list.earlier.is_empty() || !list.gate.is_empty()
}

/// What a queue is given for submitted lists that were cut at their waits:
/// the waits it stands at, the host lists it runs once they are met, and
/// the order those run in.
#[cfg(windows)]
pub(crate) type Parts = Vec<(Vec<ValueWait>, Vec<Detached>, Vec<usize>)>;

/// Takes the host sides of the submitted `lists`, part by part ([`cut`]),
/// and leaves each list a new, closed host list for its next reset, as
/// [`detach`] does. What comes back is in the order the queue runs it: a
/// new entry starts at every part that has waits; host lists without
/// waits join the entry before them. The list's upload memory and draw
/// state (its dynamic descriptor slots) go with its last part, which runs
/// last.
/// shortcut: a list the submission names a second time runs again only if
/// it has one part and that part is in the entry being filled; otherwise
/// the second naming is dropped (logged once).
#[cfg(windows)]
pub(crate) fn detach_parts(lists: &[This]) -> Parts {
    let mut parts: Parts = vec![(Vec::new(), Vec::new(), Vec::new())];
    // The lists taken: where its one host list is (entry, place), or none
    // for a list of several parts.
    let mut seen: Vec<(This, Option<(usize, usize)>)> = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(&(_, at)) = seen.iter().find(|(t, _)| *t == this) {
            match at {
                Some((entry, place)) if entry + 1 == parts.len() => parts[entry].2.push(place),
                _ => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!("a list named twice by a submission that waits for memory values runs once")
                    });
                }
            }
            continue;
        }
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(fresh) = fresh_list_for(list.kind) else {
            continue;
        };
        // A new host list is open; the title's next call on its list is a
        // reset, which finds it so (or wants it closed).
        fresh.leave_open();
        let spare = Some(fresh);
        let Some(host) = std::mem::replace(&mut list.host, spare) else {
            continue;
        };
        // (Submitted again without a reset: it runs closed, empty.)
        host.close_if_left_open();
        let earlier = std::mem::take(&mut list.earlier);
        let gate = std::mem::take(&mut list.gate);
        let uploads = std::mem::take(&mut *list.uploads.lock().unwrap_or_else(|e| e.into_inner()));
        let state = std::mem::take(&mut *list.state.lock().unwrap_or_else(|e| e.into_inner()));
        let single = earlier.is_empty() && gate.is_empty();
        let mut pieces: Vec<(Vec<ValueWait>, Detached)> = earlier
            .into_iter()
            .map(|part| {
                (
                    part.waits,
                    Detached {
                        host: part.host,
                        _uploads: Vec::new(),
                        _state: Default::default(),
                    },
                )
            })
            .collect();
        pieces.push((
            gate,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
        let mut last = None;
        for (waits, detached) in pieces {
            if !waits.is_empty() {
                parts.push((waits, Vec::new(), Vec::new()));
            }
            let entry = parts.len() - 1;
            let (_, taken, order) = &mut parts[entry];
            let place = taken.len();
            order.push(place);
            taken.push(detached);
            last = Some((entry, place));
        }
        seen.push((this, if single { last } else { None }));
    }
    // (The first entry is empty if the first list begins with a wait.)
    parts.retain(|(_, taken, _)| !taken.is_empty());
    parts
}

/// Takes the host sides of submitted lists (each once, however often the
/// submission names it) and leaves each list a new, closed host list for
/// its next reset: what was taken, and which of them run in what order.
#[cfg(windows)]
pub(crate) fn detach(lists: &[This]) -> (Vec<Detached>, Vec<usize>) {
    let mut taken: Vec<(This, Detached)> = Vec::new();
    let mut order = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(i) = taken.iter().position(|(t, _)| *t == this) {
            order.push(i);
            continue;
        }
        let list = this.cast_mut().cast::<List>();
        // SAFETY: one of our lists, closed and submitted: `kind` is immutable while submitted.
        let kind = unsafe { (*list).kind };
        let Some(fresh) = fresh_list_for(kind) else {
            continue;
        };
        // A new host list is open; the title's next call on its list is a
        // reset, which finds it so (or wants it closed).
        fresh.leave_open();
        let spare = Some(fresh);
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let (host, uploads, state) = unsafe {
            let Some(host) = std::mem::replace(&mut (*list).host, spare) else {
                continue;
            };
            // (Submitted again without a reset: it runs closed, empty.)
            host.close_if_left_open();
            let uploads =
                std::mem::take(&mut *(*list).uploads.lock().unwrap_or_else(|e| e.into_inner()));
            let state =
                std::mem::take(&mut *(*list).state.lock().unwrap_or_else(|e| e.into_inner()));
            (host, uploads, state)
        };
        order.push(taken.len());
        taken.push((
            this,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
    }
    (taken.into_iter().map(|(_, d)| d).collect(), order)
}

pub(crate) extern "system" fn create_allocator(
    _: This,
    kind: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let allocator = Box::new(Allocator {
        object: Object::new(&ALLOCATOR_FUNCTIONS),
        kind,
    });
    object::hand_out(ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
pub(crate) extern "system" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

pub(crate) extern "system" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "console command list");
    new_list(desc.kind, allocator, pipeline, iid, out)
}

/// `pipeline` is the list's initial pipeline (null: none), bound until the
/// title sets another, as after a reset.
fn new_list(
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    tracing::debug!(kind, "command list");
    #[cfg(windows)]
    if thin::on() {
        let mut list = boxed(kind, pipeline, true);
        list.thin.begin(kind, pipeline);
        return object::hand_out(LIST, list, iid, &LIST_IIDS, out);
    }
    object::hand_out(LIST, boxed(kind, pipeline, false), iid, &LIST_IIDS, out)
}

/// A list; with `thin` one whose calls are written down (it has no host list).
fn boxed(kind: u32, pipeline: This, thin: bool) -> Box<List> {
    #[cfg(not(windows))]
    let _ = thin;
    let list = Box::new(List {
        object: match (crate::device::newer(), thin) {
            (true, false) => Object::new(&NEWER_LIST_FUNCTIONS),
            (false, false) => Object::new(&LIST_FUNCTIONS),
            #[cfg(windows)]
            (true, true) => Object::new(&NEWER_THIN_FUNCTIONS),
            #[cfg(windows)]
            (false, true) => Object::new(&THIN_FUNCTIONS),
            #[cfg(not(windows))]
            _ => Object::new(&LIST_FUNCTIONS),
        },
        kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        #[cfg(windows)]
        host: (!thin).then(|| fresh_list_for(kind)).flatten(),
        #[cfg(windows)]
        state: {
            let mut state = crate::draw::State::default();
            state.set_pipeline(pipeline);
            std::sync::Mutex::new(state)
        },
        #[cfg(windows)]
        earlier: Vec::new(),
        #[cfg(windows)]
        gate: Vec::new(),
        #[cfg(windows)]
        thin: Default::default(),
        #[cfg(windows)]
        pending_narrow: Vec::new(),
    });
    #[cfg(not(windows))]
    let _ = pipeline;
    list
}

extern "system" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ALLOCATOR_IIDS).then_some(this);
    object::answer(ALLOCATOR, iid, found, out)
}
extern "system" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Nothing is recorded, so there is nothing to free.
extern "system" fn allocator_reset(_: This) -> HRESULT {
    S_OK
}

extern "system" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "system" fn list_release(this: This) -> u32 {
    object::release_boxed::<List>(this)
}
extern "system" fn list_type(this: This) -> u32 {
    // SAFETY: `this` is one of our lists.
    unsafe { (*this.cast::<List>()).kind }
}
/// `VICTORY_LIST_PUT_CHECK=1`: logs the first time a list's put pointer
/// or a limit is not zero at its Close, Reset or submission, with the
/// title's caller; `=2` also sets them back to zero. Off: 0.
fn put_check() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_LIST_PUT_CHECK").as_deref() {
        Ok("1") => 1,
        Ok("2") => 2,
        _ => 0,
    })
}

/// [`put_check`] for each list at `at`, called from the title's own call.
#[inline(never)]
pub(crate) fn check_put(lists: &[This], at: &str) {
    let on = put_check();
    if on == 0 {
        return;
    }
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    for &this in lists {
        if this.is_null() {
            continue;
        }
        let list = this.cast_mut().cast::<List>();
        // SAFETY: one of our lists; the title's inlined code writes these
        // words behind our back, so they are read as memory.
        let put = unsafe { std::ptr::read_volatile(&raw const (*list).put) };
        if put == [0; 5] {
            continue;
        }
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&(this as usize)) {
            seen.push(this as usize);
            tracing::warn!(
                at,
                list = ?this,
                // SAFETY: as above.
                kind = unsafe { (*list).kind },
                put = format_args!("{:#x?}", put),
                caller = crate::object::caller(2),
                zeroed = on == 2,
                "a list's put pointer or limit is not zero"
            );
        }
        if on == 2 {
            // SAFETY: as above.
            unsafe { std::ptr::write_volatile(&raw mut (*list).put, [0; 5]) };
        }
    }
}

extern "system" fn close(this: This) -> HRESULT {
    let _called = crate::timeline::span("the title's Close");
    check_put(&[this], "Close");
    #[cfg(windows)]
    {
        if !this.is_null() {
            // SAFETY: the title passes our lists.
            let list = unsafe { &*this.cast::<List>() };
            list.state.lock().unwrap_or_else(|e| e.into_inner()).trim_dynamic_slab();
        }
        crate::descriptor::host::flush_thread_table_batch();
        if let Some(host) = host_list(this) {
            host.close();
        }
    }
    S_OK
}
extern "system" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    let _called = crate::timeline::span("the title's list Reset");
    check_put(&[this], "Reset");
    // Every submission of the list has run (submissions are waited for).
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // The parts of a recording that was cut and never submitted go with it
    // (a submission takes the parts it runs).
    #[cfg(windows)]
    {
        // SAFETY: the title passes one of our lists, and neither records
        // into it nor submits it during its reset.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        list.earlier.clear();
        list.gate.clear();
        list.pending_narrow.clear();
        // If a pooled backing `List` (`list/thin::BACKS`) switched between
        // Direct (`kind == 0`) and Async Compute (`kind == 2`), swap its
        // `HostList` for the matching queue type before resetting.
        let need_compute = want_compute_list(list.kind);
        if list.host.as_ref().is_some_and(|h| h.is_compute != need_compute)
            && let Some(prev) = list.host.take()
        {
            return_idle_host(prev);
        }
        // Left without a host list at its submission (`lazy`): it takes one
        // now, as a submission would have left it.
        if list.host.is_none()
            && let Some(fresh) = fresh_list_for(list.kind)
        {
            fresh.leave_open();
            list.host = Some(fresh);
        }
    }
    #[cfg(windows)]
    {
        // Avoid `host_list(this)` (`list.title_call()`) before `host.reset()`:
        // `fresh.leave_open()` recorded `title_calls + 1`, so incrementing
        // `title_calls` here caused `still_left_open()` to miss 100% of resets
        // (159 redundant `Close()` + allocator/list `Reset()` + 8 mutex locks/f).
        let host = if crate::toggled!("VICTORY_FAST_LIST_RESET") {
            host_list_held(this)
        } else {
            host_list(this)
        };
        with_state_on(host, this, "reset", |host, state| {
            host.reset();
            state.reset(pipeline);
        });
    }
    crate::pipeline::bound(pipeline);
    #[cfg(not(windows))]
    let _ = this;
    S_OK
}

/// Lightweight list boundary between consecutive small Direct guest recordings
/// coalesced onto one open `HostList` (`VICTORY_THIN_COALESCE_LISTS`).
pub(super) fn soft_reset(this: This, pipeline: This) {
    if this.is_null() {
        return;
    }
    #[cfg(windows)]
    with_state(this, |host, state| {
        let clobbered = host.soft_reset_between_lists();
        state.soft_reset_between_lists(host, pipeline, clobbered);
    });
    crate::pipeline::bound(pipeline);
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// The barrier on host resources, or `None` if it names a resource the host
/// GPU does not have (buffers so far).
#[cfg(windows)]
fn host_barrier(list: &crate::host::HostList, b: &Barrier) -> Option<Barrier> {
    use windows::core::Interface;
    let host = |r: This| crate::resource::host_resource(r).map(|h| h.as_raw().cast_const().cast());
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return None;
            }
            if crate::barriers::title_enhanced()
                && list.enhanced_list7().is_some()
                && crate::resource::host_copy(b.first).is_some_and(|c| c.is_enhanced())
            {
                crate::barriers::title_transition(
                    list,
                    b.first as usize,
                    b.second as u32,
                    (b.second >> 32) as u32,
                    b.last as u32,
                );
                return None;
            }
            // shortcut: whole resources, from the state the list tracked
            // (`HostList::transition`); subresources are not told apart.
            let wanted = clamp_state_for_list(list, crate::host::texture_state(b.last as u32));
            let (texture, before) = list.transition(b.first, wanted)?;
            Some(Barrier {
                kind: 0,
                flags: 0,
                first: texture.as_raw().cast_const().cast(),
                second: 0xffff_ffff | (u64::from(before) << 32),
                last: u64::from(crate::host::legal_state(texture, wanted)),
            })
        }
        1 => {
            if crate::barriers::title_enhanced()
                && ((!b.first.is_null()
                    && crate::resource::host_copy(b.first).is_some_and(|c| c.is_enhanced()))
                    || (b.second != 0
                        && crate::resource::host_copy(b.second as This)
                            .is_some_and(|c| c.is_enhanced())))
            {
                // `#2095` (`P1-4`): preserve GPU execution & cache ordering for
                // legacy aliasing barriers touching Enhanced textures instead of
                // silently dropping them.
                if !b.first.is_null()
                    && let Some(copy) = crate::resource::host_copy(b.first)
                {
                    list.invalidate_twin_for(copy.texture.as_raw() as usize);
                }
                if b.second != 0
                    && let Some(copy) = crate::resource::host_copy(b.second as This)
                {
                    list.invalidate_twin_for(copy.texture.as_raw() as usize);
                }
                if list.enhanced_list7().is_some() {
                    list.queue_barriers(&[crate::barriers::FULL], &[]);
                }
                list.bump_root_bind_epoch();
                return None;
            }
            Some(Barrier {
                first: if b.first.is_null() {
                    b.first
                } else {
                    host(b.first)?
                },
                second: if b.second == 0 {
                    0
                } else {
                    host(b.second as This)? as u64
                },
                ..*b
            })
        }
        2 => {
            if !b.first.is_null()
                && crate::barriers::title_enhanced()
                && crate::resource::existing_twin(b.first).is_none()
                && let Some(copy) = crate::resource::host_copy(b.first)
                && copy.is_enhanced()
            {
                if !crate::resource::depth_and_unordered(b.first)
                    && crate::host::legal_state(&copy.texture, 0x8) == 0x8
                {
                    crate::barriers::uav_or_legacy_in_list(list, &copy.texture);
                }
                return None;
            }
            Some(Barrier {
                first: if b.first.is_null() {
                    b.first
                } else {
                    // A depth texture's unordered access is its colour twin's
                    // (the host strips `ALLOW_UNORDERED_ACCESS` from depth
                    // textures): use `existing_twin` (`Order 4`) so a pure barrier
                    // never triggers eager `ensure_twin()` allocation. When no twin
                    // exists for a `depth_and_unordered` texture, zero host UAV
                    // writes can have happened against it, so skip without
                    // instantiating the depth texture or emitting an illegal UAV
                    // barrier. For ordinary textures, verify `legal_state(h, 0x8) == 0x8`.
                    match crate::resource::existing_twin(b.first) {
                        Some(twin) => twin.colour.texture.as_raw().cast_const().cast(),
                        None => {
                            if crate::resource::depth_and_unordered(b.first) {
                                return None;
                            }
                            let h = crate::resource::host_resource(b.first)?;
                            if crate::host::legal_state(h, 0x8) != 0x8 {
                                return None;
                            }
                            h.as_raw().cast_const().cast()
                        }
                    }
                },
                ..*b
            })
        }
        _ => None,
    }
}

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

/// Whether a full wait recorded now in the title list `this` has anything
/// to wait for, returning `Some((gfx_dirty, uav_cleared))` when a barrier is
/// needed (`crate::draw::State::wait_needed_scope`).
#[cfg(windows)]
fn wait_needed_scope(this: This) -> Option<(bool, bool)> {
    let mut scope = Some((true, true));
    with_state(this, |list, state| scope = state.wait_needed_scope(list));
    scope
}

/// Whether a full wait recorded now in the title list `this` has anything
/// to wait for (`crate::draw::State::wait_needed`).
#[cfg(windows)]
fn wait_needed(this: This) -> bool {
    wait_needed_scope(this).is_some()
}

/// Builds the stage-scoped Enhanced `D3D12_GLOBAL_BARRIER` for `PipelineSyncX`
/// (`#301` G1a), returning `None` when `(flags & 0x3F) != 0 || uav_cleared` so
/// the caller falls back to a legacy null-resource `UAV_BARRIER`.
#[cfg(windows)]
fn pipeline_sync_enhanced_barrier(
    flags: u32,
    gfx_dirty: bool,
    uav_cleared: bool,
    is_compute: bool,
) -> Option<windows::Win32::Graphics::Direct3D12::D3D12_GLOBAL_BARRIER> {
    use windows::Win32::Graphics::Direct3D12::*;
    if (flags & 0x3F) != 0 || uav_cleared {
        return None;
    }
    if is_compute {
        let sync_after = D3D12_BARRIER_SYNC_COMPUTE_SHADING
            | D3D12_BARRIER_SYNC_RAYTRACING
            | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
            | D3D12_BARRIER_SYNC_COPY
            | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE
            | D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO;
        return if !gfx_dirty {
            let access_after = D3D12_BARRIER_ACCESS_CONSTANT_BUFFER
                | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
                | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT
                | D3D12_BARRIER_ACCESS_COPY_SOURCE
                | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ;
            Some(D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                SyncAfter: sync_after,
                AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                AccessAfter: access_after,
            })
        } else {
            Some(D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING
                    | D3D12_BARRIER_SYNC_RAYTRACING
                    | D3D12_BARRIER_SYNC_COPY
                    | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
                SyncAfter: sync_after,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            })
        };
    }
    let sync_after = D3D12_BARRIER_SYNC_ALL_SHADING
        | D3D12_BARRIER_SYNC_INDEX_INPUT
        | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT
        | D3D12_BARRIER_SYNC_COPY
        | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE
        | D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO;
    if !gfx_dirty {
        let access_after = D3D12_BARRIER_ACCESS_VERTEX_BUFFER
            | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER
            | D3D12_BARRIER_ACCESS_INDEX_BUFFER
            | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
            | D3D12_BARRIER_ACCESS_SHADER_RESOURCE
            | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT
            | D3D12_BARRIER_ACCESS_COPY_SOURCE
            | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ;
        Some(D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            SyncAfter: sync_after,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: access_after,
        })
    } else {
        Some(D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING
                | D3D12_BARRIER_SYNC_COPY
                | D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
            SyncAfter: sync_after,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        })
    }
}

/// `VICTORY_BARRIER_STATS`: the title's wait for shader writes just recorded on `this`
/// (`global`: for every resource).
#[cfg(windows)]
fn title_wait(this: This, global: bool) {
    if crate::barstat::on() {
        with_state(this, |_, state| state.bar.wait(global));
    }
}

/// Returns the console's barrier "actions" (none).
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && !barriers.is_null()
    {
        if count > 0 {
            with_state(this, |_, state| state.synced());
        }
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        let needs_uav = barriers.iter().any(|b| {
            b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
        }) && wait_needed(this);
        let submit = |slice: &[Barrier]| {
            if slice.iter().any(|h| h.kind == 2) {
                title_wait(this, slice.iter().any(|h| h.kind == 2 && h.first.is_null()));
                list.bump_root_bind_epoch();
            }
            if slice.is_empty() {
                return;
            }
            list.flush_pending_barriers();
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    slice.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    slice.len(),
                )
            };
            // SAFETY: an open list and live resources.
            list.record_op(crate::host::list_ops::OP_RB, host.len() as u64, 0);
            unsafe { crate::barstat::rb(&list.list, host) };
        };
        // With `VICTORY_NARROW_BARRIERS` (`legacy`), skip read-only buffer
        // transitions and split-barrier begins, and scope write-involving
        // buffer barriers to all overlapping host buffer copies with exact
        // legacy-state -> Enhanced Barrier sync/access mapping and zero-alloc
        // TLS scratch.
        if crate::host::place::narrow_legacy() {
            use std::sync::atomic::Ordering::Relaxed;
            use windows::Win32::Graphics::Direct3D12::*;
            use windows::core::Interface;
            const BEGIN_ONLY: u32 = 1;
            let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
            let exact_acc = crate::host::place::narrow_access();
            let (mut skipped, mut narrowed, mut need_global) = (0u64, 0u64, false);
            BARRIER_SCRATCH.with_borrow_mut(|sc| {
                sc.host.clear();
                sc.buffers.clear();
                sc.seen_bufs.clear();
                for b in barriers {
                    if let Some(hb) = host_barrier(list, b) {
                        if hb.kind == 0 && sc.host.iter().any(|prev| prev.kind == 0 && prev.first == hb.first) {
                            submit(&sc.host);
                            sc.host.clear();
                        }
                        sc.host.push(hb);
                    }
                }
                for b in barriers {
                    if b.kind == 1 || b.first.is_null() {
                        continue;
                    }
                    let Some((data, size)) = crate::resource::buffer_bytes(b.first) else {
                        continue;
                    };
                    let before_state = (b.second >> 32) as u32;
                    let after_state = b.last as u32;
                    if b.kind == 0
                        && (b.flags & BEGIN_ONLY != 0
                            || !buffer_transition_needs_uav(before_state, after_state))
                    {
                        skipped += 1;
                        continue;
                    }
                    let (sb, sa, ab, aa) = if exact_acc {
                        let (sb0, sa0, ab0, aa0) =
                            legacy_buffer_barrier_sync_access(b.kind, before_state, after_state);
                        if list.is_compute {
                            clamp_compute_sync_access(sb0, sa0, ab0, aa0)
                        } else {
                            (sb0, sa0, ab0, aa0)
                        }
                    } else {
                        (
                            D3D12_BARRIER_SYNC_ALL.0 as u32,
                            D3D12_BARRIER_SYNC_ALL.0 as u32,
                            0,
                            0,
                        )
                    };
                    let visited = crate::shadow::for_each_overlapping_capped(data as u64, size, 32, |shadow| {
                        let raw = shadow.buffer.as_raw().cast_const().cast();
                        if enhanced {
                            if let Some(&(_, bidx)) = sc.seen_bufs.iter().rev().find(|&&(r, _)| r == raw) {
                                let dst = &mut sc.buffers[bidx];
                                let (msb, msa, mab, maa) = merge_or_widen_buffer_barrier_bits(
                                    (
                                        dst.SyncBefore.0 as u32,
                                        dst.SyncAfter.0 as u32,
                                        dst.AccessBefore.0 as u32,
                                        dst.AccessAfter.0 as u32,
                                    ),
                                    (sb, sa, ab, aa),
                                    list.is_compute,
                                );
                                dst.SyncBefore = D3D12_BARRIER_SYNC(msb as i32);
                                dst.SyncAfter = D3D12_BARRIER_SYNC(msa as i32);
                                dst.AccessBefore = D3D12_BARRIER_ACCESS(mab as i32);
                                dst.AccessAfter = D3D12_BARRIER_ACCESS(maa as i32);
                            } else {
                                let bidx = sc.buffers.len();
                                sc.seen_bufs.push((raw, bidx));
                                list.keep_resource(&shadow.buffer);
                                sc.buffers.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                                    SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                                    AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                                    AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                                    // SAFETY: non-owning borrow inside `ManuallyDrop`;
                                    // `list.keep_resource(&shadow.buffer)` pins it until list reset.
                                    pResource: unsafe { std::mem::transmute_copy(&shadow.buffer) },
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !sc.host.iter().any(|h| h.kind == 2 && h.first == raw) {
                            list.keep_resource(&shadow.buffer);
                            sc.host.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    });
                    if visited.is_some_and(|n| n > 0) {
                        narrowed += 1;
                    } else {
                        need_global = true;
                    }
                }
                if skipped > 0 {
                    crate::host::place::NARROW_STATS[4].fetch_add(skipped, Relaxed);
                }
                if narrowed > 0 {
                    crate::host::place::NARROW_STATS[5].fetch_add(narrowed, Relaxed);
                }
                if !sc.buffers.is_empty() {
                    let emitted = if let Some(list7) = list.enhanced_list7() {
                        let group = [D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_BUFFER,
                            NumBarriers: sc.buffers.len() as u32,
                            Anonymous: D3D12_BARRIER_GROUP_0 {
                                pBufferBarriers: sc.buffers.as_ptr(),
                            },
                        }];
                        // SAFETY: open list; every buffer is kept alive on `list` until reset.
                        unsafe { list7.Barrier(&group) };
                        list.bump_root_bind_epoch();
                        true
                    } else {
                        false
                    };
                    sc.buffers.clear();
                    if !emitted {
                        need_global = true;
                    }
                }
                if need_global {
                    sc.host.push(UAV_BARRIER);
                    crate::host::place::NARROW_STATS[6].fetch_add(1, Relaxed);
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
                }
                submit(&sc.host);
                sc.host.clear();
            });
        } else {
            // Every other batch goes through one list, short ones too: with
            // the second wave, a stack array for short batches made foliage
            // vanish. Seen in play, not yet understood.
            let mut host: Vec<Barrier> = barriers
                .iter()
                .filter_map(|b| host_barrier(list, b))
                .collect();
            if needs_uav {
                host.push(UAV_BARRIER);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
            }
            submit(&host);
        }
    }
    0
}

#[cfg(windows)]
struct BarrierScratch {
    host: Vec<Barrier>,
    globals: Vec<windows::Win32::Graphics::Direct3D12::D3D12_GLOBAL_BARRIER>,
    buffers: Vec<windows::Win32::Graphics::Direct3D12::D3D12_BUFFER_BARRIER>,
    seen_bufs: Vec<(This, usize)>,
    buf_undo: Vec<(usize, windows::Win32::Graphics::Direct3D12::D3D12_BUFFER_BARRIER)>,
    legacy_uavs: Vec<Barrier>,
    legacy_transitions: Vec<windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER>,
    seen_tr: Vec<*mut std::ffi::c_void>,
    uav_certs: UavTransitionCertTable,
}

#[cfg(windows)]
thread_local! {
    static BARRIER_SCRATCH: std::cell::RefCell<BarrierScratch> = const {
        std::cell::RefCell::new(BarrierScratch {
            host: Vec::new(),
            globals: Vec::new(),
            buffers: Vec::new(),
            seen_bufs: Vec::new(),
            buf_undo: Vec::new(),
            legacy_uavs: Vec::new(),
            legacy_transitions: Vec::new(),
            seen_tr: Vec::new(),
            uav_certs: UavTransitionCertTable::new(),
        })
    };
}

#[cfg(windows)]
struct PendingStateBarriers {
    /// Raw pointer of the `HostList` currently batching draw/dispatch texture
    /// transitions (`0` when no batch guard is active on this thread).
    list_ptr: usize,
    barriers: Vec<windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER>,
    seen: Vec<*mut std::ffi::c_void>,
    seen_bloom: u64,
}

#[cfg(windows)]
thread_local! {
    static PENDING_STATE_BARRIERS: std::cell::RefCell<PendingStateBarriers> =
        const { std::cell::RefCell::new(PendingStateBarriers { list_ptr: 0, barriers: Vec::new(), seen: Vec::new(), seen_bloom: 0 }) };
}

/// RAII scope that coalesces per-texture [`queue_state`] transitions emitted
/// during a single draw/dispatch bind (SRVs, UAVs, RTVs, DSV) into one
/// `ResourceBarrier` call before the draw/dispatch executes. Re-entrant: an
/// inner guard on the same `HostList` defers flushing to the outer guard.
#[cfg(windows)]
pub(crate) struct StateBarrierGuard<'a> {
    list: &'a crate::host::HostList,
    owner: bool,
}

#[cfg(windows)]
impl Drop for StateBarrierGuard<'_> {
    fn drop(&mut self) {
        if !self.owner {
            return;
        }
        if !std::thread::panicking() {
            self.list.flush_pending_barriers();
        }
        let ptr = std::ptr::from_ref(self.list) as usize;
        PENDING_STATE_BARRIERS.with_borrow_mut(|pending| {
            if pending.list_ptr == ptr {
                if !pending.barriers.is_empty() && !std::thread::panicking() {
                    // SAFETY: `self.list` is open and keeps every transitioned
                    // texture's `Arc<HostTexture>` alive in `self.list.states`.
                    unsafe { crate::barstat::rb(&self.list.list, &pending.barriers) };
                }
                pending.barriers.clear();
                pending.seen.clear();
                pending.seen_bloom = 0;
                pending.list_ptr = 0;
            }
        });
    }
}

/// Starts a draw/dispatch texture-transition batch on `list` (controlled by
/// `VICTORY_BATCH_STATE_BARRIERS`, default on).
#[cfg(windows)]
pub(crate) fn batch_state_barriers(list: &crate::host::HostList) -> StateBarrierGuard<'_> {
    let mut owner = false;
    if crate::toggled!("VICTORY_BATCH_STATE_BARRIERS") {
        let ptr = std::ptr::from_ref(list) as usize;
        PENDING_STATE_BARRIERS.with_borrow_mut(|pending| {
            if pending.list_ptr == 0 {
                pending.list_ptr = ptr;
                pending.barriers.clear();
                pending.seen.clear();
                pending.seen_bloom = 0;
                owner = true;
            }
        });
    }
    StateBarrierGuard { list, owner }
}

/// Emits any queued draw/dispatch texture transitions for `list` immediately.
/// Called before any mid-bind GPU command (texture copy, twin sync, mesh exit,
/// or TLAS build) so command-list barrier ordering stays exact.
#[cfg(windows)]
pub(crate) fn flush_state_barriers(list: &crate::host::HostList) {
    list.flush_pending_barriers();
    let ptr = std::ptr::from_ref(list) as usize;
    PENDING_STATE_BARRIERS.with_borrow_mut(|pending| {
        if pending.list_ptr == ptr && !pending.barriers.is_empty() {
            // SAFETY: `list` is open and keeps every transitioned texture alive
            // in `list.states`.
            unsafe { crate::barstat::rb(&list.list, &pending.barriers) };
            pending.barriers.clear();
            pending.seen.clear();
            pending.seen_bloom = 0;
        }
    });
}

/// Clamps a legacy texture state bitmask to states legal on `list`:
/// on a `D3D12_COMMAND_LIST_TYPE_COMPUTE` list (`list.is_compute`), strips
/// Direct-only bits (`PIXEL_SHADER_RESOURCE`, `RENDER_TARGET`, `DEPTH_*`,
/// `RESOLVE_*`, etc.) using [`crate::host::COMPUTE_STATE_MASK`].
#[cfg(windows)]
#[inline]
fn clamp_state_for_list(list: &crate::host::HostList, state: u32) -> u32 {
    if list.is_compute {
        state & crate::host::COMPUTE_STATE_MASK
    } else {
        state
    }
}

/// Moves a title texture's host copy to `state` in the list, coalescing the
/// transition into the active [`StateBarrierGuard`] when one is open for `list`
/// (flushing early if the same host texture is transitioned twice).
#[cfg(windows)]
pub(crate) fn queue_state(list: &crate::host::HostList, resource: This, state: u32) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
    use windows::core::Interface;
    let state = clamp_state_for_list(list, state);
    if let Some((texture, before)) = list.transition(resource, state) {
        let after = crate::host::legal_state(texture, state);
        let barrier = crate::host::transition(texture, State(before as i32), State(after as i32));
        let ptr = std::ptr::from_ref(list) as usize;
        let fallback = PENDING_STATE_BARRIERS.with_borrow_mut(|pending| {
            if pending.list_ptr != ptr {
                return Some(barrier);
            }
            let raw = texture.as_raw();
            let h = (raw as usize).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let bloom = (1u64 << ((h >> 58) & 63)) | (1u64 << ((h >> 52) & 63));
            if (pending.seen_bloom & bloom) == bloom && pending.seen.contains(&raw) {
                // SAFETY: `list` is open and keeps every transitioned texture alive.
                unsafe { crate::barstat::rb(&list.list, &pending.barriers) };
                pending.barriers.clear();
                pending.seen.clear();
                pending.seen_bloom = 0;
            }
            pending.seen_bloom |= bloom;
            pending.seen.push(raw);
            pending.barriers.push(barrier);
            None
        });
        if let Some(barrier) = fallback {
            // SAFETY: an open list and a live texture.
            unsafe { crate::barstat::rb(&list.list, &[barrier]) };
        }
    }
}

/// Moves a title texture's host copy to `state` in the list, if needed.
#[cfg(windows)]
pub(crate) fn ensure_state(list: &crate::host::HostList, resource: This, state: u32) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
    flush_state_barriers(list);
    let state = clamp_state_for_list(list, state);
    if let Some((texture, before)) = list.transition(resource, state) {
        let state = crate::host::legal_state(texture, state);
        let barrier = crate::host::transition(texture, State(before as i32), State(state as i32));
        // SAFETY: an open list and a live texture.
        unsafe { crate::barstat::rb(&list.list, &[barrier]) };
    }
}

/// Batched version of [`ensure_state`]: submits all needed texture transitions
/// in a single `ResourceBarrier` call (flushing early if the same host texture
/// appears more than once).
#[cfg(windows)]
pub(crate) fn ensure_states(list: &crate::host::HostList, items: &[(This, u32)]) {
    use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_STATES as State};
    use windows::core::Interface;
    flush_state_barriers(list);
    if items.is_empty() {
        return;
    }
    let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::with_capacity(items.len());
    let mut seen: Vec<*mut std::ffi::c_void> = Vec::with_capacity(items.len());
    for &(resource, state) in items {
        let state = clamp_state_for_list(list, state);
        if let Some((texture, before)) = list.transition(resource, state) {
            let raw = texture.as_raw();
            if seen.contains(&raw) {
                // SAFETY: an open list and live textures.
                unsafe { crate::barstat::rb(&list.list, &barriers) };
                barriers.clear();
                seen.clear();
            }
            seen.push(raw);
            let after = crate::host::legal_state(texture, state);
            barriers.push(crate::host::transition(texture, State(before as i32), State(after as i32)));
        }
    }
    if !barriers.is_empty() {
        // SAFETY: an open list and live textures.
        unsafe { crate::barstat::rb(&list.list, &barriers) };
    }
}

#[cfg(windows)]
const COPY_DEST: u32 = 0x400;
#[cfg(windows)]
const COPY_SOURCE: u32 = 0x800;

/// `len` bytes at `offset` of a title buffer, if they are inside it.
#[cfg(windows)]
fn buffer_range(buffer: This, offset: u64, len: u64) -> Option<*mut u8> {
    let (data, size) = crate::resource::buffer_bytes(buffer)?;
    let end = offset.checked_add(len)?;
    if end > size {
        tracing::warn!(offset, len, size, "copy outside its buffer");
        return None;
    }
    // SAFETY: inside the buffer, checked above.
    Some(unsafe { data.add(offset as usize) })
}

/// A copy of title memory that `list` records: on the card at its place in
/// the list ([`crate::host::HostList::place_copy`]), or at submission.
#[cfg(windows)]
fn buffer_copy(this: This, list: &crate::host::HostList, to: *mut u8, from: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let placed = list.place_copy(to as usize, from as usize, len);
    let late = !placed && crate::host::place::late_size_copy(to as usize, from as usize, len);
    if placed {
        with_state(this, |_, state| state.copied());
    } else if late {
        list.defer_write(to, Written::From(from as u64), len);
    } else {
        list.defer_copy(to, from, len);
    }
}

/// Buffer to buffer: both are host memory, copied at submission.
extern "system" fn copy_buffer_region(
    this: This,
    dst: This,
    dst_offset: u64,
    src: This,
    src_offset: u64,
    len: u64,
) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let Some(to) = buffer_range(dst, dst_offset, len)
        && let Some(from) = buffer_range(src, src_offset, len)
    {
        buffer_copy(this, list, to, from, len as usize);
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_offset, src, src_offset, len);
}

/// Whether one of two resources is a target in a stand-in format and the
/// other is not ([`crate::resource::target_format`]): their texels differ
/// in size, so the host cannot copy between them (logged once).
#[cfg(windows)]
fn unlike(dst: This, src: This) -> bool {
    let unlike = crate::resource::stands_in(dst) != crate::resource::stands_in(src);
    if unlike {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(?dst, ?src, "copy between a stand-in target and title-format texels skipped")
        });
    }
    unlike
}

/// Copies left out because both sides were one host texture
/// ([`copy_resource`], [`copy_texture_region`]), since the start.
#[cfg(windows)]
pub(crate) static SELF_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The steps of one [`copy_texture_region`], timed: a read back whole; the
/// source (its upload or the footprint's buffer); the destination's first
/// contents (zeros or its upload); its levels on demand; the states and the
/// copy itself. Seen: 6 such copies a frame at about 10 ms each, with
/// nothing to say which step. A call of 4 ms or more is logged with its
/// steps.
#[cfg(all(windows, feature = "diagnostics"))]
struct CopyLaps {
    began: std::time::Instant,
    at: std::time::Instant,
    us: [u64; 5],
}

#[cfg(all(windows, feature = "diagnostics"))]
impl CopyLaps {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self { began: now, at: now, us: [0; 5] }
    }

    fn lap(&mut self, step: usize) {
        let now = std::time::Instant::now();
        self.us[step] += (now - self.at).as_micros() as u64;
        self.at = now;
    }

    fn done(&self, what: impl FnOnce() -> String) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let us = self.began.elapsed().as_micros() as u64;
        if us < 4000 {
            return;
        }
        static SLOW: AtomicU64 = AtomicU64::new(0);
        let n = SLOW.fetch_add(1, Relaxed) + 1;
        if n <= 32 || n.is_multiple_of(256) {
            let [back, source, first, levels, record] = self.us;
            tracing::info!(slow = n, us, back, source, first, levels, record, what = %what(), "a slow texture copy");
        }
    }
}

/// `D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX` (0) vs `PLACED_FOOTPRINT` (1).
#[cfg(windows)]
const COPY_KIND_FOOTPRINT: u32 = 1;

/// Returns whether a raw `DXGI_FORMAT` value is a 4x4 block-compressed (BC1–BC7) format.
#[cfg(windows)]
#[inline]
fn is_bc_format(fmt: i32) -> bool {
    matches!(fmt, 70..=84 | 94..=99)
}

/// Maps a `_TYPELESS` `DXGI_FORMAT` to a concrete copyable format in the same
/// typeless family (D3D12 `D3D12_PLACED_SUBRESOURCE_FOOTPRINT` requires a typed
/// format). Concrete formats are returned unchanged.
#[cfg(windows)]
#[inline]
fn concrete_copy_format(fmt: u32) -> u32 {
    match fmt {
        1 => 2,   // R32G32B32A32_TYPELESS -> FLOAT
        5 => 6,   // R32G32B32_TYPELESS -> FLOAT
        9 => 10,  // R16G16B16A16_TYPELESS -> FLOAT
        15 => 16, // R32G32_TYPELESS -> FLOAT
        23 => 24, // R10G10B10A2_TYPELESS -> UNORM
        27 => 28, // R8G8B8A8_TYPELESS -> UNORM
        33 => 34, // R16G16_TYPELESS -> FLOAT
        39 => 41, // R32_TYPELESS -> R32_FLOAT (40 is D32_FLOAT)
        48 => 49, // R8G8_TYPELESS -> UNORM
        53 => 54, // R16_TYPELESS -> FLOAT
        60 => 61, // R8_TYPELESS -> UNORM
        70 => 71, // BC1_TYPELESS -> BC1_UNORM
        73 => 74, // BC2_TYPELESS -> BC2_UNORM
        76 => 77, // BC3_TYPELESS -> BC3_UNORM
        79 => 80, // BC4_TYPELESS -> BC4_UNORM
        82 => 83, // BC5_TYPELESS -> BC5_UNORM
        90 => 87, // B8G8R8A8_TYPELESS -> B8G8R8A8_UNORM
        92 => 88, // B8G8R8X8_TYPELESS -> B8G8R8X8_UNORM
        94 => 95, // BC6H_TYPELESS -> BC6H_UF16
        97 => 98, // BC7_TYPELESS -> BC7_UNORM
        f => f,
    }
}

/// Returns whether two host `DXGI_FORMAT` values belong to the same typeless
/// family and can be copied directly by D3D12 `CopyResource` / `CopyTextureRegion`.
#[cfg(windows)]
#[inline]
fn copy_formats_same_family(a: i32, b: i32) -> bool {
    a > 0 && b > 0 && crate::resource::family(a as u32) == crate::resource::family(b as u32)
}

/// Returns whether two host `DXGI_FORMAT` values are a D3D12-native
/// uncompressed <-> block-compressed equal-bit-width reinterpretation pair
/// (64-bit: `BC1`/`BC4` <-> `R32G32_*`/`R16G16B16A16_*`; 128-bit:
/// `BC2`/`BC3`/`BC5`/`BC6H`/`BC7` <-> `R32G32B32A32_*`). D3D12 natively allows
/// direct `CopyTextureRegion` (and scaled-extent `CopyResource`) between these
/// pairs with a 4x4 texel-to-block coordinate ratio.
#[cfg(windows)]
#[inline]
fn copy_formats_bc_uncompressed_direct(a: i32, b: i32) -> bool {
    let is_bc64 = |f: i32| matches!(f, 70..=72 | 79..=81);
    let is_uncomp64 = |f: i32| matches!(f, 9..=18);
    let is_bc128 = |f: i32| matches!(f, 73..=78 | 82..=84 | 94..=99);
    let is_uncomp128 = |f: i32| matches!(f, 1..=4);
    (is_bc64(a) && is_uncomp64(b))
        || (is_uncomp64(a) && is_bc64(b))
        || (is_bc128(a) && is_uncomp128(b))
        || (is_uncomp128(a) && is_bc128(b))
}

/// Returns whether two cross-family host `DXGI_FORMAT` values are single-plane
/// non-depth-stencil formats with identical `(element_bytes, block_side)` (e.g.
/// `BC3_UNORM` <-> `BC7_UNORM` or `R32_UINT` <-> `R9G9B9E5`), so raw texel/block
/// bytes can be legally bridged through a `DEFAULT`-heap scratch buffer.
#[cfg(windows)]
#[inline]
fn copy_formats_bridgeable(a: i32, b: i32) -> bool {
    if a <= 0 || b <= 0 {
        return false;
    }
    let (au, bu) = (a as u32, b as u32);
    let is_ds = |f: u32| matches!(f, 19..=22 | 40 | 44..=47 | 55);
    if is_ds(au) || is_ds(bu) {
        return false;
    }
    matches!(
        (crate::resource::element(au), crate::resource::element(bu)),
        (Some(ea), Some(eb)) if ea == eb
    )
}

/// How to execute a validated `CopyTextureRegion` on D3D12.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyTexPlan {
    /// Same typeless format family, D3D12-native uncompressed <-> BC equal-bit-width
    /// pair, or compatible buffer footprint: direct `CopyTextureRegion`.
    Direct,
    /// Cross-family texture-to-texture with identical `(element_bytes, block_side)` (e.g.
    /// BC3 <-> BC7): bridge through a pooled `DEFAULT`-heap scratch buffer (`HostList::between`).
    BridgeThroughBuffer,
    /// Out-of-bounds subresource/box, unaligned BC rect, MSAA, or incompatible format: skip.
    Invalid,
}

/// Validates that two host `ID3D12Resource` descriptions are dimensionally and
/// format-family compatible for `ID3D12GraphicsCommandList::CopyResource`.
/// Under `held_only()`, a placed texture whose host copy still has `base > 0`
/// (fewer mip levels and smaller `Width`/`Height`), or a cross-family resource
/// pair, would otherwise poison `Close()` with `E_INVALIDARG`.
#[cfg(windows)]
fn copy_resource_compatible(
    to: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    from: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
) -> bool {
    if to.Dimension != from.Dimension
        || to.DepthOrArraySize != from.DepthOrArraySize
        || to.MipLevels != from.MipLevels
        || to.SampleDesc.Count != from.SampleDesc.Count
        || to.SampleDesc.Quality != from.SampleDesc.Quality
    {
        return false;
    }
    if copy_formats_same_family(to.Format.0, from.Format.0) {
        return to.Width == from.Width && to.Height == from.Height;
    }
    if copy_formats_bc_uncompressed_direct(to.Format.0, from.Format.0) {
        let dst_bc = is_bc_format(to.Format.0);
        return if dst_bc {
            to.Width.div_ceil(4) == from.Width && to.Height.div_ceil(4) == from.Height
        } else {
            to.Width == from.Width.div_ceil(4) && to.Height == from.Height.div_ceil(4)
        };
    }
    false
}

/// Plans and validates subresource indices, mip extents, box bounds, 4-texel BC
/// alignment (in the source's coordinate space), MSAA, footprint alignment, and
/// format compatibility (including D3D12-native uncompressed <-> BC reinterpretation
/// with 4x coordinate scaling) for `ID3D12GraphicsCommandList::CopyTextureRegion`
/// so an invalid or cross-family copy can never poison `Close()` with `E_INVALIDARG`.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn plan_copy_texture_region(
    dst_desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    dst_kind: u32,
    dst_sub: u32,
    x: u32,
    y: u32,
    z: u32,
    src_desc: Option<&windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC>,
    src_kind: u32,
    src_sub: u32,
    src_footprint: Option<&crate::resource::PlacedFootprint>,
    src_box: Option<windows::Win32::Graphics::Direct3D12::D3D12_BOX>,
) -> CopyTexPlan {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
    };
    if dst_kind == COPY_KIND_FOOTPRINT {
        return CopyTexPlan::Direct;
    }
    if dst_desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER || dst_desc.SampleDesc.Count > 1 {
        return CopyTexPlan::Invalid;
    }
    let dst_mips = u32::from(dst_desc.MipLevels).max(1);
    let dst_is_3d = dst_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let dst_slices = if dst_is_3d {
        1u32
    } else {
        u32::from(dst_desc.DepthOrArraySize).max(1)
    };
    let dst_level = dst_sub % dst_mips;
    let dst_layer = dst_sub / dst_mips;
    if dst_layer >= dst_slices {
        return CopyTexPlan::Invalid;
    }
    let dst_w = ((dst_desc.Width as u32).checked_shr(dst_level).unwrap_or(1)).max(1);
    let dst_h = (dst_desc.Height.checked_shr(dst_level).unwrap_or(1)).max(1);
    let dst_d = if dst_is_3d {
        (u32::from(dst_desc.DepthOrArraySize).checked_shr(dst_level).unwrap_or(1)).max(1)
    } else {
        1u32
    };
    let dst_bc = is_bc_format(dst_desc.Format.0);
    if dst_bc && ((x & 3) != 0 || (y & 3) != 0) {
        return CopyTexPlan::Invalid;
    }
    let dst_w_eff = if dst_bc { (dst_w + 3) & !3 } else { dst_w };
    let dst_h_eff = if dst_bc { (dst_h + 3) & !3 } else { dst_h };
    if x >= dst_w_eff || y >= dst_h_eff || z >= dst_d {
        return CopyTexPlan::Invalid;
    }
    if let Some(b) = src_box
        && (b.left >= b.right || b.top >= b.bottom || b.front >= b.back)
    {
        return CopyTexPlan::Invalid;
    }
    if src_kind == COPY_KIND_FOOTPRINT {
        let src_bc = src_footprint.map_or(dst_bc, |fp| is_bc_format(fp.format as i32));
        if let Some(b) = src_box {
            if src_bc
                && ((b.left & 3) != 0
                    || (b.top & 3) != 0
                    || (b.right & 3) != 0
                    || (b.bottom & 3) != 0)
            {
                return CopyTexPlan::Invalid;
            }
            let bw = b.right - b.left;
            let bh = b.bottom - b.top;
            let bd = b.back - b.front;
            if x.saturating_add(bw) > dst_w_eff
                || y.saturating_add(bh) > dst_h_eff
                || z.saturating_add(bd) > dst_d
            {
                return CopyTexPlan::Invalid;
            }
        }
        if let Some(fp) = src_footprint {
            if (fp.offset & 511) != 0
                || (fp.row_pitch & 255) != 0
                || fp.width == 0
                || fp.height == 0
                || fp.depth == 0
            {
                return CopyTexPlan::Invalid;
            }
            if dst_bc && ((fp.width & 3) != 0 || (fp.height & 3) != 0) {
                return CopyTexPlan::Invalid;
            }
            let Some((elem, block)) = crate::resource::element(fp.format) else {
                return CopyTexPlan::Invalid;
            };
            let min_row = u64::from(fp.width).div_ceil(block) * elem;
            if u64::from(fp.row_pitch) < min_row {
                return CopyTexPlan::Invalid;
            }
            if !copy_formats_same_family(dst_desc.Format.0, fp.format as i32)
                && !copy_formats_bridgeable(dst_desc.Format.0, fp.format as i32)
            {
                return CopyTexPlan::Invalid;
            }
            if let Some(b) = src_box {
                if b.right > fp.width || b.bottom > fp.height || b.back > fp.depth {
                    return CopyTexPlan::Invalid;
                }
            } else if x.saturating_add(fp.width) > dst_w_eff
                || y.saturating_add(fp.height) > dst_h_eff
                || z.saturating_add(fp.depth) > dst_d
            {
                return CopyTexPlan::Invalid;
            }
        }
        return CopyTexPlan::Direct;
    }
    if let Some(sd) = src_desc {
        if sd.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER || sd.SampleDesc.Count > 1 {
            return CopyTexPlan::Invalid;
        }
        let plan = if copy_formats_same_family(dst_desc.Format.0, sd.Format.0)
            || copy_formats_bc_uncompressed_direct(dst_desc.Format.0, sd.Format.0)
        {
            CopyTexPlan::Direct
        } else if copy_formats_bridgeable(dst_desc.Format.0, sd.Format.0) {
            CopyTexPlan::BridgeThroughBuffer
        } else {
            return CopyTexPlan::Invalid;
        };
        let src_mips = u32::from(sd.MipLevels).max(1);
        let src_is_3d = sd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        let src_slices = if src_is_3d {
            1u32
        } else {
            u32::from(sd.DepthOrArraySize).max(1)
        };
        let src_level = src_sub % src_mips;
        let src_layer = src_sub / src_mips;
        if src_layer >= src_slices {
            return CopyTexPlan::Invalid;
        }
        let src_w = ((sd.Width as u32).checked_shr(src_level).unwrap_or(1)).max(1);
        let src_h = (sd.Height.checked_shr(src_level).unwrap_or(1)).max(1);
        let src_d = if src_is_3d {
            (u32::from(sd.DepthOrArraySize).checked_shr(src_level).unwrap_or(1)).max(1)
        } else {
            1u32
        };
        let src_bc = is_bc_format(sd.Format.0);
        let src_w_eff = if src_bc { (src_w + 3) & !3 } else { src_w };
        let src_h_eff = if src_bc { (src_h + 3) & !3 } else { src_h };
        let (src_bw, src_bh, src_bd) = if let Some(b) = src_box {
            if src_bc
                && ((b.left & 3) != 0
                    || (b.top & 3) != 0
                    || (b.right & 3) != 0
                    || (b.bottom & 3) != 0)
            {
                return CopyTexPlan::Invalid;
            }
            if b.right > src_w_eff || b.bottom > src_h_eff || b.back > src_d {
                return CopyTexPlan::Invalid;
            }
            (b.right - b.left, b.bottom - b.top, b.back - b.front)
        } else {
            (src_w, src_h, src_d)
        };
        let (dst_bw, dst_bh) = if dst_bc && !src_bc {
            (src_bw.saturating_mul(4), src_bh.saturating_mul(4))
        } else if !dst_bc && src_bc {
            (src_bw.div_ceil(4), src_bh.div_ceil(4))
        } else {
            (src_bw, src_bh)
        };
        if x.saturating_add(dst_bw) > dst_w_eff
            || y.saturating_add(dst_bh) > dst_h_eff
            || z.saturating_add(src_bd) > dst_d
        {
            return CopyTexPlan::Invalid;
        }
        return plan;
    }
    if let Some(b) = src_box {
        if dst_bc
            && ((b.left & 3) != 0
                || (b.top & 3) != 0
                || (b.right & 3) != 0
                || (b.bottom & 3) != 0)
        {
            return CopyTexPlan::Invalid;
        }
        let bw = b.right - b.left;
        let bh = b.bottom - b.top;
        let bd = b.back - b.front;
        if x.saturating_add(bw) > dst_w_eff
            || y.saturating_add(bh) > dst_h_eff
            || z.saturating_add(bd) > dst_d
        {
            return CopyTexPlan::Invalid;
        }
    }
    CopyTexPlan::Direct
}

/// Validates subresource indices, mip extents, box bounds, and 4-texel BC
/// alignment for `ID3D12GraphicsCommandList::CopyTextureRegion`.
#[cfg(windows)]
#[allow(clippy::too_many_arguments, dead_code)]
fn copy_texture_region_valid(
    dst_desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    dst_kind: u32,
    dst_sub: u32,
    x: u32,
    y: u32,
    z: u32,
    src_desc: Option<&windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC>,
    src_kind: u32,
    src_sub: u32,
    src_box: Option<windows::Win32::Graphics::Direct3D12::D3D12_BOX>,
) -> bool {
    plan_copy_texture_region(
        dst_desc, dst_kind, dst_sub, x, y, z, src_desc, src_kind, src_sub, None, src_box,
    ) != CopyTexPlan::Invalid
}

/// Bridges a cross-family same-block-size texture-to-texture `CopyTextureRegion`
/// (e.g. `BC3_UNORM` -> `BC7_UNORM` placed makeup/decal twins, or `R32_UINT` ->
/// `R9G9B9E5`) through a pooled `DEFAULT`-heap scratch buffer (`HostList::between`)
/// so raw bytes are copied losslessly without violating D3D12's same-family rule.
/// Returns `true` if the bridged copy was recorded.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn copy_texture_region_via_between(
    list: &crate::host::HostList,
    dst_res: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    dst_desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    dst_sub: u32,
    x: u32,
    y: u32,
    z: u32,
    src_res: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    src_desc: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    src_sub: u32,
    host_box: Option<*const windows::Win32::Graphics::Direct3D12::D3D12_BOX>,
) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    let Some(host) = crate::host::host() else {
        return false;
    };
    let Some((elem, block)) = crate::resource::element(src_desc.Format.0 as u32) else {
        return false;
    };
    let src_mips = u32::from(src_desc.MipLevels).max(1);
    let src_is_3d = src_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let src_level = src_sub % src_mips;
    let src_w = ((src_desc.Width as u32).checked_shr(src_level).unwrap_or(1)).max(1);
    let src_h = (src_desc.Height.checked_shr(src_level).unwrap_or(1)).max(1);
    let src_d = if src_is_3d {
        (u32::from(src_desc.DepthOrArraySize).checked_shr(src_level).unwrap_or(1)).max(1)
    } else {
        1u32
    };
    let (copy_w, copy_h, copy_d) = match host_box {
        Some(ptr) => {
            // SAFETY: caller validated `host_box` is a valid non-null `D3D12_BOX`.
            let b = unsafe { *ptr };
            (b.right - b.left, b.bottom - b.top, b.back - b.front)
        }
        None => (src_w, src_h, src_d),
    };
    let w_aligned = u64::from(copy_w).next_multiple_of(block);
    let h_aligned = u64::from(copy_h).next_multiple_of(block);
    let row_bytes = (w_aligned / block) * elem;
    let row_pitch = row_bytes.next_multiple_of(256);
    let rows = (h_aligned / block).max(1);
    let total_bytes = row_pitch
        .saturating_mul(rows)
        .saturating_mul(u64::from(copy_d.max(1)))
        .max(512);
    let Ok(width_u32) = u32::try_from(w_aligned) else { return false };
    let Ok(height_u32) = u32::try_from(h_aligned) else { return false };
    let Ok(pitch_u32) = u32::try_from(row_pitch) else { return false };
    let Some(between) = list.between(host, total_bytes) else {
        return false;
    };
    let src_fmt = DXGI_FORMAT(concrete_copy_format(src_desc.Format.0 as u32) as i32);
    let dst_fmt = DXGI_FORMAT(concrete_copy_format(dst_desc.Format.0 as u32) as i32);
    let fp_loc = |fmt: DXGI_FORMAT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed pointer kept alive by `list.deferred().between_uavs`.
        pResource: unsafe { std::mem::transmute_copy(&between) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: fmt,
                    Width: width_u32,
                    Height: height_u32,
                    Depth: copy_d,
                    RowPitch: pitch_u32,
                },
            },
        },
    };
    let sub_loc = |res: &ID3D12Resource, sub: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: borrowed live texture resource pointer.
        pResource: unsafe { std::mem::transmute_copy(res) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
    };
    let to_buf = fp_loc(src_fmt);
    let from_buf = fp_loc(dst_fmt);
    let src_loc = sub_loc(src_res, src_sub);
    let dst_loc = sub_loc(dst_res, dst_sub);
    let same_res = windows::core::Interface::as_raw(src_res) == windows::core::Interface::as_raw(dst_res);
    // SAFETY: `between` starts in `COMMON` (`uav_pool::take_uav`) and is left in
    // `COPY_SOURCE` so `HostList::between_common` returns it to `COMMON` at `Close()`.
    // When `src_res` and `dst_res` are the same `ID3D12Resource` (different subresources),
    // temporarily transition it `COPY_DEST -> COPY_SOURCE` for the read and back to
    // `COPY_DEST` for the write so `list.states` stays exact.
    unsafe {
        if same_res {
            crate::barstat::rb(
                &list.list,
                &[
                    crate::host::transition(
                        src_res,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                    crate::host::transition(
                        &between,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ),
                ],
            );
        } else {
            crate::barstat::rb(
                &list.list,
                &[crate::host::transition(
                    &between,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )],
            );
        }
        list.list.CopyTextureRegion(&to_buf, 0, 0, 0, &src_loc, host_box);
        if same_res {
            crate::barstat::rb(
                &list.list,
                &[
                    crate::host::transition(
                        dst_res,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ),
                    crate::host::transition(
                        &between,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                ],
            );
        } else {
            crate::barstat::rb(
                &list.list,
                &[crate::host::transition(
                    &between,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )],
            );
        }
        list.list.CopyTextureRegion(&dst_loc, x, y, z, &from_buf, None);
    }
    true
}

/// Zero-allocation filter for D3D12 clear rectangles (`right > left && bottom > top`).
#[cfg(windows)]
enum ClearRects<'a> {
    Full,
    Slice(&'a [windows::Win32::Foundation::RECT]),
    Filtered(Vec<windows::Win32::Foundation::RECT>),
    Skip,
}

#[cfg(windows)]
impl<'a> ClearRects<'a> {
    fn as_option(&'a self) -> Option<&'a [windows::Win32::Foundation::RECT]> {
        match self {
            Self::Full | Self::Skip => None,
            Self::Slice(s) => Some(s),
            Self::Filtered(v) => Some(v.as_slice()),
        }
    }
}

#[cfg(windows)]
fn validate_clear_rects(
    rects: Option<&[windows::Win32::Foundation::RECT]>,
) -> ClearRects<'_> {
    let Some(rs) = rects else {
        return ClearRects::Full;
    };
    if rs.is_empty() {
        return ClearRects::Full;
    }
    if rs.iter().all(|r| r.right > r.left && r.bottom > r.top) {
        return ClearRects::Slice(rs);
    }
    let valid: Vec<_> = rs
        .iter()
        .copied()
        .filter(|r| r.right > r.left && r.bottom > r.top)
        .collect();
    if valid.is_empty() {
        ClearRects::Skip
    } else {
        ClearRects::Filtered(valid)
    }
}

extern "system" fn copy_resource(this: This, dst: This, src: This) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return;
        };
        // Promote partial-mip (`held_only()`, `host.base > 0`) textures to full
        // mip 0 before resolving host copies so `CopyResource` sees matching
        // `MipLevels`/`Width`/`Height` on both sides.
        if !crate::texture::host_wrote(dst as usize) {
            crate::resource::want_level(dst, 0);
        }
        if !crate::texture::host_wrote(src as usize) {
            crate::resource::want_level(src, 0);
        }
        if let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        ) {
            if unlike(dst, src) {
                return;
            }
            // Two title textures over the same memory have one host
            // texture between them: the copy would be of that texture onto
            // itself, which the host does not allow, and it would change
            // nothing. It was recorded all the same, with the texture left
            // in the source state as the copy's destination (run 205's
            // debug layer: "CopyResource with its destination in the
            // COPY_SOURCE state", 37 times, a 2560x1440 depth texture).
            // Only the two state changes and the copy are left out: what
            // is noted of the textures stays as it was. After
            // triippywhale 6e502b3b.
            let same = windows::core::Interface::as_raw(to) == windows::core::Interface::as_raw(from);
            // A source the title fills itself is uploaded first (upstream
            // PR #671): a copy read whatever the host texture held.
            if crate::texture::title_written(from) {
                crate::texture::upload(list, src, from);
            }
            // Depth textures shaders also write: whole-resource copy overwrites
            // `dst` completely (skip copying stale twin data into `dst` first).
            if !same {
                list.twin_overwrite(dst);
                list.twin_use(src, false, false);
            } else {
                list.twin_use(dst, false, true);
                list.twin_use(src, false, false);
            }
            // A destination made level by level gets its levels' memory
            // ahead of this list (`crate::tiles`).
            crate::texture::card_writes(list, dst, to, None);
            crate::texture::host_written(dst);
            crate::texture::host_write_listed(list, dst);
            if same {
                SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::info!(
                        ?dst,
                        ?src,
                        "a copy between two title textures that share one host texture is left out: the first one"
                    );
                });
                return;
            }
            // SAFETY: live host `ID3D12Resource`s.
            let (to_desc, from_desc) = unsafe { (to.GetDesc(), from.GetDesc()) };
            if !copy_resource_compatible(&to_desc, &from_desc) {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::warn!(
                        ?dst,
                        ?src,
                        dst_dim = to_desc.Dimension.0,
                        dst_w = to_desc.Width,
                        dst_h = to_desc.Height,
                        dst_depth = to_desc.DepthOrArraySize,
                        dst_mips = to_desc.MipLevels,
                        src_dim = from_desc.Dimension.0,
                        src_w = from_desc.Width,
                        src_h = from_desc.Height,
                        src_depth = from_desc.DepthOrArraySize,
                        src_mips = from_desc.MipLevels,
                        "CopyResource skipped: incompatible host resource dimensions (would poison Close() with E_INVALIDARG)"
                    );
                });
                return;
            }
            ensure_states(list, &[(dst, COPY_DEST), (src, COPY_SOURCE)]);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
            list.record_op(crate::host::list_ops::OP_COPY_RES, dst as u64, src as u64);
            // SAFETY: an open list and live dimensionally compatible textures.
            unsafe { list.list.CopyResource(to, from) };
            // As for a region copy (`crate::resource::placed_twins`).
            for (twin, twin_levels) in crate::resource::placed_twins(dst) {
                // A whole copy only into a twin of as many levels and a format
                // of the same family; others get region copies only.
                let same = crate::resource::texture_memory(dst).zip(crate::resource::texture_memory(twin)).is_some_and(|((_, a), (_, b))| {
                    // SAFETY: 56 bytes in the description's layout each.
                    let (a, b) = unsafe {
                        (std::ptr::from_ref(&a).cast::<[u32; 14]>().read_unaligned(), std::ptr::from_ref(&b).cast::<[u32; 14]>().read_unaligned())
                    };
                    a[7] >> 16 == twin_levels
                        && crate::resource::family(crate::resource::pc_format(a[8])) == crate::resource::family(crate::resource::pc_format(b[8]))
                });
                if !same {
                    continue;
                }
                if !crate::texture::host_wrote(twin as usize) {
                    crate::resource::want_level(twin, 0);
                }
                let Some(other) = crate::resource::host_resource(twin) else { continue };
                // SAFETY: `other` is a live `ID3D12Resource`.
                let other_desc = unsafe { other.GetDesc() };
                if !copy_resource_compatible(&other_desc, &from_desc) {
                    continue;
                }
                crate::texture::host_written(twin);
                crate::texture::host_write_listed(list, twin);
                ensure_state(list, twin, COPY_DEST);
                list.record_op(crate::host::list_ops::OP_COPY_RES, twin as u64, src as u64);
                // SAFETY: an open list; live textures laid out alike.
                unsafe { list.list.CopyResource(other, from) };
            }
        } else if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) {
            buffer_copy(this, list, to, from, a.min(b) as usize);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src);
}

extern "system" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: crate::resource::PlacedFootprint,
}

/// Texture to texture on the GPU; buffer to texture through an upload
/// buffer filled at submission. Texture to buffer (read back) is not done
/// yet.
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::{D3D12_BOX, D3D12_TEXTURE_COPY_LOCATION};
        use windows::core::Interface;
        const FOOTPRINT: u32 = 1;
        // SAFETY: the title passes both locations (null is tolerated).
        let (Some(list), Some(&dst), Some(&src)) =
            (host_list(this), unsafe { dst.as_ref() }, unsafe {
                src.as_ref()
            })
        else {
            return;
        };
        #[cfg(feature = "diagnostics")]
        let mut laps = CopyLaps::new();
        // Promote partial-mip (`held_only()`, `host.base > 0`) destination texture
        // to full mip 0 before resolving `to` so subresource indices and extents match.
        if dst.kind != FOOTPRINT && !crate::texture::host_wrote(dst.resource as usize) {
            crate::resource::want_level(dst.resource, 0);
        }
        let Some(to) = crate::resource::host_resource(dst.resource) else {
            // Texture to buffer: a read back. The list copies the texels
            // into a host buffer of ours; once it has run they go to the
            // title's buffer (`HostList::defer_read_back`).
            // The title reads two tiny float targets back every frame (5x1
            // and 1x1 RGBA32F, 80 and 16 bytes: run 90), and read a buffer
            // nobody wrote. `VICTORY_READ_BACK=0` leaves them unmade, as
            // before.
            static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let made = read_back(list, dst, x, y, z, src, source_box);
            #[cfg(feature = "diagnostics")]
            {
                laps.lap(0);
                laps.done(|| format!("read back from {:?}, {made:?}", src.resource));
            }
            if n <= 16 || n.is_multiple_of(4096) || made.is_err() {
                static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if made.is_err() && REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 16 {
                    return;
                }
                let source = crate::resource::host_resource(src.resource).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{}x{} f{} mips {}", d.Width, d.Height, d.Format.0, d.MipLevels)
                });
                tracing::info!(
                    copies = n,
                    made = ?made,
                    source = ?source,
                    source_kind = src.kind,
                    destination_kind = dst.kind,
                    destination_offset = dst.footprint.offset,
                    destination_bytes = ?dst.footprint.bytes(),
                    "a texture to buffer copy (a read back)"
                );
            }
            return;
        };
        if unlike(dst.resource, src.resource) {
            return;
        }
        let mut from = src;
        // Both sides are the same subresource of one host texture (set below).
        let mut same = false;
        let mut src_texture: Option<&windows::Win32::Graphics::Direct3D12::ID3D12Resource> = None;
        let _upload; // keeps the source alive while this call records it
        #[cfg(feature = "diagnostics")]
        let mut read = None;
        if src.kind == FOOTPRINT {
            let (Some(host), Some(bytes)) = (crate::host::host(), src.footprint.bytes()) else {
                return;
            };
            let Some(data) = buffer_range(src.resource, src.footprint.offset, bytes) else {
                return;
            };
            let (buffer, offset) = match list.place_source(data as usize, bytes as usize) {
                // What shaders wrote to it, at this place of the list.
                Some(buffer) => (buffer, 0u64),
                None => {
                    let Some((buffer, offset, staging)) = list.upload_at(host, bytes, 512) else {
                        return;
                    };
                    // The list owns this mapped D3D12 upload buffer. Wine can
                    // report its address as MEM_FREE, so use the host-upload
                    // path. Snapshot immediately for `hair_resolve_cs` colour
                    // tables whose source rows may be reused before submission.
                    if crate::hairtables::read_at_recording(dst.kind == FOOTPRINT, dst.resource as usize) {
                        list.fill_now(staging, data, bytes as usize);
                    } else {
                        list.defer_fill_buffer_at(&buffer, offset, staging, data, bytes as usize);
                    }
                    (buffer, offset)
                }
            };
            from.resource = buffer.as_raw().cast_const().cast();
            from.footprint.offset = offset;
            from.footprint.format = concrete_copy_format(crate::resource::pc_format(from.footprint.format));
            #[cfg(feature = "diagnostics")]
            {
                // SAFETY: a live buffer.
                read = Some((unsafe { buffer.GetGPUVirtualAddress() } + offset, bytes));
            }
            _upload = buffer;
        } else {
            if !crate::texture::host_wrote(src.resource as usize) {
                crate::resource::want_level(src.resource, 0);
            }
            let Some(texture) = crate::resource::host_resource(src.resource) else {
                return;
            };
            src_texture = Some(texture);
            // The same subresource of one host texture on both sides (two
            // title textures over one memory): not a copy the host allows.
            // The states and the copy are left out below; the rest is
            // noted as before.
            same = texture.as_raw() == to.as_raw()
                && src.kind != FOOTPRINT
                && dst.kind != FOOTPRINT
                && src.footprint.offset as u32 == dst.footprint.offset as u32;
            list.twin_use(src.resource, false, false);
            if crate::texture::title_written(texture) {
                crate::texture::upload(list, src.resource, texture);
            }
            if !same {
                ensure_state(list, src.resource, COPY_SOURCE);
            }
            from.resource = texture.as_raw().cast_const().cast();
        }
        #[cfg(feature = "diagnostics")]
        laps.lap(1);
        // A depth texture shaders also write: what they wrote, first (the
        // source above too).
        list.twin_use(dst.resource, false, true);
        // The first copy into a texture of the title's: what it does not
        // write is zeros, as in a texture that was an allocation of its own
        // (`VICTORY_COPY_OVER_TITLE=title`: what title memory holds, which
        // may be another texture's: specks on the waitress's forehead were
        // left in run n04). (The host
        // copy is cut from a block and held whatever lay there, and no
        // upload is made once a copy wrote it: the atlas the title copies
        // its baked decorations into, a 2048x2048 BC3 texture of which a
        // bake writes 256x256 at most, was drawn over a character's face
        // with other textures' bytes wherever nothing was baked, runs n01 and
        // textures-1.)
        static OVER: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let over = *OVER.get_or_init(|| match std::env::var("VICTORY_COPY_OVER_TITLE").as_deref() {
            Ok("0") => 0,
            Ok("title") => 1,
            _ => 2,
        });
        if over != 0 && crate::texture::title_written(to) && !crate::texture::host_wrote(dst.resource as usize) {
            // One a list uploaded, or a draw sampled, holds the title's.
            if over == 2 && !list.used(dst.resource as usize) && !crate::texture::is_staged(dst.resource) {
                if let Some(host) = crate::host::host() {
                    ensure_state(list, dst.resource, COPY_DEST);
                    let _ = list.first_use(dst.resource as usize);
                    crate::texture::zeros(list, host, to);
                }
            } else {
                crate::texture::upload(list, dst.resource, to);
            }
            // (Done before the title's copy writes over it.)
            if list.used(dst.resource as usize) {
                ensure_state(list, dst.resource, COPY_SOURCE);
            }
        }
        #[cfg(feature = "diagnostics")]
        laps.lap(2);
        // A destination made level by level gets the level's memory ahead
        // of this list (`crate::tiles`): the title's bake copies each level
        // of its result into a block-compressed texture of that kind, and
        // a copy into a level without memory is dropped.
        crate::texture::card_writes(list, dst.resource, to, Some(dst.footprint.offset as u32));
        crate::texture::host_written(dst.resource);
        #[cfg(feature = "diagnostics")]
        laps.lap(3);
        crate::texture::host_write_listed(list, dst.resource);
        if same {
            SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        ensure_state(list, dst.resource, COPY_DEST);
        let mut to_location = dst;
        to_location.resource = to.as_raw().cast_const().cast();
        let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
        // Validate subresource indices, mip extents, box bounds, and BC alignment
        // against the actual host `ID3D12Resource::GetDesc()` so an OOB or partial-mip
        // copy can never poison `ID3D12GraphicsCommandList::Close()` with `E_INVALIDARG`.
        // SAFETY: `to` and `src_texture` are live `ID3D12Resource`s; `host_box` is valid if `Some`.
        let (to_desc, src_desc, box_val) = unsafe {
            (
                to.GetDesc(),
                src_texture.map(|t| t.GetDesc()),
                host_box.map(|b| *b),
            )
        };
        let src_fp = (src.kind == FOOTPRINT).then_some(&from.footprint);
        let mut plan = plan_copy_texture_region(
            &to_desc,
            dst.kind,
            dst.footprint.offset as u32,
            x,
            y,
            z,
            src_desc.as_ref(),
            src.kind,
            src.footprint.offset as u32,
            src_fp,
            box_val,
        );
        // Same host `ID3D12Resource` with different subresources (e.g. in-place mip
        // shift): route through `between` so whole-resource state tracking never leaves
        // `src_sub` in `COPY_DEST` during the read.
        if plan == CopyTexPlan::Direct
            && src_texture.is_some_and(|t| t.as_raw() == to.as_raw())
            && copy_formats_bridgeable(to_desc.Format.0, to_desc.Format.0)
        {
            plan = CopyTexPlan::BridgeThroughBuffer;
        }
        if plan == CopyTexPlan::Invalid {
            static SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 16 || n.is_multiple_of(1024) {
                tracing::warn!(
                    skipped = n + 1,
                    ?dst.resource,
                    ?src.resource,
                    dst_w = to_desc.Width,
                    dst_h = to_desc.Height,
                    dst_mips = to_desc.MipLevels,
                    dst_fmt = to_desc.Format.0,
                    dst_sub = dst.footprint.offset as u32,
                    x,
                    y,
                    z,
                    src_kind = src.kind,
                    src_fmt = src_desc.map_or(from.footprint.format as i32, |d| d.Format.0),
                    src_sub = src.footprint.offset as u32,
                    box_val = ?box_val,
                    "CopyTextureRegion skipped: out-of-bounds subresource/box, unaligned BC rect, or incompatible format (would poison Close() with E_INVALIDARG)"
                );
            }
            return;
        }
        // If uploading from a buffer whose footprint format has the same block
        // size as `to_desc` but a different typeless family (e.g. BC3 -> BC7),
        // reinterpret the buffer footprint in `to_desc`'s concrete format.
        let mut main_from = from;
        if src.kind == FOOTPRINT
            && !copy_formats_same_family(to_desc.Format.0, main_from.footprint.format as i32)
        {
            main_from.footprint.format = concrete_copy_format(to_desc.Format.0 as u32);
        }
        #[cfg(feature = "diagnostics")]
        {
            let text = || {
                // SAFETY: a live texture; the box is the title's or null.
                let (d, b) = unsafe { (to.GetDesc(), host_box.map(|b| *b)) };
                format!(
                    "copy to {:?} {}x{} f{} sub/kind {} at {x},{y},{z} from {:?} kind {} footprint {:?} box {b:?}",
                    dst.resource,
                    d.Width,
                    d.Height,
                    d.Format.0,
                    dst.kind,
                    src.resource,
                    src.kind,
                    (src.kind == FOOTPRINT).then_some(src.footprint)
                )
            };
            match read {
                Some(range) => list.note_read(text, range),
                None => list.note_op(text),
            }
        }
        const _: () =
            assert!(size_of::<CopyLocation>() == size_of::<D3D12_TEXTURE_COPY_LOCATION>());
        list.record_op(
            crate::host::list_ops::OP_COPY_TEX_REG,
            dst.resource as u64,
            (dst.footprint.offset << 32) | (src.footprint.offset & 0xffff_ffff),
        );
        match plan {
            CopyTexPlan::Direct => {
                // SAFETY: an open list; both locations validated in the host's layout,
                // naming live resources in the same typeless format family.
                unsafe {
                    list.list.CopyTextureRegion(
                        (&raw const to_location).cast(),
                        x,
                        y,
                        z,
                        (&raw const main_from).cast(),
                        host_box,
                    )
                };
            }
            CopyTexPlan::BridgeThroughBuffer => {
                if let (Some(stex), Some(sdesc)) = (src_texture, src_desc.as_ref()) {
                    let _ = copy_texture_region_via_between(
                        list,
                        to,
                        &to_desc,
                        dst.footprint.offset as u32,
                        x,
                        y,
                        z,
                        stex,
                        sdesc,
                        src.footprint.offset as u32,
                        host_box,
                    );
                }
            }
            CopyTexPlan::Invalid => unreachable!(),
        }
        // Views placed over the destination before this copy have resources
        // of their own (`crate::resource::placed_twins`): they get the copy too.
        let dst_levels = crate::resource::texture_memory(dst.resource).map_or(1, |(_, d)| {
            // SAFETY: 56 bytes in the description's layout.
            (unsafe { std::ptr::from_ref(&d).cast::<[u32; 14]>().read_unaligned() }[7] >> 16).max(1)
        });
        for (twin, twin_levels) in crate::resource::placed_twins(dst.resource) {
            // The same level and layer in the twin, which may have fewer levels or slices.
            let sub = dst.footprint.offset as u32;
            let (level, layer) = (sub % dst_levels, sub / dst_levels);
            if level >= twin_levels.max(1) {
                continue;
            }
            // All of its levels, as the destination has (a copy made of the
            // levels views showed would take the copy's levels at other indices).
            if !crate::texture::host_wrote(twin as usize) {
                crate::resource::want_level(twin, 0);
            }
            let Some(other) = crate::resource::host_resource(twin) else { continue };
            // SAFETY: `other` is a live `ID3D12Resource`.
            let tdesc = unsafe { other.GetDesc() };
            let twin_mips = u32::from(tdesc.MipLevels).max(1).min(twin_levels.max(1));
            let is_3d = tdesc.Dimension
                == windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE3D;
            let twin_slices = if is_3d {
                1u32
            } else {
                u32::from(tdesc.DepthOrArraySize).max(1)
            };
            if level >= twin_mips || layer >= twin_slices {
                continue;
            }
            let twin_sub = level + layer * twin_mips;
            let mut twin_plan = plan_copy_texture_region(
                &tdesc,
                dst.kind,
                twin_sub,
                x,
                y,
                z,
                src_desc.as_ref(),
                src.kind,
                src.footprint.offset as u32,
                src_fp,
                box_val,
            );
            if twin_plan == CopyTexPlan::Direct
                && src_texture.is_some_and(|t| t.as_raw() == other.as_raw())
            {
                if src.footprint.offset as u32 == twin_sub {
                    continue;
                }
                if copy_formats_bridgeable(tdesc.Format.0, tdesc.Format.0) {
                    twin_plan = CopyTexPlan::BridgeThroughBuffer;
                }
            }
            if twin_plan == CopyTexPlan::Invalid {
                static TWIN_SKIPPED: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let n = TWIN_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < 16 || n.is_multiple_of(1024) {
                    tracing::warn!(
                        skipped = n + 1,
                        ?twin,
                        twin_fmt = tdesc.Format.0,
                        twin_sub,
                        src_kind = src.kind,
                        src_fmt = src_desc.map_or(from.footprint.format as i32, |d| d.Format.0),
                        src_sub = src.footprint.offset as u32,
                        "placed_twins CopyTextureRegion skipped: incompatible layout/format (would poison Close() with E_INVALIDARG)"
                    );
                }
                continue;
            }
            crate::texture::host_written(twin);
            crate::texture::host_write_listed(list, twin);
            ensure_state(list, twin, COPY_DEST);
            list.record_op(
                crate::host::list_ops::OP_COPY_TWIN_TEX,
                twin as u64,
                (u64::from(twin_sub) << 32) | (src.footprint.offset & 0xffff_ffff),
            );
            match twin_plan {
                CopyTexPlan::Direct => {
                    let mut location = dst;
                    location.resource = other.as_raw().cast_const().cast();
                    location.footprint.offset = u64::from(twin_sub);
                    let mut twin_from = from;
                    if src.kind == FOOTPRINT
                        && !copy_formats_same_family(tdesc.Format.0, twin_from.footprint.format as i32)
                    {
                        twin_from.footprint.format = concrete_copy_format(tdesc.Format.0 as u32);
                    }
                    // SAFETY: validated subresource, extents, BC alignment, and format family.
                    unsafe {
                        list.list.CopyTextureRegion(
                            (&raw const location).cast(),
                            x,
                            y,
                            z,
                            (&raw const twin_from).cast(),
                            host_box,
                        )
                    };
                }
                CopyTexPlan::BridgeThroughBuffer => {
                    if let (Some(stex), Some(sdesc)) = (src_texture, src_desc.as_ref()) {
                        let _ = copy_texture_region_via_between(
                            list,
                            other,
                            &tdesc,
                            twin_sub,
                            x,
                            y,
                            z,
                            stex,
                            sdesc,
                            src.footprint.offset as u32,
                            host_box,
                        );
                    }
                }
                CopyTexPlan::Invalid => unreachable!(),
            }
        }
        #[cfg(feature = "diagnostics")]
        {
            laps.lap(4);
            laps.done(|| format!("copy to {:?} kind {} from {:?} kind {}", dst.resource, dst.kind, src.resource, src.kind));
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, x, y, z, src, source_box);
}

/// Records a texture to buffer copy (a read back) of [`copy_texture_region`]
/// into `list`, or says why not.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)] // the method's own arguments
fn read_back(
    list: &crate::host::HostList,
    dst: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: CopyLocation,
    source_box: *const [u32; 6],
) -> Result<(), &'static str> {
    use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
    use windows::core::Interface;
    const FOOTPRINT: u32 = 1;
    if dst.kind != FOOTPRINT || src.kind == FOOTPRINT {
        return Err("not a texture subresource into a placed footprint");
    }
    if (x, y, z) != (0, 0, 0) {
        return Err("a destination corner other than the footprint's");
    }
    let host = crate::host::host().ok_or("no host")?;
    let (footprint, [size, row, rows, pitch]) = dst.footprint.host_rows().ok_or("an unknown format")?;
    // The title's buffer holds every row at its own pitch.
    let bytes = pitch * (rows - 1) + row;
    let data = buffer_range(dst.resource, dst.footprint.offset, bytes).ok_or("a destination outside its buffer")?;
    let texture = crate::resource::host_resource(src.resource).ok_or("no host texture")?;
    // Validate source subresource, MSAA, box, and footprint format against the
    // host texture before recording so an invalid read-back cannot poison Close().
    // SAFETY: `texture` is a live `ID3D12Resource`; `source_box` is valid if non-null.
    let sdesc = unsafe { texture.GetDesc() };
    let src_sub = src.footprint.offset as u32;
    let src_mips = u32::from(sdesc.MipLevels).max(1);
    let src_is_3d = sdesc.Dimension
        == windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let src_slices = if src_is_3d {
        1u32
    } else {
        u32::from(sdesc.DepthOrArraySize).max(1)
    };
    if sdesc.SampleDesc.Count > 1 || src_sub / src_mips >= src_slices {
        return Err("read-back source subresource out of bounds or MSAA");
    }
    let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
    if let Some(b_ptr) = host_box {
        // SAFETY: `source_box` is non-null and valid for this call.
        let b = unsafe { *b_ptr };
        let src_level = src_sub % src_mips;
        let src_w = ((sdesc.Width as u32).checked_shr(src_level).unwrap_or(1)).max(1);
        let src_h = (sdesc.Height.checked_shr(src_level).unwrap_or(1)).max(1);
        let src_d = if src_is_3d {
            (u32::from(sdesc.DepthOrArraySize).checked_shr(src_level).unwrap_or(1)).max(1)
        } else {
            1u32
        };
        let src_bc = is_bc_format(sdesc.Format.0);
        let src_w_eff = if src_bc { (src_w + 3) & !3 } else { src_w };
        let src_h_eff = if src_bc { (src_h + 3) & !3 } else { src_h };
        if b.left >= b.right
            || b.top >= b.bottom
            || b.front >= b.back
            || b.right > src_w_eff
            || b.bottom > src_h_eff
            || b.back > src_d
            || (src_bc && ((b.left & 3) != 0 || (b.top & 3) != 0 || (b.right & 3) != 0 || (b.bottom & 3) != 0))
        {
            return Err("read-back source box out of bounds or unaligned");
        }
    }
    let buffer = host.read_back(size).ok_or("no read-back buffer")?;
    // As a texture source of any copy: what shaders wrote to a depth twin
    // and what the title wrote itself first, then the state.
    list.twin_use(src.resource, false, false);
    if crate::texture::title_written(texture) {
        crate::texture::upload(list, src.resource, texture);
    }
    ensure_state(list, src.resource, COPY_SOURCE);
    let mut from = src;
    from.resource = texture.as_raw().cast_const().cast();
    let mut to = dst;
    to.resource = buffer.resource().as_raw().cast_const().cast();
    to.footprint = footprint;
    to.footprint.format = concrete_copy_format(crate::resource::pc_format(to.footprint.format));
    if !copy_formats_same_family(sdesc.Format.0, to.footprint.format as i32) {
        if copy_formats_bridgeable(sdesc.Format.0, to.footprint.format as i32) {
            to.footprint.format = concrete_copy_format(sdesc.Format.0 as u32);
        } else {
            return Err("read-back footprint format incompatible with source texture");
        }
    }
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "read back of {:?} sub {} into buffer {:?}+{:#x}: {rows} rows of {row} bytes",
            src.resource, src.footprint.offset as u32, dst.resource, dst.footprint.offset
        )
    });
    // SAFETY: an open list; both locations in the host's layout (asserted
    // in `copy_texture_region`), naming a live texture and our buffer, which
    // the list keeps until it is reset; the box is the title's.
    unsafe {
        list.list
            .CopyTextureRegion((&raw const to).cast(), 0, 0, 0, (&raw const from).cast(), host_box)
    };
    list.defer_read_back(buffer, data, [row as usize, rows as usize, pitch as usize]);
    Ok(())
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

extern "system" fn resolve(
    this: This,
    dst: This,
    dst_sub: u32,
    src: This,
    src_sub: u32,
    format: u32,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        )
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOLVE_MODE_AVERAGE, ID3D12GraphicsCommandList1,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        use windows::core::Interface;
        const RESOLVE_DEST: u32 = 0x1000;
        const RESOLVE_SOURCE: u32 = 0x2000;
        if unlike(dst, src) {
            return;
        }
        // Depth textures shaders also write: what they wrote, first.
        list.twin_use(dst, false, true);
        list.twin_use(src, false, false);
        // As for a copy (`crate::tiles`).
        crate::texture::card_writes(list, dst, to, Some(dst_sub));
        ensure_states(list, &[(dst, RESOLVE_DEST), (src, RESOLVE_SOURCE)]);
        crate::texture::host_written(dst);
        crate::texture::host_write_listed(list, dst);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("resolve {src:?} to {dst:?} format {format}"));
        // SAFETY: an open list and live textures; the region is inside both.
        unsafe {
            let (a, b) = (to.GetDesc(), from.GetDesc());
            let format = if crate::resource::stands_in(dst) { a.Format } else { DXGI_FORMAT(format as i32) };
            if (a.Width, a.Height) == (b.Width, b.Height) {
                list.list
                    .ResolveSubresource(to, dst_sub, from, src_sub, format);
            } else if let Ok(list1) = list.list.cast::<ID3D12GraphicsCommandList1>() {
                // The console clips a larger source to the destination.
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: a.Width.min(b.Width) as i32,
                    bottom: a.Height.min(b.Height) as i32,
                };
                list1.ResolveSubresourceRegion(
                    to,
                    dst_sub,
                    0,
                    0,
                    from,
                    src_sub,
                    Some(&rect),
                    format,
                    D3D12_RESOLVE_MODE_AVERAGE,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_sub, src, src_sub, format);
}

#[repr(C)]
pub(crate) struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// A clear the host never did, counted by why: 0 colour clear with no host
/// list, 1 no view recorded at its handle, 2 no host texture, 3 to 5 the same
/// for depth clears. The first of each kind is logged with its handle, then
/// every 4096th.
#[cfg(windows)]
fn clear_lost(why: usize, handle: u64, resource: This) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static LOST: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
    const WHY: [&str; 3] = ["no host list", "no view at the handle", "no host texture"];
    let n = LOST[why].fetch_add(1, Relaxed) + 1;
    if n == 1 || n.is_multiple_of(4096) {
        tracing::warn!(
            depth = why >= 3,
            why = WHY[why % 3],
            lost = n,
            handle = format_args!("{handle:#x}"),
            resource = ?resource,
            "a clear the host never did"
        );
    }
}

extern "system" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return clear_lost(0, handle, std::ptr::null());
        };
        let Some(record) = crate::descriptor::rtv_record(handle) else {
            return clear_lost(1, handle, std::ptr::null());
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return clear_lost(2, handle, record.resource);
        };
        // SAFETY: the title passes four floats (null is tolerated).
        let Some(color) = (unsafe { color.as_ref() }) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        let clear_rects = validate_clear_rects(rects);
        if matches!(clear_rects, ClearRects::Skip) {
            return;
        }
        const RENDER_TARGET: u32 = 0x4;
        flush_state_barriers(list);
        let target_state = crate::host::legal_state(texture, RENDER_TARGET);
        let rtv = host.rtv(Some(texture), record.desc().as_ref());
        list.record_op(crate::host::list_ops::OP_CLEAR_RTV, record.resource as u64, count as u64);
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            if let Some((_, before)) = list.transition(record.resource, target_state) {
                use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
                crate::barstat::rb(&list.list, &[crate::host::transition(
                    texture,
                    State(before as i32),
                    State(target_state as i32),
                )]);
            }
            list.list.ClearRenderTargetView(rtv, color, clear_rects.as_option());
        }
        list.linear_texture_written(record.resource);
    }
    #[cfg(not(windows))]
    let _ = (this, handle, color, count, rects);
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
        let Some(list) = host_list(this) else {
            return clear_lost(3, handle, std::ptr::null());
        };
        let Some(record) = crate::descriptor::dsv_record(handle) else {
            return clear_lost(4, handle, std::ptr::null());
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return clear_lost(5, handle, record.resource);
        };
        let clear_flags = flags & 3;
        if clear_flags == 0 {
            return;
        }
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        let clear_rects = validate_clear_rects(rects);
        if matches!(clear_rects, ClearRects::Skip) {
            return;
        }
        const DEPTH_WRITE: u32 = 0x10;
        // A depth texture shaders also write: skip copying stale twin data into
        // `depth` when this clear overwrites the entire single-subresource
        // texture and every plane represented by its twin.
        let whole_clear = rects.is_none()
            && crate::resource::has_twin(record.resource)
            && crate::resource::twin(record.resource).is_some_and(|twin| {
                // SAFETY: live host texture.
                let desc = unsafe { texture.GetDesc() };
                if desc.MipLevels != 1 || desc.DepthOrArraySize != 1 {
                    return false;
                }
                if twin.through.is_some() {
                    (flags & 2 != 0) && (twin.plane.is_none() || (flags & 1 != 0))
                } else {
                    flags & 1 != 0
                }
            });
        if whole_clear {
            list.twin_overwrite(record.resource);
        } else {
            list.twin_use(record.resource, false, true);
        }
        ensure_state(list, record.resource, DEPTH_WRITE);
        if crate::resource::depth_and_unordered(record.resource) {
            crate::resource::DEPTH_UNORDERED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let dsv = host.dsv(texture, record.depth_desc().as_ref());
        list.record_op(crate::host::list_ops::OP_CLEAR_DSV, record.resource as u64, u64::from(clear_flags));
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            list.list
                .ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(clear_flags as i32), depth, stencil, clear_rects.as_option())
        };
    }
    #[cfg(not(windows))]
    let _ = (this, handle, flags, depth, stencil, count, rects);
}

/// What a clear of an unordered access view sets: four integers or four
/// floats.
#[derive(Clone, Copy)]
enum ClearValues {
    Uint([u32; 4]),
    Float([f32; 4]),
}

/// `ClearUnorderedAccessViewUint` (0x1a8) and `…Float` (0x1b0), `(view in
/// the current heap, view's CPU handle, resource, values, rectangle count,
/// rectangles)`: a texture's unordered access view set to
/// `values`, on the host list at its place in the title's. The view is the
/// one the title recorded at its CPU handle. The host takes a clear's views
/// from heaps of ours ([`ClearViews`]), the shader-visible one put on the
/// list for the clear; the title's heaps, root signatures and pipeline go
/// back after, as for any external pass. The texture is the host's from
/// then on (what the title's memory holds is older).
///
/// shortcut: a buffer's view is not cleared (logged once): a buffer's host
/// copy mirrors title memory by address, which this does not reach; add
/// it when a title clears one.
extern "system" fn clear_uav_uint(
    this: This,
    _gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const Rect,
) {
    // SAFETY: the title passes four integers (null is tolerated).
    if let Some(&values) = unsafe { values.as_ref() } {
        clear_uav(this, cpu, resource, ClearValues::Uint(values), count, rects);
    }
}

/// See [`clear_uav_uint`].
extern "system" fn clear_uav_float(
    this: This,
    _gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    // SAFETY: the title passes four floats (null is tolerated).
    if let Some(&values) = unsafe { values.as_ref() } {
        clear_uav(
            this,
            cpu,
            resource,
            ClearValues::Float(values),
            count,
            rects,
        );
    }
}

fn clear_uav(
    this: This,
    cpu: u64,
    resource: This,
    values: ClearValues,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::RECT;
        let Some(crate::descriptor::View::Unordered(viewed, _, desc)) =
            crate::descriptor::view(cpu)
        else {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    cpu,
                    "a clear of an unordered access view not recorded here: not done"
                )
            });
            return;
        };
        let resource = if resource.is_null() {
            viewed
        } else {
            resource as usize
        };
        let rects: Vec<RECT> = if count > 0 && !rects.is_null() {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast::<RECT>(), count as usize) }.to_vec()
        } else {
            Vec::new()
        };
        with_state(this, |_, state| state.cleared_uav());
        external(
            this,
            Box::new(move |list| clear_uav_on_host(list, resource as This, desc, values, &rects)),
        );
    }
    #[cfg(not(windows))]
    let _ = (this, cpu, resource, values, count, rects);
}

/// The views clears take: a ring of slots in a shader-visible heap and the
/// same in a CPU-only one (the host's clear takes both). A slot comes round
/// again after `ClearViews::SLOTS` clears, long after the frames in flight
/// that could read it.
#[cfg(windows)]
struct ClearViews {
    shader: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    cpu: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    step: u32,
    next: u32,
}

#[cfg(windows)]
impl ClearViews {
    const SLOTS: u32 = 4096;
}

#[cfg(windows)]
fn clear_uav_on_host(
    list: &crate::host::HostList,
    resource: This,
    desc: Option<[u32; 10]>,
    values: ClearValues,
    rects: &[windows::Win32::Foundation::RECT],
) -> bool {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        D3D12_GPU_DESCRIPTOR_HANDLE,
    };
    static VIEWS: std::sync::Mutex<Option<ClearViews>> = std::sync::Mutex::new(None);
    const UNORDERED: u32 = 0x8;
    struct ClearUavAccounting {
        executed: bool,
    }
    impl Drop for ClearUavAccounting {
        fn drop(&mut self) {
            if !self.executed {
                crate::cardmeter::note_clear_uav_skipped();
            }
        }
    }
    crate::cardmeter::note_clear_uav_attempted();
    let mut uav_acct = ClearUavAccounting { executed: false };
    let Some(host) = crate::host::host() else {
        return false;
    };
    if crate::resource::host_resource(resource).is_none() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("a clear of a buffer's unordered access view: not done"));
        return false;
    }
    // A clear of some rectangles keeps the rest: the texture's contents first.
    if crate::external::prepare_input(list, resource).is_none() {
        return false;
    }
    let Some((texture, state)) = crate::external::host_texture(list, resource, UNORDERED) else {
        return false;
    };
    if state != UNORDERED {
        return false;
    }
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if views.is_none() {
        let heap = |flags| {
            // SAFETY: a plain heap description.
            unsafe {
                host.device.CreateDescriptorHeap::<windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap>(
                    &D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: ClearViews::SLOTS,
                        Flags: flags,
                        NodeMask: 0,
                    },
                )
            }
        };
        match (
            heap(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE),
            heap(D3D12_DESCRIPTOR_HEAP_FLAG_NONE),
        ) {
            (Ok(shader), Ok(cpu)) => {
                // SAFETY: a plain query.
                let step = unsafe {
                    host.device
                        .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                };
                *views = Some(ClearViews {
                    shader,
                    cpu,
                    step,
                    next: 0,
                });
            }
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(error = %e, "clears of unordered access views: no heap for their views");
                return false;
            }
        }
    }
    let Some(v) = views.as_mut() else {
        return false;
    };
    let offset = (v.next % ClearViews::SLOTS) * v.step;
    v.next = v.next.wrapping_add(1);
    let desc = desc.map(|d| crate::descriptor::host::uav_desc(&d));
    let desc = desc.as_ref().map(std::ptr::from_ref);
    // SAFETY: an open list, a live texture in the unordered access state,
    // slots of our heaps no frame in flight reads.
    unsafe {
        let at = |heap: &windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap| {
            D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + offset as usize,
            }
        };
        let (shader_cpu, cpu) = (at(&v.shader), at(&v.cpu));
        host.device
            .CreateUnorderedAccessView(&texture, None, desc, shader_cpu);
        host.device
            .CreateUnorderedAccessView(&texture, None, desc, cpu);
        let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: v.shader.GetGPUDescriptorHandleForHeapStart().ptr + u64::from(offset),
        };
        let clear_rects = validate_clear_rects(Some(rects));
        if matches!(clear_rects, ClearRects::Skip) {
            return true;
        }
        let uav_rects = clear_rects.as_option().unwrap_or(&[]);
        uav_acct.executed = true;
        crate::cardmeter::note_clear_uav_executed();
        let _cm_span = crate::cardmeter::NamedSpanGuard::begin(&list.list, "clear_uav_host");
        list.list.SetDescriptorHeaps(&[Some(v.shader.clone())]);
        list.record_op(crate::host::list_ops::OP_CLEAR_UAV, resource as u64, rects.len() as u64);
        match values {
            ClearValues::Uint(values) => list
                .list
                .ClearUnorderedAccessViewUint(gpu, cpu, &texture, &values, uav_rects),
            ClearValues::Float(values) => list
                .list
                .ClearUnorderedAccessViewFloat(gpu, cpu, &texture, &values, uav_rects),
        }
    }
    list.invalidate_all_twins();
    crate::external::output_written(resource);
    true
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && dst != 0
        && src != 0
    {
        let len = len as usize;
        if list.place_copy(dst as usize, src as usize, len) {
            with_state(this, |_, state| state.copied());
            return;
        }
        list.defer(move || {
            if crate::texture::committed(src as *const u8, len)
                && crate::texture::committed(dst as *const u8, len)
            {
                // SAFETY: both ranges are committed title memory.
                unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src, len);
}

/// `DriverHintX(feature, value)`: no hints for the host.
extern "system" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}

/// D3D12 per-axis limit for `ID3D12GraphicsCommandList::Dispatch` thread groups
/// (`D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION`).
pub(crate) const DIRECT_DISPATCH_GROUP_LIMIT: u32 = 65_535;

/// Clamps direct `Dispatch(x, y, z)` thread-group counts to the D3D12 per-axis
/// limit (`65,535`) so oversized console dispatches never trigger device loss.
/// Indirect `ExecuteIndirect(DISPATCH)` splitting is intentionally NOT touched
/// here (deferred to the shader-ABI wave).
#[inline]
pub(crate) fn clamp_direct_dispatch(groups: [u32; 3]) -> ([u32; 3], bool) {
    let out = [
        groups[0].min(DIRECT_DISPATCH_GROUP_LIMIT),
        groups[1].min(DIRECT_DISPATCH_GROUP_LIMIT),
        groups[2].min(DIRECT_DISPATCH_GROUP_LIMIT),
    ];
    (out, out != groups)
}

#[cfg(windows)]
const CLAMP_SIGNATURES: usize = 64;

#[cfg(windows)]
fn first_clamp_signature(seen: &mut Vec<(usize, [u32; 3])>, signature: (usize, [u32; 3])) -> bool {
    if seen.len() >= CLAMP_SIGNATURES || seen.contains(&signature) {
        return false;
    }
    seen.push(signature);
    true
}

#[cfg(windows)]
#[cold]
pub(crate) fn warn_clamped_dispatch(pipeline: usize, requested: [u32; 3], clamped: [u32; 3]) {
    static SEEN: std::sync::Mutex<Vec<(usize, [u32; 3])>> = std::sync::Mutex::new(Vec::new());
    if first_clamp_signature(
        &mut SEEN.lock().unwrap_or_else(|e| e.into_inner()),
        (pipeline, requested),
    ) {
        tracing::warn!(
            pipeline = format_args!("{pipeline:#x}"),
            ?requested,
            ?clamped,
            "dispatch: clamped direct thread groups to the D3D12 per-axis limit (65535)"
        );
    }
}

/// `DispatchX(x, y, z, flags)`: a dispatch with console flags, of which the
/// host follows one: the counts are threads, not groups (`draw.rs`
/// `THREAD_DIMENSIONS`; the ray-tracing structure builder dispatches this way).
extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    count_dispatch();
    #[cfg(windows)]
    with_state(this, |list, s| s.dispatch(list, x, y, z, flags));
    #[cfg(not(windows))]
    let _ = (this, x, y, z, flags);
}

/// `BeginQuery`/`EndQuery(heap, type, index)`: queries are answered when
/// resolved.
extern "system" fn query_mark(_: This, _heap: This, _kind: u32, _index: u32) {}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Timestamps
/// (type 2) are the GPU clock then; occlusion counts (0) say a million
/// samples passed and binary occlusion (1) visible, so nothing is culled
/// by a query.
/// shortcut: no query runs on the host GPU; results are plausible values,
/// not measured ones (time spans come out as the submission's length).
extern "system" fn resolve_queries(
    this: This,
    _heap: This,
    kind: u32,
    _first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    let Some(end) = offset.checked_add(u64::from(count) * bytes) else {
        return;
    };
    if end > size {
        return;
    }
    for i in 0..u64::from(count) {
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            defer_write(this, at as u64, what, 8);
        }
    }
}

/// IUnknown 3, object 4, device child 1, allocator 2.
static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};
const _: () = assert!(object::slots(&ALLOCATOR_FUNCTIONS) >= object::console_slots::ALLOCATOR);

extern "system" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    #[cfg(windows)]
    with_binding(this, |state| state.set_pipeline(pipeline));
    #[cfg(not(windows))]
    let _ = this;
}

/// Pipeline syncs: waits for earlier work and cache flushes, at the top or
/// bottom of the pipe `(flags, control, address, size)`. The host orders
/// nothing between dispatches by itself: what shaders wrote is waited for
/// here as at the title's barriers (the ray-tracing structure builder has
/// no other wait between its stages).
/// (Arguments may be what earlier shaders wrote from here on:
/// `State::synced`.)
extern "system" fn sync(this: This, flags: u32, control: u32, address: u64, size: u64) {
    #[cfg(windows)]
    {
        with_state(this, |_, state| state.synced());
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            #[cfg(feature = "diagnostics")]
            {
                // The shapes of the title's calls, each once.
                static SEEN: std::sync::Mutex<Vec<(u32, u32, bool)>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                let shape = (flags, control, address == 0);
                if seen.len() < 64 && !seen.contains(&shape) {
                    seen.push(shape);
                    tracing::info!(
                        flags = format_args!("{flags:#x}"),
                        control = format_args!("{control:#x}"),
                        address = format_args!("{address:#x}"),
                        size = format_args!("{size:#x}"),
                        "a pipeline sync"
                    );
                }
                crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
            }
            if crate::host::place::narrow_sync() {
                use std::sync::atomic::Ordering::Relaxed;
                if !sync_flags_need_uav(flags) {
                    crate::host::place::NARROW_STATS[7].fetch_add(1, Relaxed);
                    return;
                }
                crate::host::place::NARROW_STATS[8].fetch_add(1, Relaxed);
            }
            title_wait(this, true);
            if let Some((gfx_dirty, uav_cleared)) = wait_needed_scope(this) {
                if crate::toggled!("VICTORY_NARROW_SYNC_ENHANCED")
                    && let Some(list7) = list.enhanced_list7()
                    && let Some(global) = pipeline_sync_enhanced_barrier(flags, gfx_dirty, uav_cleared, list.is_compute)
                {
                    use windows::Win32::Graphics::Direct3D12::{
                        D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0, D3D12_BARRIER_TYPE_GLOBAL,
                    };
                    let group = [D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_GLOBAL,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pGlobalBarriers: &global,
                        },
                    }];
                    // SAFETY: `list7` is open and `global` lives across the synchronous `Barrier` call.
                    unsafe { list7.Barrier(&group) };
                } else {
                    // SAFETY: the same layout; no resource named.
                    let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                    // SAFETY: an open list.
                    unsafe { crate::barstat::rb(&list.list, &[barrier]) };
                }
            }
        }
    }
    let _ = (this, flags, control, address, size);
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

#[cfg(windows)]
use crate::upload::Upload;

/// The memory of [`allocate_upload`] where no host GPU reads it by address.
#[cfg(not(windows))]
struct Upload(Vec<u8>);

#[cfg(not(windows))]
impl Upload {
    fn new(len: usize) -> Option<Upload> {
        Some(Upload(vec![0; len]))
    }
    fn start(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions there (and wrote through our old
/// `E_NOTIMPL` as a pointer).
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
    at
}

/// `OMSetSampleMaskX(mask)`: which samples of a 2x2 quad's pixels draws
/// may write, 16 bits per pixel.
/// Draws with a pixel shader under a mask that leaves pixels out take a
/// pipeline whose pixel shader discards them (`State::pixel_mask`), by each
/// pixel's sample 0 bit: host targets have one sample. The first mask that
/// leaves samples out is logged.
extern "system" fn sample_mask_x(this: This, mask: u64) {
    #[cfg(windows)]
    with_binding(this, |s| s.set_sample_mask(mask));
    #[cfg(not(windows))]
    let _ = this;
    use std::sync::atomic::{AtomicBool, Ordering};
    static SEEN: AtomicBool = AtomicBool::new(false);
    if mask != u64::MAX && !SEEN.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            mask = format_args!("{mask:#018x}"),
            "a sample mask that leaves samples out: masked draws discard those pixels"
        );
    }
}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline): any arguments,
/// nothing returned.
extern "system" fn ignored_state(_: This) {}

/// The distinct values a state the host does not apply has been set to,
/// the first eight: the same value again costs two loads.
struct Noted {
    last: std::sync::atomic::AtomicU64,
    any: std::sync::atomic::AtomicBool,
    seen: std::sync::Mutex<Vec<u64>>,
}

impl Noted {
    const fn new() -> Noted {
        Noted {
            last: std::sync::atomic::AtomicU64::new(0),
            any: std::sync::atomic::AtomicBool::new(false),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// True the first time `value` is set, for the first eight values.
    fn first(&self, value: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.any.load(Relaxed) && self.last.load(Relaxed) == value {
            return false;
        }
        self.last.store(value, Relaxed);
        self.any.store(true, Relaxed);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= 8 || seen.contains(&value) {
            return false;
        }
        seen.push(value);
        true
    }
}

/// `SetPixelShaderDepthForceZOrderX(ForceOrder)` (0x248, newer lists
/// 0x258). The host has no such switch, so it is not
/// applied; each value the title sets is logged once, to show whether it
/// forces the order at all. Which value a list starts with is not
/// known, so both are logged.
// shortcut: not applied.
extern "system" fn depth_force_z_order_x(_: This, force: i32) {
    static NOTED: Noted = Noted::new();
    if NOTED.first(force as u32 as u64) {
        tracing::warn!(
            force,
            "SetPixelShaderDepthForceZOrderX: a depth order the host does not apply"
        );
    }
}

/// `RSSetShadingRate(baseShadingRate, combiners)` (0x3e0, newer lists
/// 0x3f0): `combiners` is null or two
/// `D3D12_SHADING_RATE_COMBINER`s. Not applied; each distinct setting
/// other than 1x1 with pass-through combiners (`D3D12_SHADING_RATE_1X1`,
/// `D3D12_SHADING_RATE_COMBINER_PASSTHROUGH`, both 0), D3D12's reset
/// state, is logged once (the first eight), to show whether the title
/// shades coarsely at all.
// shortcut: not applied; every pixel is shaded at full rate.
extern "system" fn shading_rate(_: This, rate: u32, combiners: *const [u32; 2]) {
    static NOTED: Noted = Noted::new();
    // SAFETY: the title passes null or two combiners.
    let [first, second] = unsafe { combiners.as_ref() }.copied().unwrap_or([0, 0]);
    let setting =
        u64::from(rate) | u64::from(first & 0xffff) << 16 | u64::from(second & 0xffff) << 32;
    if setting != 0 && NOTED.first(setting) {
        tracing::warn!(
            rate = format_args!("{rate:#x}"),
            combiners = ?[first, second],
            "RSSetShadingRate: a shading rate the host does not apply"
        );
    }
}

/// The title's draw state (decision 0007, step 3), kept for its draws or
/// set on the host list at once. Without a host GPU these do nothing.
#[cfg(windows)]
mod state {
    use super::{This, with_binding, with_set_state, with_state};
    use crate::draw::{IndexView, VertexView};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    /// `count` items at `items`, or none.
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: the title passes `count` items.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }

    pub(super) extern "system" fn topology(this: This, topology: u32) {
        with_set_state(this, |list, s| s.set_topology(list, topology));
    }
    pub(super) extern "system" fn viewports(
        this: This,
        count: u32,
        viewports: *const D3D12_VIEWPORT,
    ) {
        // (Through the draw state, which keeps them for the host list
        // that continues this one after a cut: `State::replay`.)
        with_set_state(this, |list, s| s.set_viewports(list, items(viewports, count)));
    }
    pub(super) extern "system" fn scissors(this: This, count: u32, rects: *const RECT) {
        with_set_state(this, |list, s| s.set_scissors(list, items(rects, count)));
    }
    pub(super) extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
        with_set_state(this, |list, s| {
            // SAFETY: the title passes four floats or null.
            s.set_blend_factor(list, unsafe { factor.as_ref() })
        });
    }
    pub(super) extern "system" fn stencil_ref(this: This, reference: u32) {
        with_set_state(this, |list, s| s.set_stencil_ref(list, reference));
    }
    pub(super) extern "system" fn depth_bounds(this: This, min: f32, max: f32) {
        with_set_state(this, |list, s| s.set_depth_bounds(list, min, max));
    }
    pub(super) extern "system" fn heaps(this: This, count: u32, heaps: *const This) {
        with_binding(this, |s| s.set_heaps(items(heaps, count)));
    }
    pub(super) extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
        with_binding(this, |s| s.set_table(true, slot, handle));
    }
    pub(super) extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
        with_binding(this, |s| s.set_table(false, slot, handle));
    }
    pub(super) extern "system" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
        with_binding(this, |s| s.set_constants(true, slot, &[value], offset));
    }
    pub(super) extern "system" fn graphics_constant(
        this: This,
        slot: u32,
        value: u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(false, slot, &[value], offset));
    }
    pub(super) extern "system" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(true, slot, items(values, count), offset));
    }
    pub(super) extern "system" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(false, slot, items(values, count), offset));
    }
    /// Root constant buffer, shader resource and unordered access views.
    pub(super) extern "system" fn compute_view(this: This, slot: u32, address: u64) {
        with_binding(this, |s| s.set_view(true, slot, address));
    }
    pub(super) extern "system" fn graphics_view(this: This, slot: u32, address: u64) {
        with_binding(this, |s| s.set_view(false, slot, address));
    }
    pub(super) extern "system" fn index_buffer(this: This, view: *const IndexView) {
        // SAFETY: the title passes a view or null.
        with_binding(this, |s| s.set_index_buffer(unsafe { view.as_ref() }));
    }
    pub(super) extern "system" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        with_binding(this, |s| {
            if views.is_null() {
                s.clear_vertex_buffers(start, count);
            } else {
                s.set_vertex_buffers(start, items(views, count));
            }
        });
    }
    /// `(count, handles, one range, depth)`: with one range, the handles
    /// follow the first at the render target view size (128 bytes).
    pub(super) extern "system" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: i32,
        depth: *const u64,
    ) {
        let mut range_buf = [0u64; 8];
        let handles_vec: Vec<u64>;
        let handles: &[u64] = if one_range != 0 && !handles.is_null() {
            // SAFETY: the title passes the first handle.
            let first = unsafe { *handles };
            let n = count as usize;
            if n <= range_buf.len() {
                for (i, slot) in range_buf[..n].iter_mut().enumerate() {
                    *slot = first + 128 * i as u64;
                }
                &range_buf[..n]
            } else {
                handles_vec = (0..u64::from(count)).map(|i| first + 128 * i).collect();
                &handles_vec
            }
        } else {
            items(handles, count)
        };
        // SAFETY: the title passes a handle or null.
        let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
        with_set_state(this, |list, s| s.set_targets(list, handles, depth));
    }
    pub(super) extern "system" fn draw(
        this: This,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw(list, vertices, instances, first, first_instance)
        });
    }
    pub(super) extern "system" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        super::count_dispatch();
        with_state(this, |list, s| s.dispatch(list, x, y, z, 0));
    }
    /// `DispatchMesh(x, y, z)` (the PC method of List6).
    pub(super) extern "system" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        super::count_draw();
        with_state(this, |list, s| s.dispatch_mesh(list, [x, y, z]));
    }
    /// `DispatchMeshX(x, flags, indirect arguments, payload)`.
    /// shortcut: dispatches whose group count is in GPU memory (indirect)
    /// are dropped; make them ExecuteIndirect when the title uses them.
    pub(super) extern "system" fn dispatch_mesh_x(
        this: This,
        x: u32,
        _flags: u64,
        indirect: u64,
        _payload: u64,
    ) {
        super::count_draw();
        if indirect != 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("indirect mesh dispatches dropped"));
            return;
        }
        with_state(this, |list, s| s.dispatch_mesh(list, [x, 1, 1]));
    }
    pub(super) extern "system" fn draw_indexed(
        this: This,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw_indexed(list, indices, instances, first, base, first_instance)
        });
    }
}

/// Without a host GPU every draw state call is ignored.
#[cfg(not(windows))]
mod state {
    pub(super) use super::dispatch;
    pub(super) use super::draw;
    pub(super) use super::draw as draw_indexed;
    pub(super) use super::draw as dispatch_mesh;
    pub(super) use super::draw as dispatch_mesh_x;
    pub(super) use super::ignored_state as blend_factor;
    pub(super) use super::ignored_state as compute_constant;
    pub(super) use super::ignored_state as compute_constants;
    pub(super) use super::ignored_state as compute_table;
    pub(super) use super::ignored_state as compute_view;
    pub(super) use super::ignored_state as graphics_constant;
    pub(super) use super::ignored_state as graphics_constants;
    pub(super) use super::ignored_state as graphics_table;
    pub(super) use super::ignored_state as graphics_view;
    pub(super) use super::ignored_state as heaps;
    pub(super) use super::ignored_state as index_buffer;
    pub(super) use super::ignored_state as scissors;
    pub(super) use super::ignored_state as stencil_ref;
    pub(super) use super::ignored_state as depth_bounds;
    pub(super) use super::ignored_state as targets;
    pub(super) use super::ignored_state as topology;
    pub(super) use super::ignored_state as vertex_buffers;
    pub(super) use super::ignored_state as viewports;
}

fn count_draw() {
    DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Draws of the kinds the host does not run yet (indirect, mesh), and
/// dispatches, counted per frame for the log.
/// shortcut: dropped until their shaders translate (decision 0007).
#[cfg(not(windows))]
extern "system" fn draw(_: This) {
    count_draw();
}

/// The byte range read by the supported single-argument host signatures.
/// Padded records are allowed, but each record must contain its argument.
fn indirect_record_bytes(args: &[[u32; 4]], stride: u32, max: u32) -> Option<u64> {
    let [[kind, ..]] = args else {
        return None;
    };
    let minimum = match *kind {
        0 => 16, // draw
        1 => 20, // indexed draw
        2 | 10 | 105 => 12, // dispatch, mesh, single-pass dispatch
        _ => return None,
    };
    (max != 0 && stride >= minimum && stride.is_multiple_of(4))
        .then(|| u64::from(stride) * u64::from(max))
}

/// Validate against the resource named by the call, not just a shadow
/// window which may also cover neighboring or overlapping allocations.
fn indirect_buffer_address(base: u64, width: u64, offset: u64, bytes: u64) -> Option<u64> {
    if bytes == 0 || !offset.is_multiple_of(4) || offset.checked_add(bytes)? > width {
        return None;
    }
    let address = base.checked_add(offset)?;
    address.checked_add(bytes)?;
    Some(address)
}

/// `ExecuteIndirect(signature, max count, arguments, offset, count buffer,
/// offset)`. The title's signatures (title+0x2479466, 2026-11-24)
/// hold one argument each: draw (stride 16), indexed draw (20), dispatch
/// (12), mesh dispatch (12), and the console's single-pass dispatch, type
/// 105 (stride 12: the three group counts; its flags live in the
/// signature, the title passes none), run as a plain dispatch. They run
/// through the host's indirect execution (`State::execute_indirect`).
/// shortcut: signatures that change root arguments are dropped (logged
/// once per signature).
extern "system" fn execute_indirect(
    this: This,
    signature: This,
    max: u32,
    arguments: This,
    offset: u64,
    count: This,
    count_offset: u64,
) {
    count_draw();
    if max == 0 {
        return;
    }
    let Some((stride, args)) = crate::signature::layout(signature) else {
        return;
    };
    let address = indirect_record_bytes(args, stride, max).and_then(|bytes| {
        crate::resource::buffer_bytes(arguments)
            .and_then(|(p, width)| indirect_buffer_address(p as u64, width, offset, bytes))
    });
    let counter = crate::resource::buffer_bytes(count)
        .and_then(|(p, width)| indirect_buffer_address(p as u64, width, count_offset, 4));
    let mut ran = false;
    #[cfg(windows)]
    if let ([[kind, ..]], Some(address)) = (args, address)
        && (count.is_null() || counter.is_some())
    {
        const DISPATCH: u32 = 2;
        const DISPATCH_SINGLE: u32 = 105;
        let kind = if *kind == DISPATCH_SINGLE { DISPATCH } else { *kind };
        flush_pending_narrow(this);
        with_state_on(host_list_held(this), this, "execute_indirect", |list, s| {
            list.flush_pending_barriers();
            ran = s.execute_indirect(list, (kind, stride, max), address, counter);
        });
    } else {
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::pipeline::note_why(format!(
            "indirect signature {args:?}: argument range valid {}, count range valid {}",
            address.is_some(),
            count.is_null() || counter.is_some()
        ));
    }
    if ran {
        return;
    }
    INDIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(signature as usize)) {
        seen.push(signature as usize);
        tracing::info!(
            stride,
            ?args,
            max,
            address = ?address.map(|a| format!("{a:#x}")),
            counted = !count.is_null(),
            "indirect execution dropped (first time for this signature)"
        );
    }
}

/// Indirect executions dropped since the last call.
pub(crate) fn take_indirect() -> u64 {
    INDIRECT.swap(0, std::sync::atomic::Ordering::Relaxed)
}
static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn count_dispatch() {
    DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
#[cfg(not(windows))]
extern "system" fn dispatch(_: This) {
    count_dispatch();
}
static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws (any kind, mesh and indirect included) and compute dispatches
/// recorded since the last call.
pub(crate) fn take_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}

/// A GPU wait for a memory value: the list's commands after it run when
/// the 32 or 64 bits at `address` compare as asked with `reference`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueWait {
    address: u64,
    comparison: u32,
    reference: u64,
    wide: bool,
}

impl ValueWait {
    /// Whether the memory holds what is waited for now.
    /// shortcut: the comparison codes are taken to be the comparison
    /// functions' (1 never .. 8 always, value against reference); one not
    /// known counts as met, and so does memory that is not mapped.
    ///
    /// The value is read through the kernel, which reports memory that is
    /// not there instead of faulting (as the copies of title memory are
    /// read, `crate::host::copy_mapped`). Asking Windows first whether the
    /// memory is committed (`VirtualQuery`) walks the page tables to the
    /// end of the region: the title keeps these values in a 1.1 GB
    /// allocation (0xd00000000), where one question took about 8 ms, and a
    /// queue asks at every submission and every signal, for each queue that
    /// stands at a wait (the title has five queues). That was
    /// 1.0-2.2 s of every cutscene frame on the thread that submits (runs
    /// 36-49: "between its submissions ... kernel"; 47 of 110 looks at
    /// that thread in run 49 found it in this question).
    /// `VICTORY_WAIT_ASK=1` asks first, as before.
    pub(crate) fn met(&self) -> bool {
        #[cfg(all(windows, feature = "diagnostics"))]
        let started = std::time::Instant::now();
        let met = self.holds();
        #[cfg(all(windows, feature = "diagnostics"))]
        {
            use crate::copystat::{C, add};
            add(C::WaitChecks, 1);
            add(C::WaitCheckNs, started.elapsed().as_nanos() as u64);
        }
        met
    }

    fn holds(&self) -> bool {
        let bytes = if self.wide { 8 } else { 4 };
        if self.address == 0 {
            return true;
        }
        // The low `bytes` bytes; the rest stays zero.
        let mut raw = [0u8; 8];
        if !crate::host::read_into(self.address as *const u8, &mut raw[..bytes]) {
            return true;
        }
        self.holds_for(u64::from_le_bytes(raw))
    }

    /// Where the value waited for is: address and bytes.
    #[cfg(windows)]
    pub(crate) fn place(&self) -> (usize, usize) {
        (self.address as usize, if self.wide { 8 } else { 4 })
    }

    /// Whether the wait is met with `value` at its address (its low half
    /// for a 32-bit wait).
    pub(crate) fn holds_for(&self, value: u64) -> bool {
        let (value, reference) = if self.wide {
            (value, self.reference)
        } else {
            (value & 0xFFFF_FFFF, self.reference & 0xFFFF_FFFF)
        };
        match self.comparison {
            1 => false,
            2 => value < reference,
            3 => value == reference,
            4 => value <= reference,
            5 => value > reference,
            6 => value != reference,
            7 => value >= reference,
            _ => true,
        }
    }

    #[cfg(all(test, windows))]
    pub(crate) fn for_test(address: u64, comparison: u32, reference: u64, wide: bool) -> Self {
        Self { address, comparison, reference, wide }
    }
}

/// The waits lists recorded since their last reset, by list.
fn wait_for(this: This, address: u64, comparison: u32, reference: u64, wide: bool) {
    let wait = ValueWait {
        address,
        comparison,
        reference,
        wide,
    };
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        tracing::info!(
            address = format_args!("{address:#x}"),
            comparison,
            reference,
            wide,
            met = wait.met(),
            "a list waits for a memory value"
        );
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!(
                "WAIT VALUE at {address:#x} comparison {comparison} reference {reference:#x} wide {wide} met {}",
                wait.met()
            )
        });
    }
    // The list is cut here, and the wait stands before what follows.
    #[cfg(windows)]
    cut(this, wait);
    #[cfg(not(windows))]
    let _ = (this, wait);
}
extern "system" fn wait_value(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, false);
}
extern "system" fn wait_value64(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, true);
}

/// One of the title's barrier groups, laid out as the PC's
/// `D3D12_BARRIER_GROUP`: the kind of its barriers (0 global, 1 texture,
/// 2 buffer), how many, and where they are.
#[repr(C)]
struct Group {
    kind: u32,
    count: u32,
    barriers: *const u8,
}

/// What the barriers of a call say of unordered access (what shaders write).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GroupWrites {
    /// A barrier ends an unordered access: what shaders wrote is used next.
    /// Also what is not understood (a kind unknown, no groups given).
    Ended,
    /// Unordered access only begins.
    Begun,
    /// Other accesses and layouts alone.
    Other,
}

/// Each barrier of the groups as `(kind, [sync before, sync after, access
/// before, access after])`: barriers of all kinds begin with those four
/// (16, 64 and 40 bytes a global, texture and buffer barrier). `false` if
/// a group is not one of those kinds, and nothing more is read.
///
/// # Safety
/// `groups` holds `count` groups of the title, live for the call.
unsafe fn group_barriers(groups: *const u8, count: u32, mut each: impl FnMut(u32, [u32; 4])) -> bool {
    const SIZES: [usize; 3] = [16, 64, 40];
    if groups.is_null() {
        return false;
    }
    // SAFETY: the caller's.
    let groups = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    for g in groups {
        let Some(&size) = SIZES.get(g.kind as usize) else { return false };
        if g.count > 0 && g.barriers.is_null() {
            return false;
        }
        for i in 0..g.count as usize {
            // SAFETY: `count` barriers of that size, each beginning with four 32-bit values.
            each(g.kind, unsafe { g.barriers.add(i * size).cast::<[u32; 4]>().read_unaligned() });
        }
    }
    true
}

/// What the groups say of unordered access ([`GroupWrites`]).
///
/// # Safety
/// As [`group_barriers`].
unsafe fn group_writes(groups: *const u8, count: u32) -> GroupWrites {
    const UNORDERED: u32 = 0x10;
    let mut found = GroupWrites::Other;
    // SAFETY: the caller's.
    let known = unsafe {
        group_barriers(groups, count, |_, [_, _, before, after]| {
            if before & UNORDERED != 0 {
                found = GroupWrites::Ended;
            } else if after & UNORDERED != 0 && found == GroupWrites::Other {
                found = GroupWrites::Begun;
            }
        })
    };
    if known { found } else { GroupWrites::Ended }
}

/// Which of the title's barrier groups record a wait for every earlier
/// shader write (`VICTORY_GROUP_WAITS`): `all` of them (unset: as it was),
/// `named` (the groups that name unordered access, before or after), or
/// `ended` (only the groups that end one). With `VICTORY_AB` naming the
/// switch (diagnostics builds): `all` in its phases on, `ended` in the others.
#[cfg(windows)]
fn group_waits(writes: GroupWrites) -> bool {
    #[cfg(feature = "diagnostics")]
    {
        static BIT: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
        if let Some(bit) = *BIT.get_or_init(|| crate::ab::bit("VICTORY_GROUP_WAITS")) {
            return crate::ab::on(bit) || writes == GroupWrites::Ended;
        }
    }
    match group_waits_set() {
        0 => true,
        1 => writes != GroupWrites::Other,
        _ => writes == GroupWrites::Ended,
    }
}

/// `VICTORY_GROUP_WAITS`: 0 unset (`all`), 1 `named`, 2 `ended`.
#[cfg(windows)]
fn group_waits_set() -> u8 {
    static SET: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *SET.get_or_init(|| match std::env::var("VICTORY_GROUP_WAITS").as_deref() {
        Ok("named") => 1,
        Ok("ended") => 2,
        _ => 0,
    })
}

/// Standard D3D12 Enhanced Barriers group descriptor as passed by the title.
#[repr(C)]
#[derive(Clone, Copy)]
struct TitleBarrierGroup {
    kind: u32,
    num: u32,
    ptr: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleGlobalBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleBufferBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    resource: This,
    offset: u64,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleTextureBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    layout_before: u32,
    layout_after: u32,
    resource: This,
    subresources: [u32; 6],
    flags: u32,
}

#[cfg(windows)]
const _: () = {
    use windows::Win32::Graphics::Direct3D12::*;
    assert!(size_of::<TitleBarrierGroup>() == size_of::<D3D12_BARRIER_GROUP>());
    assert!(size_of::<TitleGlobalBarrier>() == size_of::<D3D12_GLOBAL_BARRIER>());
    assert!(size_of::<TitleBufferBarrier>() == size_of::<D3D12_BUFFER_BARRIER>());
    assert!(size_of::<TitleTextureBarrier>() == size_of::<D3D12_TEXTURE_BARRIER>());
};

/// Compact narrowed barrier record carried across the thin recording tape.
/// `kind`: 0 = global, 1 = texture UAV, 2 = buffer, 3 = per-texture transition.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CompactBarrier {
    kind: u32,
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    _pad: u32,
    resource: This,
}

pub(crate) enum PackedGroups {
    Skip,
    Global,
    Narrow(Vec<CompactBarrier>),
}

/// Whether a legacy buffer state transition involves a write state or `COMMON`
/// and therefore needs an ordering barrier on the host.
fn buffer_transition_needs_uav(before: u32, after: u32) -> bool {
    // COMMON (0), UNORDERED_ACCESS (0x8), STREAM_OUT (0x100), COPY_DEST (0x400).
    const WRITE_STATES: u32 = 0x8 | 0x100 | 0x400;
    before == 0 || after == 0 || ((before | after) & WRITE_STATES) != 0
}

/// Maps a single legacy `D3D12_RESOURCE_STATES` value on a buffer to its exact
/// Enhanced Barrier `(sync, access)` pair per the D3D12 Enhanced Barriers spec.
/// Never returns `D3D12_BARRIER_SYNC_ALL` (shadow buffers are never RTV/DSV).
fn legacy_buffer_state_to_sync_access(state: u32) -> (u32, u32) {
    const SYNC_DRAW: u32 = 0x2;
    const SYNC_INDEX: u32 = 0x4;
    const SYNC_PS: u32 = 0x10;
    const SYNC_COPY: u32 = 0x200;
    const SYNC_INDIRECT: u32 = 0x800;
    const SYNC_ALL_SHADING: u32 = 0x1000;
    const SYNC_NON_PIXEL: u32 = 0x2000;
    const SYNC_EMIT_AS: u32 = 0x4000;
    const SYNC_CLEAR_UAV: u32 = 0x8000;
    const SYNC_BUILD_AS: u32 = 0x80_0000;
    // Matches `host::place::BUF_SYNC_ALL`: excludes `CLEAR_UAV`/`COPY_AS`
    // which D3D12 forbids pairing with `D3D12_BARRIER_ACCESS_COMMON`.
    const BUF_SYNC_ALL: u32 = SYNC_ALL_SHADING
        | SYNC_COPY
        | SYNC_INDIRECT
        | SYNC_INDEX
        | SYNC_BUILD_AS
        | SYNC_EMIT_AS;
    const READ_MASK: u32 = 0x1 | 0x2 | 0x40 | 0x80 | 0x200 | 0x800;
    match state {
        0 => (BUF_SYNC_ALL, 0),
        0x8 => (SYNC_ALL_SHADING | SYNC_CLEAR_UAV, 0x10), // UNORDERED_ACCESS
        0x100 => (SYNC_DRAW, 0x100),                      // STREAM_OUT
        0x400 => (SYNC_COPY, 0x400),                      // COPY_DEST
        0x400000 => (SYNC_ALL_SHADING | SYNC_BUILD_AS | SYNC_EMIT_AS, 0), // RT_AS
        bits if (bits & !READ_MASK) == 0 => {
            let mut sync = 0u32;
            let mut acc = 0u32;
            if bits & 0x1 != 0 {
                sync |= SYNC_ALL_SHADING;
                acc |= 0x1 | 0x2; // VERTEX_BUFFER | CONSTANT_BUFFER
            }
            if bits & 0x2 != 0 {
                sync |= SYNC_INDEX;
                acc |= 0x4; // INDEX_BUFFER
            }
            if bits & 0x40 != 0 {
                sync |= SYNC_NON_PIXEL | SYNC_BUILD_AS;
                acc |= 0x80; // SHADER_RESOURCE
            }
            if bits & 0x80 != 0 {
                sync |= SYNC_PS;
                acc |= 0x80; // SHADER_RESOURCE
            }
            if bits & 0x200 != 0 {
                sync |= SYNC_INDIRECT;
                acc |= 0x200; // INDIRECT_ARGUMENT
            }
            if bits & 0x800 != 0 {
                sync |= SYNC_COPY;
                acc |= 0x800; // COPY_SOURCE
            }
            (sync, acc)
        }
        _ => (BUF_SYNC_ALL, 0),
    }
}

/// Maps a legacy buffer barrier (`kind == 0` transition or `kind == 2` UAV)
/// into narrowed Enhanced Barrier `(sync_before, sync_after, access_before, access_after)`.
fn legacy_buffer_barrier_sync_access(kind: u32, before_state: u32, after_state: u32) -> (u32, u32, u32, u32) {
    const SYNC_ALL_SHADING: u32 = 0x1000;
    const SYNC_CLEAR_UAV: u32 = 0x8000;
    if kind == 2 {
        return (SYNC_ALL_SHADING | SYNC_CLEAR_UAV, SYNC_ALL_SHADING | SYNC_CLEAR_UAV, 0x10, 0x10);
    }
    let (sb, ab) = legacy_buffer_state_to_sync_access(before_state);
    let (sa, aa) = legacy_buffer_state_to_sync_access(after_state);
    (sb, sa, ab, aa)
}

/// Whether console pipeline-sync flush flags include color/depth block flushes,
/// shader execution waits, full-GPU idle, or shader cache writeback/invalidation
/// that require a host barrier. Pure front-end/PFP/KCache flushes do not.
fn sync_flags_need_uav(flags: u32) -> bool {
    // Color/depth block & metadata flushes (0x3F), shader partial flushes
    // (CS/VS/PS), full idle, and L1/L2 texture/shader cache writeback/invalidate bits.
    const SYNC_MASK: u32 = 0x0000_003F
        | 0x0002_0000
        | 0x0010_0000
        | 0x0100_0000
        | 0x0020_0000
        | 0x0000_0800
        | 0x0000_1000
        | 0x0000_2000
        | 0x0004_0000
        | 0x0040_0000
        | 0x0080_0000;
    flags == 0 || (flags & SYNC_MASK) != 0
}

/// Sync flags that D3D12 Enhanced Barriers forbid pairing with
/// `D3D12_BARRIER_ACCESS_COMMON (0)`:
/// - `D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW (0x8000)` causes
///   `ID3D12GraphicsCommandList::Close()` to return `E_INVALIDARG (0x80070057)`
///   even in retail `D3D12Core.dll` without the Debug Layer (both solo and
///   combined with other sync bits, on both buffer and global barriers).
/// - `D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE (0x100_0000)`
///   is similarly rejected when paired with `ACCESS_COMMON`.
///
/// Upgrading to `D3D12_BARRIER_SYNC_ALL (0x1)` preserves full synchronization
/// for those stages while remaining legal with `ACCESS_COMMON`.
const SYNC_FORBID_COMMON: u32 = 0x8000 | 0x100_0000;

/// Masks a title `D3D12_BARRIER_SYNC` bitfield to valid non-split PC sync bits,
/// falling back to `SYNC_ALL (1)` if unknown bits remain, `SYNC_ALL` is set, or
/// the result is empty.
fn safe_sync(bits: u32) -> u32 {
    const KNOWN: u32 = 0x0180_FFFF;
    let masked = bits & KNOWN;
    if masked == 0 || (masked & 1) != 0 || (bits & !KNOWN & !0x8000_0000) != 0 {
        1
    } else {
        masked
    }
}

/// Ensures `sync` is legal when paired with `access`:
/// - `SYNC_ALL (1)` must not be combined with other bits.
/// - `CLEAR_UNORDERED_ACCESS_VIEW (0x8000)` is rejected by retail `D3D12Core.dll`
///   (`Close() -> E_INVALIDARG 0x80070057`) when paired with either
///   `ACCESS_COMMON (0)` or `ACCESS_NO_ACCESS (0x8000_0000)`.
/// - `COPY_RAYTRACING_ACCELERATION_STRUCTURE (0x100_0000)` is similarly promoted
///   when paired with `ACCESS_COMMON (0)`.
///
/// Promoting to `D3D12_BARRIER_SYNC_ALL (1)` preserves full synchronization
/// while remaining unconditionally valid with both `COMMON` and `NO_ACCESS`.
fn sanitize_sync_for_access(sync: u32, access: u32) -> u32 {
    const NO_ACCESS: u32 = 0x8000_0000;
    if (sync & 1) != 0 {
        return 1;
    }
    if (access == 0 || access == NO_ACCESS) && (sync & SYNC_FORBID_COMMON) != 0 {
        return 1;
    }
    sync
}

/// Clamps Enhanced Barrier `(sync_before, sync_after, access_before, access_after)`
/// to bits legal on a `D3D12_COMMAND_LIST_TYPE_COMPUTE` command list.
///
/// Direct-only sync bits (`DRAW`, `INDEX_INPUT`, `VERTEX_SHADING`,
/// `PIXEL_SHADING`, `DEPTH_STENCIL`, `RENDER_TARGET`, `RESOLVE`) and Direct-only
/// access bits (`VERTEX_BUFFER`, `INDEX_BUFFER`, `RENDER_TARGET`, `DEPTH_STENCIL_*`,
/// `STREAM_OUTPUT`, `RESOLVE_*`, `SHADING_RATE_SOURCE`) are rejected by D3D12 on
/// Compute command lists (`E_INVALIDARG`). `ALL_SHADING`/`NON_PIXEL_SHADING` map
/// to `COMPUTE_SHADING` (`0x80`).
#[cfg(windows)]
fn clamp_compute_sync_access(sb: u32, sa: u32, ab: u32, aa: u32) -> (u32, u32, u32, u32) {
    const SYNC_ALL: u32 = 0x1;
    const SYNC_CS: u32 = 0x80;
    const SYNC_ALL_OR_NON_PIXEL: u32 = 0x1000 | 0x2000;
    const COMPUTE_SYNC: u32 =
        0x1 | 0x80 | 0x100 | 0x200 | 0x800 | 0x4000 | 0x8000 | 0x80_0000 | 0x100_0000;
    const COMPUTE_ACCESS: u32 =
        0x2 | 0x10 | 0x80 | 0x200 | 0x400 | 0x800 | 0x4000 | 0x8000 | 0x8000_0000;
    const NO_ACCESS: u32 = 0x8000_0000;

    let clamp_sync = |s: u32| -> u32 {
        if s == 0 {
            return 0;
        }
        if (s & SYNC_ALL) != 0 {
            return SYNC_ALL;
        }
        let mut out = s & COMPUTE_SYNC;
        if (s & SYNC_ALL_OR_NON_PIXEL) != 0 {
            out |= SYNC_CS;
        }
        if out == 0 {
            SYNC_ALL
        } else {
            out
        }
    };
    let clamp_access = |a: u32, s: u32| -> u32 {
        if s == 0 {
            return NO_ACCESS;
        }
        if a == 0 {
            return 0;
        }
        if a == NO_ACCESS {
            return NO_ACCESS;
        }
        let out = a & COMPUTE_ACCESS;
        if out == 0 || !access_compatible_with_sync(out, s) {
            0
        } else {
            out
        }
    };

    let sb1 = clamp_sync(sb);
    let mut sa1 = clamp_sync(sa);
    let ab1 = clamp_access(ab, sb1);
    let mut aa1 = clamp_access(aa, sa1);
    // D3D12 forbids `AccessBefore == COMMON (0)` paired with `AccessAfter == NO_ACCESS`
    // (on global barriers and widened release fallbacks): promote `after` to `(SYNC_ALL, COMMON)`.
    if ab1 == 0 && aa1 == NO_ACCESS {
        sa1 = SYNC_ALL;
        aa1 = 0;
    }
    let sb2 = sanitize_sync_for_access(sb1, ab1);
    let sa2 = sanitize_sync_for_access(sa1, aa1);
    (sb2, sa2, ab1, aa1)
}

/// Sanitizes a full Enhanced Barrier `(sync_before, sync_after, access_before, access_after)`
/// tuple so every emitted `D3D12_BUFFER_BARRIER` and `D3D12_GLOBAL_BARRIER` is
/// unconditionally accepted by both retail `D3D12Core.dll` and the Debug Layer.
fn sanitize_barrier_sync_access(
    raw_sb: u32,
    raw_sa: u32,
    raw_ab: u32,
    raw_aa: u32,
    is_buffer: bool,
) -> (u32, u32, u32, u32) {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Texture-only sync stages (`DEPTH_STENCIL`, `RENDER_TARGET`, `RESOLVE`)
    // are illegal on `D3D12_BUFFER_BARRIER` even with `COMMON`/`NO_ACCESS`.
    const TEX_ONLY_SYNC: u32 = 0x20 | 0x40 | 0x400;
    let strip_buf_sync = |s: u32| -> u32 {
        if !is_buffer || s == 0 || (s & 1) != 0 {
            return s;
        }
        let out = s & !TEX_ONLY_SYNC;
        if out == 0 { 1 } else { out }
    };
    // Preserve D3D12 Enhanced Barrier release flushes (`SyncBefore != NONE,
    // SyncAfter == NONE, AccessAfter == NO_ACCESS`), which flush writes at a
    // command-list/queue boundary without stalling subsequent work on this list.
    // D3D12 requires `AccessAfter == COMMON` whenever `AccessBefore == COMMON` on
    // global barriers (and `SyncAfter != NONE` when `AccessAfter == COMMON`), so
    // any release whose `AccessBefore` degrades to `COMMON (0)` promotes `after`
    // to `(SYNC_ALL, COMMON)`.
    if raw_sb != 0 && raw_sa == 0 && raw_aa == NO_ACCESS {
        let sb0 = strip_buf_sync(safe_sync(raw_sb));
        let ab = if raw_ab == NO_ACCESS {
            0
        } else {
            safe_access(raw_ab, sb0, is_buffer)
        };
        let sb = sanitize_sync_for_access(sb0, ab);
        if ab == 0 {
            return (sb, 1, 0, 0);
        }
        return (sb, 0, ab, NO_ACCESS);
    }
    let sb0 = strip_buf_sync(safe_sync(raw_sb));
    let sa0 = strip_buf_sync(safe_sync(raw_sa));
    let (ab, aa) = safe_access_pair(raw_ab, raw_aa, sb0, sa0, is_buffer);
    let sb = sanitize_sync_for_access(sb0, ab);
    let sa = sanitize_sync_for_access(sa0, aa);
    (sb, sa, ab, aa)
}

/// Merges two `D3D12_BUFFER_BARRIER` tuples for the same `ID3D12Resource` in
/// the same `D3D12_BARRIER_GROUP`, widening to `(merged_sb, merged_sa, COMMON, COMMON)`
/// whenever exact access merging would combine incompatible write bits — ensuring
/// no duplicate `pResource` ever appears in one `D3D12_BARRIER_GROUP`.
#[cfg(windows)]
fn merge_or_widen_buffer_barrier_bits(
    a: (u32, u32, u32, u32),
    b: (u32, u32, u32, u32),
    is_compute: bool,
) -> (u32, u32, u32, u32) {
    if let Some(merged) = try_merge_buffer_barrier_bits(a, b) {
        return merged;
    }
    let merge_sync = |x: u32, y: u32| -> u32 {
        let u = x | y;
        if u == 0 || (u & 1) != 0 { 1 } else { u }
    };
    let sb = sanitize_sync_for_access(merge_sync(a.0, b.0), 0);
    // Widened `AccessBefore = COMMON (0)` must pair with `AccessAfter = COMMON (0)`
    // and non-NONE `SyncAfter` (`SYNC_ALL (1)` when both inputs were `SYNC_NONE`).
    let sa = sanitize_sync_for_access(merge_sync(a.1, b.1), 0);
    if is_compute {
        clamp_compute_sync_access(sb, sa, 0, 0)
    } else {
        (sb, sa, 0, 0)
    }
}

/// Returns the `D3D12_BARRIER_ACCESS` bits valid with a single `D3D12_BARRIER_SYNC`
/// bit per the Direct3D 12 Enhanced Barriers specification (used for the reverse
/// compatibility check: every set bit in `sync` must have at least one matching
/// bit in `access` or `D3D12Core.dll` rejects the command list with `E_INVALIDARG`).
fn sync_bit_allowed_access(sync_bit: u32) -> u32 {
    match sync_bit {
        0x2 => 0x1_01FF,        // DRAW: VB|CB|IB|RTV|UAV|DSV_W|DSV_R|SRV|SO|SHADING_RATE
        0x4 => 0x4,             // INDEX_INPUT: IB
        0x8 => 0x193,           // VERTEX_SHADING: VB|CB|UAV|SRV|SO
        0x10 => 0x1_0092,       // PIXEL_SHADING: CB|UAV|SRV|SHADING_RATE
        0x20 => 0x60,           // DEPTH_STENCIL: DSV_W|DSV_R
        0x40 => 0x8,            // RENDER_TARGET: RTV
        0x80 => 0x4092,         // COMPUTE_SHADING: CB|UAV|SRV|RT_AS_READ
        0x100 => 0x4092,        // RAYTRACING: CB|UAV|SRV|RT_AS_READ
        0x200 => 0xC00,         // COPY: COPY_DEST|COPY_SOURCE
        0x400 => 0x3000,        // RESOLVE: RESOLVE_DEST|RESOLVE_SOURCE
        0x800 => 0x200,         // EXECUTE_INDIRECT: INDIRECT_ARGUMENT
        0x1000 => 0x1_4193,     // ALL_SHADING: VB|CB|UAV|SRV|SO|RT_AS_READ|SHADING_RATE
        0x2000 => 0x4193,       // NON_PIXEL_SHADING: VB|CB|UAV|SRV|SO|RT_AS_READ
        0x4000 => 0x4010,       // EMIT_AS_POSTBUILD: UAV|RT_AS_READ
        0x8000 => 0x10,         // CLEAR_UNORDERED_ACCESS_VIEW: UAV only
        0x80_0000 => 0xC090,    // BUILD_AS: SRV|UAV|RT_AS_READ|RT_AS_WRITE
        0x100_0000 => 0xC000,   // COPY_AS: RT_AS_READ|RT_AS_WRITE
        _ => 0,
    }
}

/// Checks bidirectionally whether every set bit in `access` is compatible with
/// `sync` AND every set bit in `sync` is compatible with `access` per the
/// Direct3D 12 Enhanced Barriers specification.
fn access_compatible_with_sync(access: u32, sync: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    const SYNC_ALL: u32 = 0x1;
    const SYNC_DRAW: u32 = 0x2;
    const SYNC_INDEX: u32 = 0x4;
    const SYNC_VS: u32 = 0x8;
    const SYNC_PS: u32 = 0x10;
    const SYNC_DS: u32 = 0x20;
    const SYNC_RT: u32 = 0x40;
    const SYNC_CS: u32 = 0x80;
    const SYNC_RT_TRACE: u32 = 0x100;
    const SYNC_COPY: u32 = 0x200;
    const SYNC_RESOLVE: u32 = 0x400;
    const SYNC_INDIRECT: u32 = 0x800;
    const SYNC_ALL_SHADING: u32 = 0x1000;
    const SYNC_NON_PIXEL: u32 = 0x2000;
    const SYNC_EMIT_AS: u32 = 0x4000;
    const SYNC_CLEAR_UAV: u32 = 0x8000;
    const SYNC_BUILD_AS: u32 = 0x80_0000;
    const SYNC_COPY_AS: u32 = 0x100_0000;
    const ANY_SHADER: u32 =
        SYNC_DRAW | SYNC_VS | SYNC_PS | SYNC_CS | SYNC_RT_TRACE | SYNC_ALL_SHADING | SYNC_NON_PIXEL;
    if sync == 0 {
        return access == NO_ACCESS;
    }
    if (sync & SYNC_ALL) != 0 {
        return true;
    }
    if access == 0 {
        return (sync & SYNC_FORBID_COMMON) == 0;
    }
    if access == NO_ACCESS {
        return (sync & SYNC_CLEAR_UAV) == 0;
    }
    // Forward direction: every access bit must have a compatible sync bit.
    if (access & 0x1) != 0 && (sync & (SYNC_DRAW | SYNC_VS | SYNC_ALL_SHADING | SYNC_NON_PIXEL)) == 0 {
        return false; // VERTEX_BUFFER
    }
    if (access & 0x2) != 0 && (sync & ANY_SHADER) == 0 {
        return false; // CONSTANT_BUFFER
    }
    if (access & 0x4) != 0 && (sync & (SYNC_DRAW | SYNC_INDEX)) == 0 {
        return false; // INDEX_BUFFER
    }
    if (access & 0x8) != 0 && (sync & (SYNC_DRAW | SYNC_RT)) == 0 {
        return false; // RENDER_TARGET
    }
    if (access & 0x10) != 0 && (sync & (ANY_SHADER | SYNC_CLEAR_UAV | SYNC_BUILD_AS | SYNC_EMIT_AS)) == 0 {
        return false; // UNORDERED_ACCESS
    }
    if (access & (0x20 | 0x40)) != 0 && (sync & (SYNC_DRAW | SYNC_DS)) == 0 {
        return false; // DEPTH_STENCIL_WRITE / DEPTH_STENCIL_READ
    }
    if (access & 0x80) != 0 && (sync & (ANY_SHADER | SYNC_BUILD_AS)) == 0 {
        return false; // SHADER_RESOURCE
    }
    if (access & 0x100) != 0 && (sync & (SYNC_DRAW | SYNC_VS | SYNC_ALL_SHADING | SYNC_NON_PIXEL)) == 0 {
        return false; // STREAM_OUTPUT
    }
    if (access & 0x200) != 0 && (sync & SYNC_INDIRECT) == 0 {
        return false; // INDIRECT_ARGUMENT / PREDICATION
    }
    if (access & (0x400 | 0x800)) != 0 && (sync & SYNC_COPY) == 0 {
        return false; // COPY_DEST / COPY_SOURCE
    }
    if (access & (0x1000 | 0x2000)) != 0 && (sync & SYNC_RESOLVE) == 0 {
        return false; // RESOLVE_DEST / RESOLVE_SOURCE
    }
    if (access & 0x4000) != 0
        && (sync & (SYNC_CS | SYNC_RT_TRACE | SYNC_ALL_SHADING | SYNC_NON_PIXEL | SYNC_BUILD_AS | SYNC_COPY_AS | SYNC_EMIT_AS)) == 0
    {
        return false; // RT_AS_READ
    }
    if (access & 0x8000) != 0 && (sync & (SYNC_BUILD_AS | SYNC_COPY_AS)) == 0 {
        return false; // RT_AS_WRITE
    }
    if (access & 0x10000) != 0 && (sync & (SYNC_DRAW | SYNC_PS | SYNC_ALL_SHADING)) == 0 {
        return false; // SHADING_RATE_SOURCE
    }
    // Reverse direction: every sync bit must be compatible with at least one set
    // bit in `access`, or retail `D3D12Core.dll` fails `Close()` with `E_INVALIDARG`.
    let mut rem = sync;
    while rem != 0 {
        let bit = rem & rem.wrapping_neg();
        rem ^= bit;
        if (sync_bit_allowed_access(bit) & access) == 0 {
            return false;
        }
    }
    true
}

/// Sanitizes a title `D3D12_BARRIER_ACCESS` bitfield for PC Enhanced Barriers
/// against its sanitized `sync` scope. Preserves exact layout-agnostic access
/// bits when valid (avoiding `D3D12_BARRIER_ACCESS_COMMON` full-cache flushes
/// on NVIDIA), falling back to `COMMON (0)` on layout-specific texture bits
/// (which `D3D12_GLOBAL_BARRIER` cannot transition without a texture barrier,
/// Debug Layer id=1331), unknown/incompatible bits, or multi-write buffer
/// combinations.
fn safe_access(bits: u32, sync: u32, is_buffer: bool) -> u32 {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Access bits valid without a texture layout transition (excludes RTV,
    // DSV_WRITE, DSV_READ, RESOLVE_DEST, RESOLVE_SOURCE, SHADING_RATE_SOURCE).
    const KNOWN_LAYOUT_AGNOSTIC: u32 =
        0x1 | 0x2 | 0x4 | 0x10 | 0x80 | 0x100 | 0x200 | 0x400 | 0x800 | 0x4000 | 0x8000;
    const BUF_WRITE: u32 = 0x10 | 0x100 | 0x400 | 0x8000;
    if bits == 0 || bits == NO_ACCESS {
        return bits;
    }
    if (bits & !KNOWN_LAYOUT_AGNOSTIC) != 0 {
        return 0;
    }
    // D3D12 Enhanced Barriers forbid combining a write access with other
    // accesses on a single `D3D12_BUFFER_BARRIER`; fall back to `COMMON`.
    if is_buffer && (bits & BUF_WRITE) != 0 && bits.count_ones() > 1 {
        return 0;
    }
    if !access_compatible_with_sync(bits, sync) {
        return 0;
    }
    bits
}

/// Combines two sanitized `D3D12_BARRIER_ACCESS` masks when deduplicating
/// barriers with identical sync scopes.
/// Attempts to merge two Enhanced Buffer Barrier `(sync_before, sync_after, access_before, access_after)`
/// tuples for the same `ID3D12Resource` into a single valid narrow barrier.
/// Returns `None` if combining incompatible write+read or multi-write accesses
/// would degrade a narrow access mask into `D3D12_BARRIER_ACCESS_COMMON (0)`.
#[cfg(windows)]
pub(crate) fn try_merge_buffer_barrier_bits(
    dst: (u32, u32, u32, u32),
    add: (u32, u32, u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let mb = merge_access(dst.2, add.2);
    let ma = merge_access(dst.3, add.3);
    let (sb, sa, ab, aa) = sanitize_barrier_sync_access(dst.0 | add.0, dst.1 | add.1, mb, ma, true);
    if (ab == 0 && dst.2 != 0 && add.2 != 0) || (aa == 0 && dst.3 != 0 && add.3 != 0) {
        return None;
    }
    Some((sb, sa, ab, aa))
}

fn merge_access(a: u32, b: u32) -> u32 {
    const NO_ACCESS: u32 = 0x8000_0000;
    if a == 0 || b == 0 {
        0
    } else if a == NO_ACCESS {
        b
    } else if b == NO_ACCESS {
        a
    } else {
        a | b
    }
}

/// Maps a title Enhanced Barrier `access_after` mask to a single legal legacy
/// `D3D12_RESOURCE_STATES` value for per-texture host transitions, or `None` if
/// the access mask cannot be represented as a legacy state (caller falls back to
/// a stage-scoped global barrier).
fn texture_access_to_legacy_state(access: u32) -> Option<u32> {
    const NO_ACCESS: u32 = 0x8000_0000;
    const RTV: u32 = 0x8;
    const UAV: u32 = 0x10;
    const DSV_W: u32 = 0x20;
    const DSV_R: u32 = 0x40;
    const SRV: u32 = 0x80;
    const COPY_DEST: u32 = 0x400;
    const COPY_SRC: u32 = 0x800;
    const RESOLVE_DEST: u32 = 0x1000;
    const RESOLVE_SRC: u32 = 0x2000;
    const SHADING_RATE: u32 = 0x10000;
    const READ_COMBINABLE: u32 = DSV_R | SRV | COPY_SRC | SHADING_RATE;
    if access == 0 || access == NO_ACCESS {
        return None;
    }
    match access {
        RTV => Some(0x4),            // RENDER_TARGET
        UAV => Some(0x8),            // UNORDERED_ACCESS
        DSV_W => Some(0x10),         // DEPTH_WRITE
        COPY_DEST => Some(0x400),    // COPY_DEST
        RESOLVE_DEST => Some(0x1000),// RESOLVE_DEST
        RESOLVE_SRC => Some(0x2000), // RESOLVE_SOURCE (must be solo in legacy states)
        _ if (access & !READ_COMBINABLE) == 0 => {
            let mut state = 0u32;
            if access & DSV_R != 0 {
                state |= 0x20; // DEPTH_READ
            }
            if access & SRV != 0 {
                // Match `draw.rs`'s `SHADER_RESOURCE` (NON_PIXEL | PIXEL) so the
                // subsequent `ensure_state` sees an exact state hit and emits 0 barriers.
                state |= 0x40 | 0x80;
            }
            if access & COPY_SRC != 0 {
                state |= 0x800; // COPY_SOURCE
            }
            if access & SHADING_RATE != 0 {
                state |= 0x100_0000; // SHADING_RATE_SOURCE
            }
            (state != 0).then_some(state)
        }
        _ => None,
    }
}

/// Maps a title Enhanced Barrier `D3D12_BARRIER_LAYOUT` to the equivalent
/// `D3D12_BARRIER_ACCESS` bit when `access_after` is `NO_ACCESS`/`COMMON`
/// (e.g. acquire/release layout transitions on bindless UAV textures).
fn texture_layout_to_access(layout: u32) -> Option<u32> {
    // `D3D12_BARRIER_LAYOUT` values (DirectX 12 Enhanced Barriers spec):
    // 4=RENDER_TARGET, 5=UNORDERED_ACCESS, 6=DEPTH_STENCIL_WRITE,
    // 7=DEPTH_STENCIL_READ, 8=SHADER_RESOURCE, 9=COPY_SOURCE, 10=COPY_DEST,
    // 11=RESOLVE_SOURCE, 12=RESOLVE_DEST, 13=SHADING_RATE_SOURCE,
    // 21/28=DIRECT/COMPUTE_QUEUE_UNORDERED_ACCESS,
    // 22/29=DIRECT/COMPUTE_QUEUE_SHADER_RESOURCE,
    // 23/30=DIRECT/COMPUTE_QUEUE_COPY_SOURCE,
    // 24/31=DIRECT/COMPUTE_QUEUE_COPY_DEST.
    match layout {
        4 => Some(0x8),             // RENDER_TARGET
        5 | 21 | 28 => Some(0x10),  // UNORDERED_ACCESS
        6 => Some(0x20),            // DEPTH_STENCIL_WRITE
        7 => Some(0x40),            // DEPTH_STENCIL_READ
        8 | 22 | 29 => Some(0x80),  // SHADER_RESOURCE
        9 | 23 | 30 => Some(0x800), // COPY_SOURCE
        10 | 24 | 31 => Some(0x400),// COPY_DEST
        11 => Some(0x2000),         // RESOLVE_SOURCE
        12 => Some(0x1000),         // RESOLVE_DEST
        13 => Some(0x10000),        // SHADING_RATE_SOURCE
        _ => None,
    }
}

fn global_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Any write access: RTV, UAV, DSV_WRITE, STREAM_OUT, COPY_DEST, RESOLVE_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x8 | 0x10 | 0x20 | 0x100 | 0x400 | 0x1000 | 0x8000;
    if sync_before == 0 {
        return false;
    }
    if sync_after == 0 {
        // Release/flush barrier at a list or queue boundary.
        return access_after == NO_ACCESS && (access_before == 0 || (access_before & WRITE_ACCESS) != 0);
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

fn buffer_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Buffer write accesses: UAV, STREAM_OUT, COPY_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x10 | 0x100 | 0x400 | 0x8000;
    if sync_before == 0 {
        return false;
    }
    if sync_after == 0 {
        // Release/flush barrier for a written buffer at a list or queue boundary.
        return access_after == NO_ACCESS && (access_before == 0 || (access_before & WRITE_ACCESS) != 0);
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextureBarrierKind {
    Skip,
    UavOnly,
    ScopedGlobal,
}

fn classify_texture_barrier(
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
) -> TextureBarrierKind {
    const NO_ACCESS: u32 = 0x8000_0000;
    const UAV_ACCESS: u32 = 0x10;
    // Non-UAV texture writes: RTV, DSV_WRITE, COPY_DEST, RESOLVE_DEST.
    const NON_UAV_WRITE: u32 = 0x8 | 0x20 | 0x400 | 0x1000;
    if sync_before == 0 {
        return TextureBarrierKind::Skip;
    }
    if sync_after == 0 {
        return if access_after == NO_ACCESS
            && (access_before == 0 || ((access_before & (UAV_ACCESS | NON_UAV_WRITE)) != 0))
        {
            TextureBarrierKind::ScopedGlobal
        } else {
            TextureBarrierKind::Skip
        };
    }
    if access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || access_before == 0
        || access_after == 0
        || ((access_before | access_after) & NON_UAV_WRITE) != 0
    {
        return TextureBarrierKind::ScopedGlobal;
    }
    if access_before == UAV_ACCESS && access_after == UAV_ACCESS {
        return TextureBarrierKind::UavOnly;
    }
    if ((access_before | access_after) & UAV_ACCESS) != 0 {
        // UAV <-> SRV / other read accesses need a full stage/cache barrier,
        // not a legacy UAV-only barrier (especially for bindless SRV reads).
        return TextureBarrierKind::ScopedGlobal;
    }
    TextureBarrierKind::Skip
}

/// Sanitizes a pair of title `D3D12_BARRIER_ACCESS` bitfields against their
/// sanitized `sync` scopes. Per DirectX 12 Enhanced Barriers rules, `NO_ACCESS`
/// is only paired with non-`NONE` syncs when BOTH sides are `NO_ACCESS` (an
/// execution-only barrier); a one-sided `NO_ACCESS` with non-zero sync falls
/// back to `COMMON (0)`.
fn safe_access_pair(
    access_before: u32,
    access_after: u32,
    sync_before: u32,
    sync_after: u32,
    is_buffer: bool,
) -> (u32, u32) {
    const NO_ACCESS: u32 = 0x8000_0000;
    if access_before == NO_ACCESS && access_after == NO_ACCESS {
        return (NO_ACCESS, NO_ACCESS);
    }
    let ab = if access_before == NO_ACCESS {
        0
    } else {
        safe_access(access_before, sync_before, is_buffer)
    };
    let aa = if access_after == NO_ACCESS {
        0
    } else {
        safe_access(access_after, sync_after, is_buffer)
    };
    // DirectX 12 Enhanced Barriers (Debug Layer id=1331): on a `D3D12_GLOBAL_BARRIER`,
    // if either side is `ACCESS_COMMON (0)`, the other side must also be `COMMON (0)`.
    if !is_buffer && (ab == 0 || aa == 0) {
        return (0, 0);
    }
    (ab, aa)
}

fn push_scoped_global(
    out: &mut Vec<CompactBarrier>,
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
) {
    let (sb, sa, ab, aa) = sanitize_barrier_sync_access(sync_before, sync_after, access_before, access_after, false);
    if let Some(existing) = out.iter_mut().find(|c| c.kind == 0 && c.sync_before == sb && c.sync_after == sa) {
        let mb = merge_access(existing.access_before, ab);
        let ma = merge_access(existing.access_after, aa);
        if mb == 0
            || ma == 0
            || !access_compatible_with_sync(mb, sb)
            || !access_compatible_with_sync(ma, sa)
        {
            existing.sync_before = sanitize_sync_for_access(existing.sync_before, 0);
            existing.sync_after = sanitize_sync_for_access(existing.sync_after, 0);
            existing.access_before = 0;
            existing.access_after = 0;
        } else {
            existing.access_before = mb;
            existing.access_after = ma;
        }
        return;
    }
    out.push(CompactBarrier {
        kind: 0,
        sync_before: sb,
        sync_after: sa,
        access_before: ab,
        access_after: aa,
        _pad: 0,
        resource: std::ptr::null(),
    });
}

/// Classifies an enhanced `Barrier()` call while the title's `groups` pointer
/// is live on the calling thread, returning compact records for replay or
/// indicating that the call can be skipped or needs a global fallback.
pub(crate) fn pack_barrier_groups(count: u32, groups: *const u8) -> PackedGroups {
    if count == 0 {
        return PackedGroups::Skip;
    }
    if groups.is_null() || count > 256 {
        return PackedGroups::Global;
    }
    let mut out = Vec::new();
    let group_ptr = groups.cast::<TitleBarrierGroup>();
    for g in 0..count as usize {
        // SAFETY: title passed `count` barrier groups (`count <= 256`, non-null).
        let group = unsafe { group_ptr.add(g).read_unaligned() };
        if group.num == 0 {
            continue;
        }
        if group.ptr.is_null() || group.num > 4096 {
            return PackedGroups::Global;
        }
        match group.kind {
            0 => {
                let p = group.ptr.cast::<TitleGlobalBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` global barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if global_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        if crate::barstat::on() {
                            crate::host::place::NARROW_DETAIL[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        push_scoped_global(&mut out, b.sync_before, b.sync_after, b.access_before, b.access_after);
                    }
                }
            }
            1 => {
                let p = group.ptr.cast::<TitleTextureBarrier>();
                let per_tex = crate::host::place::narrow_tex();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` texture barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if crate::barstat::on() {
                        crate::barstat::note_raw_texture_barrier(b.layout_before, b.flags);
                    }
                    match classify_texture_barrier(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        TextureBarrierKind::Skip => {
                            // Acquire/layout-only transition (`SyncBefore == NONE`, e.g.
                            // `NONE/NO_ACCESS -> COMPUTE/UAV` before a bindless compute write):
                            // keep as a per-texture state update (`kind == 3`, `sync_before == 0`)
                            // so `list.states` tracks the texture's actual state without ever
                            // fabricating a global barrier.
                            if per_tex && b.sync_before == 0 && b.sync_after != 0 && !b.resource.is_null() {
                                let eff_after = if texture_access_to_legacy_state(b.access_after).is_some() {
                                    Some(b.access_after)
                                } else {
                                    texture_layout_to_access(b.layout_after)
                                };
                                if let Some(aa) = eff_after {
                                    out.push(CompactBarrier {
                                        kind: 3,
                                        sync_before: 0,
                                        sync_after: safe_sync(b.sync_after),
                                        access_before: 0x8000_0000,
                                        access_after: aa,
                                        _pad: 0,
                                        resource: b.resource,
                                    });
                                }
                            }
                        }
                        TextureBarrierKind::ScopedGlobal => {
                            if crate::barstat::on() {
                                const NO_ACCESS: u32 = 0x8000_0000;
                                const NON_UAV_WRITE: u32 = 0x8 | 0x20 | 0x400 | 0x1000;
                                let idx = if b.access_before == NO_ACCESS
                                    || b.access_after == NO_ACCESS
                                    || b.access_before == 0
                                    || b.access_after == 0
                                {
                                    3
                                } else if ((b.access_before | b.access_after) & NON_UAV_WRITE) != 0 {
                                    1
                                } else {
                                    2
                                };
                                crate::host::place::NARROW_DETAIL[idx].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            let eff_after = if texture_access_to_legacy_state(b.access_after).is_some() {
                                Some(b.access_after)
                            } else {
                                texture_layout_to_access(b.layout_after)
                            };
                            if per_tex && !b.resource.is_null() && let Some(aa) = eff_after {
                                let sb = safe_sync(b.sync_before);
                                let sa = if b.sync_after == 0 { 0 } else { safe_sync(b.sync_after) };
                                // Keep raw title texture access bits on `kind == 3` so replay can
                                // map `RTV/DSV/RESOLVE/SHADING_RATE` via `texture_access_to_legacy_state`;
                                // any fallback to `GlobalBarrier` re-sanitizes through `safe_access_pair`.
                                out.push(CompactBarrier {
                                    kind: 3,
                                    sync_before: sb,
                                    sync_after: sa,
                                    access_before: b.access_before,
                                    access_after: aa,
                                    _pad: 0,
                                    resource: b.resource,
                                });
                            } else {
                                // `#301` G1b: `AccessBefore == NO_ACCESS` is a layout init/discard
                                // with zero prior writes to flush — emit execution-only `NO_ACCESS -> NO_ACCESS`
                                // (or skip when `sync_before == 0`) instead of promoting to `COMMON -> COMMON`.
                                const NO_ACCESS: u32 = 0x8000_0000;
                                if b.access_before == NO_ACCESS {
                                    if b.sync_before != 0 && b.sync_after != 0 {
                                        push_scoped_global(&mut out, b.sync_before, b.sync_after, NO_ACCESS, NO_ACCESS);
                                    }
                                } else {
                                    push_scoped_global(
                                        &mut out,
                                        b.sync_before,
                                        b.sync_after,
                                        b.access_before,
                                        b.access_after,
                                    );
                                }
                            }
                        }
                        TextureBarrierKind::UavOnly => {
                            if crate::barstat::on() {
                                crate::host::place::NARROW_DETAIL[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            if b.resource.is_null() {
                                push_scoped_global(
                                    &mut out,
                                    b.sync_before,
                                    b.sync_after,
                                    b.access_before,
                                    b.access_after,
                                );
                            } else {
                                let (sb, sa, ab, aa) = sanitize_barrier_sync_access(
                                    b.sync_before,
                                    b.sync_after,
                                    b.access_before,
                                    b.access_after,
                                    false,
                                );
                                out.push(CompactBarrier {
                                    kind: 1,
                                    sync_before: sb,
                                    sync_after: sa,
                                    access_before: ab,
                                    access_after: aa,
                                    _pad: 0,
                                    resource: b.resource,
                                });
                            }
                        }
                    }
                }
            }
            2 => {
                let p = group.ptr.cast::<TitleBufferBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` buffer barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if buffer_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        if crate::barstat::on() {
                            crate::host::place::NARROW_DETAIL[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        if b.resource.is_null() {
                            return PackedGroups::Global;
                        }
                        let (sb, sa, ab, aa) = sanitize_barrier_sync_access(
                            b.sync_before,
                            b.sync_after,
                            b.access_before,
                            b.access_after,
                            true,
                        );
                        out.push(CompactBarrier {
                            kind: 2,
                            sync_before: sb,
                            sync_after: sa,
                            access_before: ab,
                            access_after: aa,
                            _pad: 0,
                            resource: b.resource,
                        });
                    }
                }
            }
            _ => return PackedGroups::Global,
        }
    }
    if out.is_empty() {
        PackedGroups::Skip
    } else {
        PackedGroups::Narrow(out)
    }
}

/// Whether adjacent `replay_narrow_barrier_groups` calls on the same `List`
/// are buffered until the next GPU work command, `cut`, or `close`
/// (`VICTORY_LIST_COALESCE_BARRIERS`, default ON via `toggled!`).
#[cfg(windows)]
#[inline]
fn list_coalesce_barriers() -> bool {
    crate::toggled!("VICTORY_LIST_COALESCE_BARRIERS")
}

/// True when D3D12 Enhanced Barrier sync scope `sup` covers every stage in `sub`.
/// `D3D12_BARRIER_SYNC_ALL` covers all scopes; `D3D12_BARRIER_SYNC_ALL_SHADING`
/// covers `VERTEX_SHADING | PIXEL_SHADING | COMPUTE_SHADING | RAYTRACING`;
/// `D3D12_BARRIER_SYNC_DRAW` covers graphics draw stages (`INDEX_INPUT |
/// VERTEX_SHADING | PIXEL_SHADING | DEPTH_STENCIL | RENDER_TARGET`).
#[cfg(windows)]
#[inline]
pub(crate) fn sync_covers(sup: u32, sub: u32) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    let sync_all = D3D12_BARRIER_SYNC_ALL.0 as u32;
    let all_shading = D3D12_BARRIER_SYNC_ALL_SHADING.0 as u32;
    let shading_stages = (D3D12_BARRIER_SYNC_VERTEX_SHADING.0
        | D3D12_BARRIER_SYNC_PIXEL_SHADING.0
        | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0
        | D3D12_BARRIER_SYNC_RAYTRACING.0
        | D3D12_BARRIER_SYNC_ALL_SHADING.0) as u32;
    let sync_draw = D3D12_BARRIER_SYNC_DRAW.0 as u32;
    let draw_stages = (D3D12_BARRIER_SYNC_INDEX_INPUT.0
        | D3D12_BARRIER_SYNC_VERTEX_SHADING.0
        | D3D12_BARRIER_SYNC_PIXEL_SHADING.0
        | D3D12_BARRIER_SYNC_DEPTH_STENCIL.0
        | D3D12_BARRIER_SYNC_RENDER_TARGET.0
        | D3D12_BARRIER_SYNC_DRAW.0) as u32;
    if sup == sync_all || sub == 0 {
        return true;
    }
    let mut sup_eff = sup;
    if (sup & all_shading) != 0 {
        sup_eff |= shading_stages;
    }
    if (sup & sync_draw) != 0 {
        sup_eff |= draw_stages;
    }
    (sup_eff & sub) == sub
}

/// True when D3D12 Enhanced Barrier access mask `sup` covers every access in `sub`.
/// `D3D12_BARRIER_ACCESS_NO_ACCESS` is covered by any access. `D3D12_BARRIER_ACCESS_COMMON`
/// (`0`) ONLY covers `COMMON` (and `NO_ACCESS`) and NEVER subsumes explicit non-zero access
/// bits (`UNORDERED_ACCESS`, `RAYTRACING_ACCELERATION_STRUCTURE_*`, `RENDER_TARGET`,
/// `DEPTH_STENCIL_WRITE`, `COPY_DEST`, etc.), preventing silent drops of UAV/RTAS cache flushes.
#[cfg(windows)]
#[inline]
pub(crate) fn access_covers(sup: u32, sub: u32) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    let no_access = D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32;
    if sub == no_access {
        return true;
    }
    if sup == no_access {
        return false;
    }
    if sup == 0 {
        return sub == 0;
    }
    sub != 0 && (sup & sub) == sub
}

/// True when Enhanced Barrier `(sb_sup, sa_sup, ab_sup, aa_sup)` strictly
/// subsumes `(sb_sub, sa_sub, ab_sub, aa_sub)`.
#[cfg(windows)]
#[inline]
pub(crate) fn barrier_subsumes(sup: (u32, u32, u32, u32), sub: (u32, u32, u32, u32)) -> bool {
    sync_covers(sup.0, sub.0)
        && sync_covers(sup.1, sub.1)
        && access_covers(sup.2, sub.2)
        && access_covers(sup.3, sub.3)
}

/// Inserts a sanitized `D3D12_GLOBAL_BARRIER` into `globals`, skipping it if
/// already subsumed, merging access bits on identical `(SyncBefore, SyncAfter)`,
/// or evicting narrower entries subsumed by the new barrier.
#[cfg(windows)]
fn coalesce_global_barrier(
    globals: &mut Vec<windows::Win32::Graphics::Direct3D12::D3D12_GLOBAL_BARRIER>,
    sb_u: u32,
    sa_u: u32,
    ab_u: u32,
    aa_u: u32,
    exact_acc: bool,
) {
    use windows::Win32::Graphics::Direct3D12::*;
    let (sb_u, sa_u, ab, aa) = if exact_acc {
        sanitize_barrier_sync_access(sb_u, sa_u, ab_u, aa_u, false)
    } else {
        // When `exact_acc` is off, `AccessBefore` is `COMMON (0)`; D3D12 forbids
        // `AccessAfter == NO_ACCESS` when `AccessBefore == COMMON` on global barriers.
        (
            sanitize_sync_for_access(safe_sync(sb_u), 0),
            sanitize_sync_for_access(safe_sync(sa_u), 0),
            0,
            0,
        )
    };
    let incoming = (sb_u, sa_u, ab, aa);
    if globals.iter().any(|g| {
        barrier_subsumes(
            (g.SyncBefore.0 as u32, g.SyncAfter.0 as u32, g.AccessBefore.0 as u32, g.AccessAfter.0 as u32),
            incoming,
        )
    }) {
        return;
    }
    let sb = D3D12_BARRIER_SYNC(sb_u as i32);
    let sa = D3D12_BARRIER_SYNC(sa_u as i32);
    if let Some(g) = globals.iter_mut().find(|g| g.SyncBefore == sb && g.SyncAfter == sa) {
        let mb = merge_access(g.AccessBefore.0 as u32, ab);
        let ma = merge_access(g.AccessAfter.0 as u32, aa);
        if mb == 0
            || ma == 0
            || !access_compatible_with_sync(mb, sb_u)
            || !access_compatible_with_sync(ma, sa_u)
        {
            // When `AccessBefore` widens to `COMMON (0)`, D3D12 requires `AccessAfter`
            // to be `COMMON (0)` too, which in turn forbids `SyncAfter == NONE (0)`.
            g.SyncBefore = D3D12_BARRIER_SYNC(sanitize_sync_for_access(g.SyncBefore.0 as u32, 0) as i32);
            let sa_raw = if g.SyncAfter.0 == 0 { 1 } else { g.SyncAfter.0 as u32 };
            g.SyncAfter = D3D12_BARRIER_SYNC(sanitize_sync_for_access(sa_raw, 0) as i32);
            g.AccessBefore = D3D12_BARRIER_ACCESS(0);
            g.AccessAfter = D3D12_BARRIER_ACCESS(0);
        } else {
            g.AccessBefore = D3D12_BARRIER_ACCESS(mb as i32);
            g.AccessAfter = D3D12_BARRIER_ACCESS(ma as i32);
        }
        let merged = (g.SyncBefore.0 as u32, g.SyncAfter.0 as u32, g.AccessBefore.0 as u32, g.AccessAfter.0 as u32);
        let keep_idx = globals.iter().position(|x| x.SyncBefore == D3D12_BARRIER_SYNC(merged.0 as i32) && x.SyncAfter == D3D12_BARRIER_SYNC(merged.1 as i32));
        if let Some(idx) = keep_idx {
            let mut i = 0;
            globals.retain(|x| {
                let cur = i;
                i += 1;
                cur == idx
                    || !barrier_subsumes(
                        merged,
                        (x.SyncBefore.0 as u32, x.SyncAfter.0 as u32, x.AccessBefore.0 as u32, x.AccessAfter.0 as u32),
                    )
            });
        }
        return;
    }
    globals.retain(|g| {
        !barrier_subsumes(
            incoming,
            (g.SyncBefore.0 as u32, g.SyncAfter.0 as u32, g.AccessBefore.0 as u32, g.AccessAfter.0 as u32),
        )
    });
    globals.push(D3D12_GLOBAL_BARRIER {
        SyncBefore: sb,
        SyncAfter: sa,
        AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
        AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
    });
}

/// Drops any `D3D12_BUFFER_BARRIER` already strictly subsumed by a
/// `D3D12_GLOBAL_BARRIER` in the same `Barrier()` call.
#[cfg(windows)]
fn prune_subsumed_buffer_barriers(
    globals: &[windows::Win32::Graphics::Direct3D12::D3D12_GLOBAL_BARRIER],
    buffers: &mut Vec<windows::Win32::Graphics::Direct3D12::D3D12_BUFFER_BARRIER>,
) {
    if globals.is_empty() || buffers.is_empty() {
        return;
    }
    buffers.retain(|b| {
        let sub = (
            b.SyncBefore.0 as u32,
            b.SyncAfter.0 as u32,
            b.AccessBefore.0 as u32,
            b.AccessAfter.0 as u32,
        );
        !globals.iter().any(|g| {
            barrier_subsumes(
                (g.SyncBefore.0 as u32, g.SyncAfter.0 as u32, g.AccessBefore.0 as u32, g.AccessAfter.0 as u32),
                sub,
            )
        })
    });
}

/// Flushes any buffered [`CompactBarrier`]s on `this` into the host command
/// list right before a GPU work command, `cut`, or `close`.
#[cfg(windows)]
#[inline]
fn flush_pending_narrow(this: This) {
    if this.is_null() {
        return;
    }
    // SAFETY: a list is recorded by one thread at a time.
    let list_obj = unsafe { &mut *this.cast_mut().cast::<List>() };
    if list_obj.pending_narrow.is_empty() {
        return;
    }
    let mut pending = std::mem::take(&mut list_obj.pending_narrow);
    emit_narrow_barrier_groups(this, &pending);
    pending.clear();
    // SAFETY: same list, still recorded by this thread alone; reuse Vec capacity.
    let list_obj = unsafe { &mut *this.cast_mut().cast::<List>() };
    if list_obj.pending_narrow.capacity() < pending.capacity() {
        list_obj.pending_narrow = pending;
    }
}

/// Replays compact narrowed enhanced barriers on `this`, coalescing adjacent
/// calls across pure state setters and thin-list chunk boundaries when
/// `VICTORY_LIST_COALESCE_BARRIERS` is enabled.
#[cfg(windows)]
pub(crate) fn replay_narrow_barrier_groups(this: This, count: usize, items: *const CompactBarrier) {
    with_binding(this, |state| state.synced());
    if count == 0 || items.is_null() {
        return;
    }
    // SAFETY: caller passes `count` valid `CompactBarrier` records from the thin tape or stack.
    let slice = unsafe { std::slice::from_raw_parts(items, count) };
    if list_coalesce_barriers() && !this.is_null() {
        // SAFETY: a list is recorded by one thread at a time.
        let list_obj = unsafe { &mut *this.cast_mut().cast::<List>() };
        if list_obj.host.is_some() {
            list_obj.pending_narrow.extend_from_slice(slice);
            return;
        }
    }
    emit_narrow_barrier_groups(this, slice);
}

/// Opt-in `VICTORY_NARROW_UAV_DEDUP=1` (`Order 4 / Codex §A4`): deduplicates
/// redundant same-batch `UAV -> non-UAV` fallback global barriers when an
/// earlier barrier in the same ordering interval of the same list recording
/// generation already emitted a proven full-resource (`ALL_SUBRESOURCES`)
/// legacy `TRANSITION(UAV -> dst)` for the exact same physical texture and
/// read-only destination state.
#[cfg(windows)]
#[inline]
fn narrow_uav_dedup_on() -> bool {
    crate::asked_for!("VICTORY_NARROW_UAV_DEDUP")
}

/// Legacy `D3D12_RESOURCE_STATES` bits that perform writes, UAV access, or
/// destructive copy/resolve destinations (incompatible with holding a
/// `UAV -> read-only` dedup certificate).
const LEGACY_WRITE_OR_UAV_STATES: u32 =
    0x4 | 0x8 | 0x10 | 0x400 | 0x1000 | 0x20000 | 0x80000 | 0x800000;

/// Enhanced `D3D12_BARRIER_ACCESS` bits that perform writes, UAV access, or
/// copy/resolve destinations.
const ENHANCED_WRITE_OR_UAV_ACCESS: u32 =
    0x8 | 0x10 | 0x20 | 0x400 | 0x1000 | 0x40000 | 0x100000 | 0x1000000;

/// Codex §A4 proof certificate for a full-resource `UAV -> read-only` legacy
/// transition emitted inside one barrier ordering interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UavTransitionCert {
    phys_tex: usize,
    dst_state: u32,
    recording_gen: u64,
    ordering_interval: u32,
}

/// Per-batch certificate table enforcing Codex §A4 invalidation rules:
/// - Bound to `(phys_tex, dst_state, recording_gen, ordering_interval)`.
/// - Only populated when an `ALL_SUBRESOURCES` legacy `TRANSITION(UAV -> dst)`
///   is actually emitted to a non-zero read-only `dst`.
/// - Immediately invalidated on re-entering UAV, switching to an incompatible
///   state, any write/copy/discard access, or crossing a barrier ordering
///   interval (and reset fresh on every `emit_narrow_barrier_groups` batch).
#[derive(Debug)]
struct UavTransitionCertTable {
    recording_gen: u64,
    ordering_interval: u32,
    certs: Vec<UavTransitionCert>,
}

impl UavTransitionCertTable {
    const fn new() -> Self {
        Self {
            recording_gen: 0,
            ordering_interval: 0,
            certs: Vec::new(),
        }
    }

    fn reset_for_batch(&mut self, recording_gen: u64) {
        self.recording_gen = recording_gen;
        self.ordering_interval = 0;
        self.certs.clear();
    }

    fn advance_ordering_interval(&mut self) {
        self.ordering_interval = self.ordering_interval.wrapping_add(1);
        self.certs.clear();
    }

    fn invalidate_texture(&mut self, phys_tex: usize) {
        self.certs.retain(|c| c.phys_tex != phys_tex);
    }

    fn record_proven_uav_transition(&mut self, phys_tex: usize, before: u32, after: u32) {
        self.invalidate_texture(phys_tex);
        if phys_tex != 0
            && before == 0x8
            && after != 0
            && (after & LEGACY_WRITE_OR_UAV_STATES) == 0
        {
            self.certs.push(UavTransitionCert {
                phys_tex,
                dst_state: after,
                recording_gen: self.recording_gen,
                ordering_interval: self.ordering_interval,
            });
        }
    }

    fn is_covered(&self, phys_tex: usize, eff_dst_state: u32, recording_gen: u64) -> bool {
        if phys_tex == 0
            || eff_dst_state == 0
            || (eff_dst_state & LEGACY_WRITE_OR_UAV_STATES) != 0
            || self.recording_gen != recording_gen
        {
            return false;
        }
        self.certs.iter().any(|c| {
            c.phys_tex == phys_tex
                && c.dst_state == eff_dst_state
                && c.recording_gen == recording_gen
                && c.ordering_interval == self.ordering_interval
        })
    }
}

/// Emits a coalesced slice of [`CompactBarrier`]s onto `this`'s host list.
#[cfg(windows)]
fn emit_narrow_barrier_groups(this: This, slice: &[CompactBarrier]) {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    let Some(list) = host_list_held(this) else {
        return;
    };
    let had_work = !list.untouched();
    let recording_gen = list.reset_gen();
    let uav_dedup = narrow_uav_dedup_on();
    list.title_call();
    let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
    let exact_acc = crate::host::place::narrow_access();
    BARRIER_SCRATCH.with_borrow_mut(|sc| {
        sc.globals.clear();
        sc.buffers.clear();
        sc.seen_bufs.clear();
        sc.buf_undo.clear();
        sc.legacy_uavs.clear();
        sc.legacy_transitions.clear();
        sc.seen_tr.clear();
        sc.uav_certs.reset_for_batch(recording_gen);
        let globals = &mut sc.globals;
        let buffers = &mut sc.buffers;
        let seen_bufs = &mut sc.seen_bufs;
        let buf_undo = &mut sc.buf_undo;
        let legacy_uavs = &mut sc.legacy_uavs;
        let legacy_transitions = &mut sc.legacy_transitions;
        let seen_tr = &mut sc.seen_tr;
        let uav_certs = &mut sc.uav_certs;
        let mut need_global_uav = false;
        let mut push_global_req = 0usize;
        let mut push_buf_req = 0usize;
        let is_compute = list.is_compute;
        let mut push_global = |globals: &mut Vec<D3D12_GLOBAL_BARRIER>, sb_u: u32, sa_u: u32, ab_u: u32, aa_u: u32| {
            push_global_req += 1;
            let (sb_u, sa_u, ab_u, aa_u) = if is_compute {
                clamp_compute_sync_access(sb_u, sa_u, ab_u, aa_u)
            } else {
                (sb_u, sa_u, ab_u, aa_u)
            };
            coalesce_global_barrier(globals, sb_u, sa_u, ab_u, aa_u, exact_acc);
        };
        for &b in slice {
            match b.kind {
                0 => {
                    uav_certs.advance_ordering_interval();
                    if enhanced {
                        push_global(globals, b.sync_before, b.sync_after, b.access_before, b.access_after);
                    } else {
                        need_global_uav = true;
                    }
                }
                1 => {
                    if crate::resource::is_aliased(b.resource) {
                        uav_certs.advance_ordering_interval();
                        if enhanced {
                            push_global(globals, b.sync_before, b.sync_after, b.access_before, b.access_after);
                        } else {
                            need_global_uav = true;
                        }
                        continue;
                    }
                    // `Order 4` + R0 P1: use non-allocating `existing_twin` so
                    // pure UAV barriers never trigger `ensure_twin()` on
                    // single-plane depth maps; when a `depth_and_unordered`
                    // texture has no twin yet, no host UAV writes could have
                    // targeted it, so skip directly without allocating the host
                    // depth texture or falling back to a global barrier.
                    let existing_twin = crate::resource::existing_twin(b.resource);
                    if existing_twin.is_none() && crate::resource::depth_and_unordered(b.resource) {
                        continue;
                    }
                    let target: Option<&ID3D12Resource> = match &existing_twin {
                        Some(t) => Some(&t.colour.texture),
                        None => crate::resource::host_resource(b.resource),
                    };
                    if let Some(tex) = target {
                        uav_certs.invalidate_texture(tex.as_raw() as usize);
                    }
                    if let Some(tex) = target
                        && crate::host::legal_state(tex, 0x8) == 0x8
                    {
                        // Track `UNORDERED_ACCESS` in `list.states` for non-twin
                        // bindless UAV textures (e.g. terrain VT indirection table)
                        // so preludes put them in UAV before writes and subsequent
                        // `UAV -> SRV` barriers see an exact `UAV -> SRV` transition.
                        let transitioned = if existing_twin.is_none()
                            && let Some((tr_tex, before)) = list.transition(b.resource, 0x8)
                            && before != 0x8
                        {
                            let raw_tr = tr_tex.as_raw();
                            uav_certs.invalidate_texture(raw_tr as usize);
                            if seen_tr.contains(&raw_tr) {
                                // SAFETY: open list; textures kept alive in `list.states`.
                                unsafe { crate::barstat::rb(&list.list, legacy_transitions) };
                                if crate::barstat::on() {
                                    crate::host::place::NARROW_DETAIL[10]
                                        .fetch_add(legacy_transitions.len() as u64, Relaxed);
                                }
                                legacy_transitions.clear();
                                seen_tr.clear();
                            }
                            seen_tr.push(raw_tr);
                            legacy_transitions.push(crate::host::transition(
                                tr_tex,
                                D3D12_RESOURCE_STATES(before as i32),
                                D3D12_RESOURCE_STATES(0x8),
                            ));
                            true
                        } else {
                            false
                        };
                        if !transitioned {
                            let raw = tex.as_raw().cast_const().cast();
                            if !legacy_uavs.iter().any(|h| h.first == raw) {
                                list.keep_resource(tex);
                                legacy_uavs.push(Barrier {
                                    kind: 2,
                                    flags: 0,
                                    first: raw,
                                    second: 0,
                                    last: 0,
                                });
                            }
                        }
                    } else if enhanced && crate::toggled!("VICTORY_NO_EMPTY_GLOBAL_UAV") {
                        push_global(globals, b.sync_before, b.sync_after, b.access_before, b.access_after);
                    } else {
                        need_global_uav = true;
                    }
                }
                3 => {
                    // Per-texture transition (`RTV/DSV/Copy/UAV -> SRV/UAV/RTV/...`):
                    // emit a targeted legacy `ResourceBarrier(TRANSITION)` via
                    // `HostList::transition` so only this texture syncs and subsequent
                    // `ensure_state` sees an exact hit. Aliased or depth-twin textures
                    // fall back to a stage/access-scoped global barrier.
                    const UAV_ACCESS: u32 = 0x10;
                    const NO_ACCESS: u32 = 0x8000_0000;
                    let mut emit_fallback = |globals: &mut Vec<D3D12_GLOBAL_BARRIER>, need_global_uav: &mut bool| -> bool {
                        // Acquire-only (`sync_before == 0`) has no prior writes to wait for.
                        if b.sync_before == 0 {
                            return false;
                        }
                        let (sa, aa) = if b.sync_after == 0 { (0, NO_ACCESS) } else { (b.sync_after, b.access_after) };
                        if enhanced {
                            if b.access_before == NO_ACCESS {
                                if sa != 0 {
                                    push_global(globals, b.sync_before, sa, NO_ACCESS, NO_ACCESS);
                                    return true;
                                }
                                false
                            } else {
                                push_global(globals, b.sync_before, sa, b.access_before, aa);
                                true
                            }
                        } else {
                            *need_global_uav = true;
                            false
                        }
                    };
                    if crate::resource::is_aliased(b.resource)
                        || crate::resource::has_twin(b.resource)
                        || crate::resource::depth_and_unordered(b.resource)
                        || crate::resource::host_copy(b.resource).is_none()
                    {
                        if crate::resource::is_aliased(b.resource) {
                            uav_certs.advance_ordering_interval();
                        } else if let Some(tex) = crate::resource::host_resource(b.resource) {
                            uav_certs.invalidate_texture(tex.as_raw() as usize);
                        }
                        let pushed_global = emit_fallback(globals, &mut need_global_uav);
                        if pushed_global && crate::barstat::on() && crate::resource::depth_and_unordered(b.resource) {
                            crate::barstat::note_depth_and_unordered_global();
                        }
                        continue;
                    }
                    let Some(wanted) = texture_access_to_legacy_state(b.access_after) else {
                        if let Some(tex) = crate::resource::host_resource(b.resource) {
                            uav_certs.invalidate_texture(tex.as_raw() as usize);
                        }
                        emit_fallback(globals, &mut need_global_uav);
                        continue;
                    };
                    let wanted = clamp_state_for_list(list, wanted);
                    let barstat_enabled = crate::barstat::on();
                    let had_state_before = barstat_enabled && list.has_state_for(b.resource);
                    // For a `UAV -> non-UAV` barrier after work has already run on this
                    // list (e.g. bindless `CS_UpdateIndirection` -> `PS_TexturedDeferred`
                    // on the terrain VT indirection table), seed `first = UAV` when
                    // untracked so the prelude does NOT hoist `SRV`/`COPY_SOURCE` ahead
                    // of the bindless UAV write, and an explicit per-texture
                    // `TRANSITION(UAV -> wanted)` invalidates NVIDIA TMU L1 caches.
                    let from_uav_to_other = (b.access_before & UAV_ACCESS) != 0 && wanted != 0x8;
                    let transition_res = if from_uav_to_other
                        && had_work
                        && crate::resource::host_resource(b.resource)
                            .is_some_and(|t| crate::host::legal_state(t, 0x8) == 0x8)
                    {
                        list.transition_from_implicit(b.resource, 0x8, wanted)
                    } else {
                        list.transition(b.resource, wanted)
                    };
                    if let Some((tex, before)) = transition_res {
                        let after = crate::host::legal_state(tex, wanted);
                        let raw = tex.as_raw();
                        let phys_tex = raw as usize;
                        if before != after {
                            if seen_tr.contains(&raw) {
                                // SAFETY: open list; textures kept alive in `list.states`.
                                unsafe { crate::barstat::rb(&list.list, legacy_transitions) };
                                if barstat_enabled {
                                    crate::host::place::NARROW_DETAIL[10]
                                        .fetch_add(legacy_transitions.len() as u64, Relaxed);
                                }
                                legacy_transitions.clear();
                                seen_tr.clear();
                            }
                            seen_tr.push(raw);
                            legacy_transitions.push(crate::host::transition(
                                tex,
                                D3D12_RESOURCE_STATES(before as i32),
                                D3D12_RESOURCE_STATES(after as i32),
                            ));
                            if barstat_enabled {
                                crate::barstat::note_tex_transition_replaced();
                            }
                            if (b.access_after & ENHANCED_WRITE_OR_UAV_ACCESS) == 0
                                && before == 0x8
                                && (after & LEGACY_WRITE_OR_UAV_STATES) == 0
                            {
                                uav_certs.record_proven_uav_transition(phys_tex, before, after);
                            } else {
                                uav_certs.invalidate_texture(phys_tex);
                            }
                        } else {
                            if (after & LEGACY_WRITE_OR_UAV_STATES) != 0
                                || (b.access_after & ENHANCED_WRITE_OR_UAV_ACCESS) != 0
                            {
                                uav_certs.invalidate_texture(phys_tex);
                            }
                            if barstat_enabled {
                                crate::host::place::NARROW_DETAIL[11].fetch_add(1, Relaxed);
                                crate::barstat::note_tex_same_state_fallback();
                            }
                        }
                    } else {
                        if barstat_enabled {
                            crate::host::place::NARROW_DETAIL[11].fetch_add(1, Relaxed);
                            if !had_state_before {
                                crate::barstat::note_tex_first_touch_deferred();
                            } else {
                                crate::barstat::note_tex_same_state_fallback();
                            }
                        }
                        let host_tex = crate::resource::host_resource(b.resource);
                        let eff_after = host_tex.map(|t| crate::host::legal_state(t, wanted));
                        if let Some(tex) = host_tex
                            && ((b.access_after & ENHANCED_WRITE_OR_UAV_ACCESS) != 0
                                || eff_after.is_some_and(|a| (a & LEGACY_WRITE_OR_UAV_STATES) != 0))
                        {
                            uav_certs.invalidate_texture(tex.as_raw() as usize);
                        }
                        // If `access_before` included UAV and `list.transition` returned
                        // `None` (already in `wanted` or start-of-list cross-list UAV -> SRV):
                        // - for `UAV -> non-UAV` (e.g. bindless SRV read), a legacy UAV
                        //   barrier does NOT invalidate NVIDIA TMU Texture L1 cache, so emit
                        //   a stage+access-scoped Enhanced `D3D12_GLOBAL_BARRIER(UAV -> after)`,
                        //   UNLESS `VICTORY_NARROW_UAV_DEDUP=1` holds an active Codex §A4
                        //   certificate proving an earlier `ALL_SUBRESOURCES` `UAV -> eff_after`
                        //   transition in this exact ordering interval already flushed it;
                        // - for `UAV -> UAV`, a targeted per-texture legacy UAV barrier suffices.
                        if (b.access_before & UAV_ACCESS) != 0 {
                            if from_uav_to_other && enhanced {
                                let covered = uav_dedup
                                    && (b.access_after & ENHANCED_WRITE_OR_UAV_ACCESS) == 0
                                    && host_tex.zip(eff_after).is_some_and(|(t, eff)| {
                                        uav_certs.is_covered(t.as_raw() as usize, eff, recording_gen)
                                    });
                                if covered {
                                    if barstat_enabled {
                                        crate::barstat::note_uav_to_other_deduped();
                                    }
                                } else {
                                    let (sa, aa) = if b.sync_after == 0 {
                                        (0, NO_ACCESS)
                                    } else {
                                        (b.sync_after, b.access_after)
                                    };
                                    push_global(globals, b.sync_before, sa, b.access_before, aa);
                                    if barstat_enabled {
                                        crate::barstat::note_from_uav_to_other_global();
                                    }
                                }
                            } else if let Some(tex) = host_tex
                                && crate::host::legal_state(tex, 0x8) == 0x8
                            {
                                uav_certs.invalidate_texture(tex.as_raw() as usize);
                                let raw = tex.as_raw().cast_const().cast();
                                if !legacy_uavs.iter().any(|h| h.first == raw) {
                                    list.keep_resource(tex);
                                    legacy_uavs.push(Barrier {
                                        kind: 2,
                                        flags: 0,
                                        first: raw,
                                        second: 0,
                                        last: 0,
                                    });
                                }
                            }
                        }
                    }
                }
                2 => {
                    // Cap per-buffer barrier expansion at 32 overlapping shadows:
                    // for giant title heaps with dozens of live shadows, one
                    // stage-and-access-narrowed `D3D12_GLOBAL_BARRIER` is a
                    // conservative superset that avoids O(N^2) dedup, hundreds of
                    // COM clones, and driver barrier bloat.
                    let (sb_u, sa_u, ab, aa) = if exact_acc {
                        let (sb0, sa0, ab0, aa0) = if b.sync_after == 0 && b.access_after == 0x8000_0000 {
                            if b.access_before == 0 {
                                (sanitize_sync_for_access(b.sync_before, 0), 1, 0, 0)
                            } else {
                                (
                                    sanitize_sync_for_access(b.sync_before, b.access_before),
                                    0,
                                    b.access_before,
                                    0x8000_0000,
                                )
                            }
                        } else {
                            (
                                sanitize_sync_for_access(b.sync_before, b.access_before),
                                sanitize_sync_for_access(b.sync_after, b.access_after),
                                b.access_before,
                                b.access_after,
                            )
                        };
                        if is_compute {
                            clamp_compute_sync_access(sb0, sa0, ab0, aa0)
                        } else {
                            (sb0, sa0, ab0, aa0)
                        }
                    } else {
                        let (sb0, sa0) = (
                            sanitize_sync_for_access(b.sync_before, 0),
                            sanitize_sync_for_access(
                                if b.sync_after == 0 { 1 } else { b.sync_after },
                                0,
                            ),
                        );
                        if is_compute {
                            clamp_compute_sync_access(sb0, sa0, 0, 0)
                        } else {
                            (sb0, sa0, 0, 0)
                        }
                    };
                    let buf_start = buffers.len();
                    let seen_start = seen_bufs.len();
                    let uav_start = legacy_uavs.len();
                    let mut item_buf_req = 0usize;
                    buf_undo.clear();
                    let visited = crate::resource::buffer_bytes(b.resource).map(|(data, size)| {
                        crate::shadow::for_each_overlapping_capped(data as u64, size, 32, |shadow| {
                            let raw = shadow.buffer.as_raw().cast_const().cast();
                            if enhanced {
                                item_buf_req += 1;
                                if let Some(&(_, bidx)) = seen_bufs.iter().rev().find(|&&(r, _)| r == raw) {
                                    if bidx < buf_start {
                                        // SAFETY: non-owning copy of `D3D12_BUFFER_BARRIER` whose `pResource`
                                        // is `ManuallyDrop`; restored if this item overflows to global.
                                        buf_undo.push((bidx, unsafe { std::ptr::read(&buffers[bidx]) }));
                                    }
                                    let dst = &mut buffers[bidx];
                                    let (msb, msa, mab, maa) = merge_or_widen_buffer_barrier_bits(
                                        (
                                            dst.SyncBefore.0 as u32,
                                            dst.SyncAfter.0 as u32,
                                            dst.AccessBefore.0 as u32,
                                            dst.AccessAfter.0 as u32,
                                        ),
                                        (sb_u, sa_u, ab, aa),
                                        is_compute,
                                    );
                                    dst.SyncBefore = D3D12_BARRIER_SYNC(msb as i32);
                                    dst.SyncAfter = D3D12_BARRIER_SYNC(msa as i32);
                                    dst.AccessBefore = D3D12_BARRIER_ACCESS(mab as i32);
                                    dst.AccessAfter = D3D12_BARRIER_ACCESS(maa as i32);
                                } else {
                                    let bidx = buffers.len();
                                    seen_bufs.push((raw, bidx));
                                    list.keep_resource(&shadow.buffer);
                                    buffers.push(D3D12_BUFFER_BARRIER {
                                        SyncBefore: D3D12_BARRIER_SYNC(sb_u as i32),
                                        SyncAfter: D3D12_BARRIER_SYNC(sa_u as i32),
                                        AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                                        AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                                        // SAFETY: non-owning borrow inside `ManuallyDrop`;
                                        // `list.keep_resource(&shadow.buffer)` pins it until list reset.
                                        pResource: unsafe { std::mem::transmute_copy(&shadow.buffer) },
                                        Offset: 0,
                                        Size: u64::MAX,
                                    });
                                }
                            } else if !legacy_uavs.iter().any(|h| h.first == raw) {
                                list.keep_resource(&shadow.buffer);
                                legacy_uavs.push(Barrier {
                                    kind: 2,
                                    flags: 0,
                                    first: raw,
                                    second: 0,
                                    last: 0,
                                });
                            }
                        })
                    });
                    let no_empty_global = crate::toggled!("VICTORY_NO_EMPTY_GLOBAL_UAV");
                    match visited {
                        Some(None) if enhanced => {
                            for (bidx, prev) in buf_undo.drain(..).rev() {
                                buffers[bidx] = prev;
                            }
                            buffers.truncate(buf_start);
                            seen_bufs.truncate(seen_start);
                            legacy_uavs.truncate(uav_start);
                            push_global(globals, b.sync_before, b.sync_after, b.access_before, b.access_after);
                        }
                        Some(Some(n)) if n > 0 => {
                            push_buf_req += item_buf_req;
                        }
                        Some(Some(0)) if no_empty_global => {
                            // Zero host `Shadow` buffers overlap `[data, data + size)`:
                            // no host GPU bytes exist to sync, so skip without discarding
                            // narrowed buffer barriers or issuing a full-GPU legacy UAV barrier.
                        }
                        None if enhanced && no_empty_global => {
                            push_global(globals, b.sync_before, b.sync_after, b.access_before, b.access_after);
                        }
                        _ => {
                            for (bidx, prev) in buf_undo.drain(..).rev() {
                                buffers[bidx] = prev;
                            }
                            buffers.truncate(buf_start);
                            seen_bufs.truncate(seen_start);
                            legacy_uavs.truncate(uav_start);
                            need_global_uav = true;
                        }
                    }
                }
                _ => need_global_uav = true,
            }
            if need_global_uav {
                break;
            }
        }
        if need_global_uav {
            if crate::barstat::on() && (push_global_req > 0 || push_buf_req > 0) {
                crate::barstat::note_narrow_enhanced(push_global_req, push_buf_req, 0, 0);
            }
            if !legacy_transitions.is_empty() {
                // SAFETY: open list; textures kept alive in `list.states`.
                unsafe { crate::barstat::rb(&list.list, legacy_transitions) };
                if crate::barstat::on() {
                    crate::host::place::NARROW_DETAIL[10].fetch_add(legacy_transitions.len() as u64, Relaxed);
                }
                legacy_transitions.clear();
            }
            buffers.clear();
            crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
            // SAFETY: the same layout; no resource named.
            let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
            // SAFETY: an open list.
            unsafe { list.list.ResourceBarrier(&[barrier]) };
            return;
        }
        // Combine legacy per-texture transitions and per-texture UAV barriers into
        // one `ResourceBarrier` call instead of two separate pipeline stalls.
        if !legacy_transitions.is_empty() || !legacy_uavs.is_empty() {
            let tr_n = legacy_transitions.len();
            let uav_n = legacy_uavs.len();
            if !legacy_uavs.is_empty() {
                // SAFETY: `Barrier` has the exact layout of `D3D12_RESOURCE_BARRIER`;
                // resources are kept alive on `list`.
                let host_uavs = unsafe {
                    std::slice::from_raw_parts(
                        legacy_uavs.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                        uav_n,
                    )
                };
                if legacy_transitions.is_empty() {
                    // SAFETY: open list and live resources.
                    unsafe { crate::barstat::rb(&list.list, host_uavs) };
                } else {
                    legacy_transitions.reserve(uav_n);
                    for b in host_uavs {
                        // SAFETY: non-owning copy; resources stay live on `list`, and
                        // `ManuallyDrop` fields do not double-drop.
                        legacy_transitions.push(unsafe { std::ptr::read(b) });
                    }
                    // SAFETY: open list and live resources.
                    unsafe { crate::barstat::rb(&list.list, legacy_transitions) };
                    legacy_transitions.clear();
                }
            } else {
                // SAFETY: open list; textures kept alive in `list.states`.
                unsafe { crate::barstat::rb(&list.list, legacy_transitions) };
                legacy_transitions.clear();
            }
            if crate::barstat::on() {
                if tr_n != 0 {
                    crate::host::place::NARROW_DETAIL[10].fetch_add(tr_n as u64, Relaxed);
                }
                if uav_n != 0 {
                    crate::host::place::NARROW_DETAIL[8].fetch_add(uav_n as u64, Relaxed);
                }
            }
        }
        prune_subsumed_buffer_barriers(globals, buffers);
        let mut emitted_enhanced = false;
        if (!globals.is_empty() || !buffers.is_empty())
            && let Some(list7) = list.enhanced_list7()
        {
            let mut groups = [D3D12_BARRIER_GROUP::default(); 2];
            let mut n_groups = 0usize;
            if !globals.is_empty() {
                groups[n_groups] = D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_GLOBAL,
                    NumBarriers: globals.len() as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 {
                        pGlobalBarriers: globals.as_ptr(),
                    },
                };
                n_groups += 1;
            }
            if !buffers.is_empty() {
                groups[n_groups] = D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_BUFFER,
                    NumBarriers: buffers.len() as u32,
                    Anonymous: D3D12_BARRIER_GROUP_0 {
                        pBufferBarriers: buffers.as_ptr(),
                    },
                };
                n_groups += 1;
            }
            // SAFETY: open list; all buffer resources are kept alive on `list` until reset.
            list.record_op(crate::host::list_ops::OP_BARRIER, globals.len() as u64, buffers.len() as u64);
            unsafe { list7.Barrier(&groups[..n_groups]) };
            if crate::barstat::on() {
                crate::barstat::enhanced(globals.len(), buffers.len(), 0);
                for g in globals.iter() {
                    crate::barstat::note_enhanced_global_sync(
                        g.SyncBefore == D3D12_BARRIER_SYNC_ALL,
                        g.SyncAfter == D3D12_BARRIER_SYNC_ALL,
                    );
                }
                crate::barstat::note_narrow_enhanced(push_global_req, push_buf_req, globals.len(), buffers.len());
                crate::host::place::NARROW_DETAIL[6].fetch_add(globals.len() as u64, Relaxed);
                crate::host::place::NARROW_DETAIL[7].fetch_add(buffers.len() as u64, Relaxed);
                let sync_all = globals
                    .iter()
                    .filter(|g| g.SyncBefore == D3D12_BARRIER_SYNC_ALL || g.SyncAfter == D3D12_BARRIER_SYNC_ALL)
                    .count()
                    + buffers
                        .iter()
                        .filter(|b| b.SyncBefore == D3D12_BARRIER_SYNC_ALL || b.SyncAfter == D3D12_BARRIER_SYNC_ALL)
                        .count();
                if sync_all > 0 {
                    crate::host::place::NARROW_DETAIL[9].fetch_add(sync_all as u64, Relaxed);
                }
            }
            emitted_enhanced = true;
        }
        buffers.clear();
        if !emitted_enhanced && (!globals.is_empty() || !seen_bufs.is_empty()) {
            if crate::barstat::on() && (push_global_req > 0 || push_buf_req > 0) {
                crate::barstat::note_narrow_enhanced(push_global_req, push_buf_req, 0, 0);
            }
            crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
            // SAFETY: the same layout; no resource named.
            let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
            // SAFETY: an open list.
            unsafe { list.list.ResourceBarrier(&[barrier]) };
            return;
        }
        crate::host::place::NARROW_STATS[2].fetch_add(1, Relaxed);
    });
}

/// Replays a thin-list serialized `BarrierX` payload directly into native
/// Enhanced Texture & Global Barriers (`VICTORY_ENHANCED_TEXTURES`).
#[cfg(windows)]
pub(crate) fn replay_enhanced_barrier_groups(this: This, bytes: &[u8]) {
    if let Some(list) = host_list_held(this)
        && list.enhanced_list7().is_some()
    {
        list.title_call_barrier();
        let orders_indirect = crate::barriers::title_groups_serialized(list, bytes);
        // `#2095` (`P2-5`): use `with_binding` (via `host_list_held`) so we
        // update `draw::State::synced()` without triggering `host_list -> title_call()`
        // and prematurely flushing `pending_barriers` between consecutive `BarrierX` calls.
        with_binding(this, |state| state.synced());
        if orders_indirect {
            title_wait(this, true);
        }
    }
}

/// The enhanced barriers `(group count, groups)`: buffer, texture and
/// global barriers with layouts instead of states. Every host use of a
/// title texture (clears, copies) moves its host copy to the state it needs
/// first, so only their ordering matters: one barrier on every shader
/// write (the title's buffer barriers order compute passes).
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    #[cfg(windows)]
    if count > 0
        && crate::barriers::title_enhanced()
        && let Some(list) = host_list_held(this)
        && list.enhanced_list7().is_some()
    {
        list.title_call_barrier();
        let orders_indirect = crate::barriers::title_groups(list, count, groups);
        with_binding(this, |state| state.synced());
        if orders_indirect {
            title_wait(this, true);
        }
        return;
    }
    // The groups are read only where what they say is used: in diagnostics
    // builds, or with `VICTORY_GROUP_WAITS` set. Else every call waits, as
    // before, and nothing of them is looked at.
    #[cfg(windows)]
    let writes = if cfg!(feature = "diagnostics") || group_waits_set() != 0 {
        // SAFETY: the title's groups, for this call.
        unsafe { group_writes(groups, count) }
    } else {
        GroupWrites::Ended
    };
    // Diagnostics: counted by what they say, and left out under
    // `VICTORY_BARRIER_TEST=groups`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if count > 0 {
        use crate::copystat::C;
        crate::copystat::add(C::WaitsForGroups, 1);
        crate::copystat::add(
            match writes {
                GroupWrites::Ended => C::GroupsEndWrites,
                GroupWrites::Begun => C::GroupsBeginWrites,
                GroupWrites::Other => C::GroupsOther,
            },
            1,
        );
        // SAFETY: as above.
        unsafe { group_barriers(groups, count, crate::copystat::group_barrier) };
        if crate::copystat::barrier_test() & 1 != 0 {
            return;
        }
    }
    #[cfg(windows)]
    if count > 0 {
        if crate::host::place::narrow_groups() {
            if !groups.is_null() {
                match pack_barrier_groups(count, groups) {
                    PackedGroups::Skip => {
                        with_state(this, |_, state| state.synced());
                        crate::host::place::NARROW_STATS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    PackedGroups::Narrow(items) => {
                        replay_narrow_barrier_groups(this, items.len(), items.as_ptr());
                        return;
                    }
                    PackedGroups::Global => {
                        crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } else {
                crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            with_state(this, |_, state| state.synced());
            if !crate::host::place::narrow_groups() && !group_waits(writes) {
                return;
            }
            title_wait(this, true);
            if wait_needed(this) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { crate::barstat::rb(&list.list, &[barrier]) };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, count, groups);
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: done when the list has run, as the GPU would. Flag 1 writes the
/// GPU timestamp instead (64-bit form), flag 2 the system timestamp.
extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
    value_written(this, address, u64::from(value));
}
extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    defer_write(this, address, what, 8);
    if let Written::Value(value) = what {
        value_written(this, address, value);
    }
}

/// The title wrote a value at the bottom of the pipe (not a timestamp, not
/// a query result): listed (diagnostics), and with `VICTORY_CUT_WRITES=1`
/// the host list is cut right behind it, so that the value is stored when
/// the card has run the list up to there, as on the console, and not when
/// the whole list has run. Lists of other queues wait for these values
/// (the title: the compute list that builds the depth pyramid
/// waits for one, and the meshlet culling of the same frame reads that
/// pyramid). Off by default: every such write then ends a host list, and
/// each part is a submission of its own.
fn value_written(this: This, address: u64, value: u64) {
    #[cfg(windows)]
    {
        if address == 0 || this.is_null() {
            return;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = value;
        #[cfg(feature = "diagnostics")]
        if let Some(host) = host_list(this) {
            crate::capture::op(std::ptr::from_ref(host) as usize, || {
                format!("WRITE VALUE at {address:#x} value {value:#x}")
            });
        }
    }
    #[cfg(not(windows))]
    let _ = (this, address, value);
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.defer_write(address as *mut u8, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
const METHODS: [(usize, *const ()); 54] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),      // 0x38
    (8, list_type as *const ()),                  // 0x40
    (9, close as *const ()),                      // 0x48
    (10, reset as *const ()),                     // 0x50
    (12, state::draw as *const ()),               // 0x60 instanced
    (13, state::draw_indexed as *const ()),       // 0x68 indexed
    (14, state::dispatch as *const ()),           // 0x70
    (15, copy_buffer_region as *const ()),        // 0x78
    (16, copy_texture_region as *const ()),       // 0x80
    (17, copy_resource as *const ()),             // 0x88
    (19, resolve as *const ()),                   // 0x98
    (20, state::topology as *const ()),           // 0xa0
    (21, state::viewports as *const ()),          // 0xa8
    (22, state::scissors as *const ()),           // 0xb0
    (23, state::blend_factor as *const ()),       // 0xb8
    (24, state::stencil_ref as *const ()),        // 0xc0
    (25, set_pipeline as *const ()),              // 0xc8
    (26, barrier as *const ()),                   // 0xd0
    (32, state::heaps as *const ()),              // 0x100
    (33, ignored_state as *const ()),             // 0x108 compute root signature
    (34, ignored_state as *const ()),             // 0x110 graphics root signature
    (35, state::compute_table as *const ()),      // 0x118
    (36, state::graphics_table as *const ()),     // 0x120
    (37, state::compute_constant as *const ()),   // 0x128
    (38, state::graphics_constant as *const ()),  // 0x130
    (39, state::compute_constants as *const ()),  // 0x138
    (40, state::graphics_constants as *const ()), // 0x140
    (41, state::compute_view as *const ()),       // 0x148 CBV
    (42, state::graphics_view as *const ()),      // 0x150 CBV
    (43, state::compute_view as *const ()),       // 0x158 SRV
    (44, state::graphics_view as *const ()),      // 0x160 SRV
    (45, state::compute_view as *const ()),       // 0x168 UAV
    (46, state::graphics_view as *const ()),      // 0x170 UAV
    (47, state::index_buffer as *const ()),       // 0x178
    (48, state::vertex_buffers as *const ()),     // 0x180
    (50, state::targets as *const ()),            // 0x190
    (51, clear_dsv as *const ()),                 // 0x198
    (52, clear_rtv as *const ()),                 // 0x1a0
    (53, clear_uav_uint as *const ()),            // 0x1a8
    (54, clear_uav_float as *const ()),           // 0x1b0
    (59, execute_indirect as *const ()),          // 0x1d8 indirect
    (60, copy_memory as *const ()),               // 0x1e0
    (68, state::depth_bounds as *const ()),       // 0x220 depth bounds
    (69, write32 as *const ()),                   // 0x228
    (70, write64 as *const ()),                   // 0x230
    (71, wait_value as *const ()),                // 0x238, 32 bits
    (72, wait_value64 as *const ()),              // 0x240, 64 bits
    (73, depth_force_z_order_x as *const ()),     // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),     // 0x298
    (84, copy_resource_x as *const ()),           // 0x2a0
    (124, shading_rate as *const ()),             // 0x3e0 shading rate
    (127, state::dispatch_mesh as *const ()),     // 0x3f8 mesh dispatch
];
/// The rest of [`METHODS`], kept apart only to stay readable.
const MORE_METHODS: [(usize, *const ()); 9] = [
    (28, query_mark as *const ()),             // 0xe0 BeginQuery
    (29, query_mark as *const ()),             // 0xe8 EndQuery
    (30, resolve_queries as *const ()),        // 0xf0
    (78, dispatch_x as *const ()),             // 0x270
    (98, state::dispatch_mesh_x as *const ()), // 0x310
    (99, driver_hint as *const ()),            // 0x318
    // Pipeline syncs at the top and bottom of the pipe, 0x408 and 0x410.
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists have two more methods in the console part of the
/// base list, after the clears (0x198/0x1a0 as before) and before
/// ExecuteIndirect, which moved from 0x1d8 to 0x1e8: every slot from 0x1d8
/// on is two later. First inferred from the title's call shapes, now as
/// the console's `ID3D12GraphicsCommandList8` has it
/// (the test `newer_list_slots_are_where_the_console_puts_them` names each one
/// we fill): ExecuteIndirect 0x1e8, bottom-of-pipe writes 0x238/0x240,
/// waits 0x248/0x250, depth bounds 0x230, `RSSetShadingRate` 0x3f0
/// (`RSSetShadingRateX` 0x400 is not written), syncs 0x418/0x420, ResetX
/// 0x458 (asserts on failure).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

/// Methods only newer titles' lists have. 0x490: the enhanced barrier
/// `Barrier(group count, groups)`, with 16-byte groups `(type, count,
/// barriers)` and 40-byte buffer barriers (title+0x95e0 builds them).
/// 0x470: `OMSetSampleMaskX(quad sample mask)`, from the title's state
/// flush. 0x4a0: `AllocateFromCommandAllocatorX`.
const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, sample_mask_x as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
static LIST_FUNCTIONS: Table<160> = Table(list_table(false));
static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));
const _: () = assert!(object::slots(&LIST_FUNCTIONS) >= object::console_slots::LIST);
const _: () = assert!(object::slots(&NEWER_LIST_FUNCTIONS) >= object::console_slots::LIST);
/// Of lists whose calls are written down.
#[cfg(windows)]
static THIN_FUNCTIONS: Table<160> = Table(thin::table(false));
#[cfg(windows)]
static NEWER_THIN_FUNCTIONS: Table<160> = Table(thin::table(true));
#[cfg(windows)]
const _: () = assert!(object::slots(&THIN_FUNCTIONS) >= object::console_slots::LIST);
#[cfg(windows)]
const _: () = assert!(object::slots(&NEWER_THIN_FUNCTIONS) >= object::console_slots::LIST);

#[cfg(test)]
#[path = "../tests/unit/list.rs"]
mod tests;
