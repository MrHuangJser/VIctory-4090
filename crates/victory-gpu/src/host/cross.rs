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

/// Whether same-list cross-shadow RAW (`writer.buffer -> reader.buffer` inside
/// a single open `HostList`) is forwarded inline on the GPU
/// (`VICTORY_SAME_LIST_SYNC=0` disables; on by default).
pub(super) fn same_list_sync_on() -> bool {
    crate::toggled!("VICTORY_SAME_LIST_SYNC")
}

/// Whether intra-submission and join-boundary cross-shadow RAW hazards are
/// satisfied by splicing a mid-submission `cross_copy` command list instead of
/// splitting into a separate `Host::submit` (`VICTORY_CROSS_SPLICE=0` disables;
/// on by default).
pub(super) fn splice_on() -> bool {
    crate::toggled!("VICTORY_CROSS_SPLICE")
}

/// Whether small (`< 256 KiB`) non-carded conflict scan/copy batches in
/// `stage_noncarded_conflicts` run inline on `victory-submit` instead of waking
/// `victory-wide` across CCDs (`VICTORY_CROSS_SMALL_INLINE=0` disables).
pub(super) fn wide_noncarded_inline_on() -> bool {
    crate::toggled!("VICTORY_CROSS_SMALL_INLINE")
}

/// Pure threshold decision for waking `victory-wide` on `dirty_jobs` in
/// `stage_noncarded_conflicts`.
#[inline]
pub(super) fn should_use_wide_noncarded(jobs: usize, total_bytes: usize, inline_small: bool, min_bytes: usize) -> bool {
    jobs >= 2 && (!inline_small || total_bytes >= min_bytes)
}

/// Returns retail-valid `(SyncBefore, AccessBefore)` for a `mid_cross`
/// `op.writer` Enhanced Buffer Barrier specialized by `write_src` bitmask
/// (`WRITE_SRC_UAV = 1`, `WRITE_SRC_COPY = 2`), avoiding unnecessary ROP/RTV/DSV
/// stalls from `SYNC_ALL`.
#[inline]
pub(super) fn mid_cross_writer_barrier_params(
    src_mask: u8,
) -> (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) {
    use crate::shadow::{WRITE_SRC_COPY, WRITE_SRC_UAV};
    match src_mask & (WRITE_SRC_UAV | WRITE_SRC_COPY) {
        WRITE_SRC_UAV => (
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        ),
        WRITE_SRC_COPY => (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST),
        _ => (
            D3D12_BARRIER_SYNC_ALL_SHADING | D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COMMON,
        ),
    }
}

/// One GPU-to-GPU copy from `writer.buffer` to `reader.buffer` covering title
/// memory `[lo, hi)`.
pub(super) struct CrossOp {
    pub(super) reader: Arc<Shadow>,
    pub(super) writer: Arc<Shadow>,
    pub(super) lo: usize,
    pub(super) hi: usize,
}

/// One mapped transient upload slice (backed by a persistent 32 MiB Resizable
/// BAR `GPU_UPLOAD` VRAM or Write-Back L0 [`RingSlab`] in [`CROSS_RING`], or a
/// standalone SysRAM buffer for >32 MiB spikes). Dropping it automatically
/// releases its ring reservation after the GPU fence completes
/// (`CrossWork::drop`), avoiding per-frame `CreateCommittedResource` stalls and
/// commit fragmentation.
pub(super) struct PooledUpload {
    buffer: ID3D12Resource,
    ptr: *mut u8,
    base_offset: usize,
    #[allow(dead_code)]
    cap: usize,
    on_card: bool,
    ring_ticket: Option<(usize, u64)>,
}

// SAFETY: `ID3D12Resource` is free-threaded COM and `ptr` is its persistent
// mapped upload slice address, accessed exclusively by the owning submission.
unsafe impl Send for PooledUpload {}

impl Drop for PooledUpload {
    fn drop(&mut self) {
        if let Some((slab_idx, ticket)) = self.ring_ticket.take() {
            release_ring_slice(slab_idx, ticket);
        }
    }
}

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
        if !self.uploads.is_empty() {
            super::wait_cross_copied();
        }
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
    prelude: Option<Prelude>,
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

/// Maximum total dirty bytes per submission staged into GPU-ordered
/// `PreUpload` batches (`VICTORY_CROSS_UPLOAD_MAX_MB`, default `64` MiB,
/// clamped to `16..=128` MiB). Batches exceeding [`RING_SLAB_BYTES`] (`32 MiB`)
/// are split cleanly across multiple ring-slab slices so `CROSS_RING` BAR
/// memory absorbs heavy camera-turn spikes without falling back to a full GPU
/// fence wait (`nc_wait`).
fn max_submission_upload_bytes() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let mb = std::env::var("VICTORY_CROSS_UPLOAD_MAX_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(16, 128);
        mb << 20
    })
}

/// Returns the 32-byte-aligned total staging bytes needed for `runs` so every
/// `PreUpload` slice starts on a 32-byte boundary for AVX2 `vmovntdq` WC stores.
#[inline]
fn aligned_upload_runs_bytes(runs: &[(usize, usize)]) -> usize {
    runs.iter().fold(0usize, |acc, &(a, b)| acc.saturating_add(((b - a) + 31) & !31))
}

/// Partitions `sizes` into contiguous `(start, end, batch_bytes)` ranges where
/// each batch fits within `slab_limit` (except a single item larger than
/// `slab_limit`, which forms its own batch).
fn pack_upload_batches(sizes: &[usize], slab_limit: usize) -> Vec<(usize, usize, usize)> {
    let mut batches = Vec::new();
    let mut start = 0usize;
    let mut acc = 0usize;
    for (i, &sz) in sizes.iter().enumerate() {
        if i > start && acc.saturating_add(sz) > slab_limit {
            batches.push((start, i, acc));
            start = i;
            acc = sz;
        } else {
            acc = acc.saturating_add(sz);
        }
    }
    if start < sizes.len() {
        batches.push((start, sizes.len(), acc));
    }
    batches
}

/// Persistent 32 MiB ring slabs (Resizable BAR `GPU_UPLOAD` VRAM when
/// available and within budget, falling back to Write-Back L0 SysRAM)
/// servicing transient non-carded pre-uploads with zero per-frame
/// `CreateCommittedResource` calls and zero PCIe GPU-read stalls on
/// `Xfer:CrossSync`.
const RING_SLAB_BYTES: usize = 32 << 20;
const MAX_RING_SLABS: usize = 4;
const BAR_CROSS_POOL_MOST: u64 = (MAX_RING_SLABS as u64) * (RING_SLAB_BYTES as u64);
static BAR_CROSS_BYTES: AtomicU64 = AtomicU64::new(0);

/// Order 1 & Order 3 BAR / cross-copy diagnostics (swapped in [`log`]):
/// `[0]` trimmed pre-upload bytes actually copied from BAR VRAM slabs,
/// `[1]` trimmed pre-upload bytes actually copied from SysRAM uploads,
/// `[2]` BAR slab allocations attempted in-budget that failed (`mapped_card_buffer_local` -> `None`),
/// `[3]` BAR slab allocations rejected by pool cap or VRAM budget (`cross_bar_room` -> `false`),
/// `[4]` ring-sized uploads that fell back to dedicated SysRAM because all `MAX_RING_SLABS` were full,
/// `[5]` large (`> RING_SLAB_BYTES`) uploads that fell back to dedicated SysRAM,
/// `[6]` `w_bars` overflow fallbacks to `D3D12_GLOBAL_BARRIER` (`> 256` unique buffers),
/// `[7]` raw `CopyBufferRegion` regions before `G5` coalescing,
/// `[8]` emitted `CopyBufferRegion` calls after `G5` coalescing.
static BAR_DIAG: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const BD_PRE_UP_BAR_BYTES: usize = 0;
const BD_PRE_UP_SYSRAM_BYTES: usize = 1;
const BD_BAR_ALLOC_FAIL: usize = 2;
const BD_BAR_BUDGET_REJECT: usize = 3;
const BD_BAR_RING_FULL: usize = 4;
const BD_BAR_LARGE_FALLBACK: usize = 5;
const BD_W_BARS_OVERFLOW: usize = 6;
const BD_COPY_REGIONS_RAW: usize = 7;
const BD_COPY_REGIONS_MERGED: usize = 8;

/// Opt-in `VICTORY_CROSS_COALESCE=1` (`Order 3 / G5`): merges strictly
/// adjacent, physically contiguous `CopyBufferRegion` calls sharing the exact
/// same underlying distinct source and destination `ID3D12Resource` with zero
/// intervening barriers and zero reordering (Codex §B3).
#[inline]
fn cross_coalesce_on() -> bool {
    crate::asked_for!("VICTORY_CROSS_COALESCE")
}

/// One physical `CopyBufferRegion` descriptor (underlying `ID3D12Resource`
/// identities and physical byte offsets including `Shadow::offset()` /
/// `PreUpload::base_offset`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhysicalCopy {
    dst_raw: usize,
    dst_off: u64,
    src_raw: usize,
    src_off: u64,
    len: u64,
}

/// Strictly adjacent, non-reordering physical copy merge check (`Order 3 / G5`):
/// merges `prev` and `next` ONLY when they target the same underlying distinct
/// physical `(dst_raw, src_raw)` resources, are non-empty, have strictly
/// contiguous physical offsets on both sides, and cannot overflow `u64`.
#[inline]
fn try_merge_physical_copy(prev: PhysicalCopy, next: PhysicalCopy) -> Option<PhysicalCopy> {
    if prev.len == 0
        || next.len == 0
        || prev.dst_raw != next.dst_raw
        || prev.src_raw != next.src_raw
        || prev.dst_raw == prev.src_raw
    {
        return None;
    }
    if prev.dst_off.checked_add(prev.len) != Some(next.dst_off)
        || prev.src_off.checked_add(prev.len) != Some(next.src_off)
    {
        return None;
    }
    let merged_len = prev.len.checked_add(next.len)?;
    prev.dst_off.checked_add(merged_len)?;
    prev.src_off.checked_add(merged_len)?;
    Some(PhysicalCopy {
        len: merged_len,
        ..prev
    })
}

/// Zero-allocation in-order `CopyBufferRegion` emitter supporting opt-in `G5`
/// adjacent physical coalescing (`VICTORY_CROSS_COALESCE=1`). Callers MUST
/// call [`flush`] before emitting any barrier or transitioning phases so no
/// coalesced copy can ever cross a barrier or dependency boundary.
struct PhysicalCopyEmitter<'a> {
    coalesce: bool,
    pending: Option<(&'a ID3D12Resource, &'a ID3D12Resource, PhysicalCopy)>,
    raw_regions: u64,
    merged_regions: u64,
}

impl<'a> PhysicalCopyEmitter<'a> {
    #[inline]
    fn new(coalesce: bool) -> Self {
        Self {
            coalesce,
            pending: None,
            raw_regions: 0,
            merged_regions: 0,
        }
    }

    /// # Safety
    /// Same as `ID3D12GraphicsCommandList::CopyBufferRegion`; `dst` and `src`
    /// must remain live until [`flush`] completes.
    #[inline]
    unsafe fn push(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        dst: &'a ID3D12Resource,
        dst_off: u64,
        src: &'a ID3D12Resource,
        src_off: u64,
        len: u64,
    ) {
        self.raw_regions += 1;
        let next = PhysicalCopy {
            dst_raw: dst.as_raw() as usize,
            dst_off,
            src_raw: src.as_raw() as usize,
            src_off,
            len,
        };
        if !self.coalesce {
            // SAFETY: upheld by caller.
            unsafe { list.CopyBufferRegion(dst, dst_off, src, src_off, len) };
            self.merged_regions += 1;
            return;
        }
        if let Some((p_dst, p_src, prev)) = self.pending
            && let Some(merged) = try_merge_physical_copy(prev, next)
        {
            self.pending = Some((p_dst, p_src, merged));
            return;
        }
        // SAFETY: upheld by caller.
        unsafe { self.flush(list) };
        self.pending = Some((dst, src, next));
    }

    /// # Safety
    /// `list` must be open and any pending `dst`/`src` resources live.
    #[inline]
    unsafe fn flush(&mut self, list: &ID3D12GraphicsCommandList) {
        if let Some((dst, src, copy)) = self.pending.take() {
            // SAFETY: upheld by caller.
            unsafe { list.CopyBufferRegion(dst, copy.dst_off, src, copy.src_off, copy.len) };
            self.merged_regions += 1;
        }
    }

    #[inline]
    fn record_stats(&self) {
        if self.raw_regions != 0 {
            BAR_DIAG[BD_COPY_REGIONS_RAW].fetch_add(self.raw_regions, Ordering::Relaxed);
            BAR_DIAG[BD_COPY_REGIONS_MERGED].fetch_add(self.merged_regions, Ordering::Relaxed);
        }
    }
}

/// Whether [`CROSS_RING`] prefers Resizable BAR `D3D12_HEAP_TYPE_GPU_UPLOAD`
/// VRAM slabs (`VICTORY_CROSS_BAR=0` disables; on by default in production so
/// `Xfer:CrossSync` reads pre-uploads at full GDDR6X bandwidth instead of
/// stalling the graphics queue across PCIe).
fn cross_bar_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_CROSS_BAR") {
        Some(v) => v != "0",
        None => !cfg!(test) || crate::residency::shared_is_small(),
    })
}

/// Returns whether allocating `alloc` bytes in Resizable BAR VRAM fits within
/// local VRAM headroom (`< 90%` and `>= 1.5 GiB` reserve on `>= 14 GiB` DXGI
/// budgets, `< 82%` on smaller GPUs).
fn bar_vram_fits(budget: u64, used: u64, alloc: u64) -> bool {
    if budget == 0 {
        return true;
    }
    const FOURTEEN_GIB: u64 = 14 << 30;
    const RESERVE: u64 = 1536 << 20;
    let after = used.saturating_add(alloc);
    if budget >= FOURTEEN_GIB {
        u128::from(after) * 100 < u128::from(budget) * 90 && budget.saturating_sub(after) >= RESERVE
    } else {
        u128::from(after) * 100 < u128::from(budget) * 82
    }
}

/// Returns whether local VRAM is tight enough to evict idle BAR slabs
/// (`>= 92%` or `< 1.25 GiB` free on `>= 14 GiB` budgets, `>= 85%` on smaller
/// GPUs — 2% hysteresis above [`bar_vram_fits`]).
fn bar_vram_tight(budget: u64, used: u64) -> bool {
    if budget == 0 {
        return false;
    }
    const FOURTEEN_GIB: u64 = 14 << 30;
    const TIGHT_RESERVE: u64 = 1280 << 20;
    if budget >= FOURTEEN_GIB {
        u128::from(used) * 100 >= u128::from(budget) * 92 || budget.saturating_sub(used) < TIGHT_RESERVE
    } else {
        u128::from(used) * 100 >= u128::from(budget) * 85
    }
}

fn cross_bar_room(host: &Host, alloc: u64) -> bool {
    if !host.mapped_card_memory() {
        return false;
    }
    if BAR_CROSS_BYTES.load(Ordering::Relaxed).saturating_add(alloc) > BAR_CROSS_POOL_MOST {
        return false;
    }
    host.video_memory()
        .is_none_or(|[budget, used, ..]| bar_vram_fits(budget, used, alloc))
}

/// How many completely idle slabs of a given backing (`on_card` BAR VRAM vs
/// SysRAM) [`trim`] keeps warm to prevent repeated 32 MiB allocation churn
/// when concurrent in-flight submissions transiently span two slabs.
fn slab_keep_target(on_card: bool, critical_commit: bool, vram_tight: bool, small_shared: bool) -> usize {
    if on_card {
        if vram_tight { 0 } else { 2 }
    } else if critical_commit {
        0
    } else if small_shared {
        1
    } else {
        2
    }
}

/// Samples whether local VRAM usage is tight (`>= 85%`), throttled to once per
/// second so per-flight `send::give_back -> cross::trim` never spams DXGI
/// `QueryVideoMemoryInfo` kernel calls.
fn vram_tight_cached() -> bool {
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    static TIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let now = super::now_ms();
    let prev = LAST_MS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) >= 1000
        && LAST_MS
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let tight = crate::host::host()
            .and_then(|h| h.video_memory())
            .is_some_and(|[budget, used, ..]| bar_vram_tight(budget, used));
        TIGHT.store(tight, Ordering::Relaxed);
        return tight;
    }
    TIGHT.load(Ordering::Relaxed)
}

struct RingState {
    cap: usize,
    head: usize,
    tail: usize,
    live: std::collections::VecDeque<(u64, usize, usize, bool)>,
    next_ticket: u64,
}

impl RingState {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            head: 0,
            tail: 0,
            live: std::collections::VecDeque::with_capacity(64),
            next_ticket: 1,
        }
    }

    fn try_alloc(&mut self, aligned_need: usize) -> Option<(usize, u64)> {
        if aligned_need == 0 || aligned_need > self.cap {
            return None;
        }
        let off = if self.live.is_empty() {
            self.head = 0;
            self.tail = 0;
            0
        } else if self.head >= self.tail {
            if self.head + aligned_need <= self.cap {
                self.head
            } else if aligned_need <= self.tail {
                0
            } else {
                return None;
            }
        } else if self.head + aligned_need <= self.tail {
            self.head
        } else {
            return None;
        };
        let ticket = self.next_ticket;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.head = off + aligned_need;
        if self.live.is_empty() {
            self.tail = off;
        }
        self.live.push_back((ticket, off, aligned_need, false));
        Some((off, ticket))
    }

    fn release(&mut self, ticket: u64) {
        if let Some(entry) = self.live.iter_mut().find(|e| e.0 == ticket) {
            entry.3 = true;
        }
        while self.live.front().is_some_and(|e| e.3) {
            self.live.pop_front();
        }
        if let Some(front) = self.live.front() {
            self.tail = front.1;
        } else {
            self.head = 0;
            self.tail = 0;
        }
    }
}

struct RingSlab {
    buffer: ID3D12Resource,
    ptr: *mut u8,
    state: RingState,
    is_wb: bool,
    on_card: bool,
}

impl Drop for RingSlab {
    fn drop(&mut self) {
        if self.on_card {
            BAR_CROSS_BYTES.fetch_sub(self.state.cap as u64, Ordering::Relaxed);
        }
    }
}

// SAFETY: `ID3D12Resource` is free-threaded COM and `ptr` is permanently mapped
// for the slab's lifetime; disjoint `[offset, offset + len)` sub-slices are
// handed out exclusively under the `CROSS_RING` mutex.
unsafe impl Send for RingSlab {}

static CROSS_RING: Mutex<Vec<Option<RingSlab>>> = Mutex::new(Vec::new());

fn release_ring_slice(slab_idx: usize, ticket: u64) {
    let mut ring = CROSS_RING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(slab)) = ring.get_mut(slab_idx) {
        slab.state.release(ticket);
    }
}

/// Fine-grained `nc_copy` breakdown (`VICTORY_PROF_REFRESH=1`):
/// 0: take_pooled_upload ns, 1: copy_mapped ns, 2: commit_dirty_runs ns,
/// 3: slab/fallback allocations, 4: last upload backing (0=WC SysRAM, 1=WB SysRAM, 2=BAR VRAM).
static NC_COPY_PROF: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Breakdown of `non-carded fence waits` triggers (`VICTORY_PROF_REFRESH=1`):
/// 0=writers, 1=cap_a, 2=c_gpu_wr, 3=c_landing, 4=c_noprefront,
/// 5=c_has_run, 6=c_title_alias, 7=c_inplace, 8=c_dirty, 9=alloc_or_defcap,
/// 10=max_shadow_kb, 11=max_dirty_kb.
static NC_WAIT_WHY: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

pub(super) fn nc_copy_prof_take() -> [u64; 5] {
    let mut out = [0u64; 5];
    for (i, slot) in out.iter_mut().enumerate().take(4) {
        *slot = NC_COPY_PROF[i].swap(0, Ordering::Relaxed);
    }
    out[4] = NC_COPY_PROF[4].load(Ordering::Relaxed);
    out
}

fn take_pooled_upload(host: &Host, need: usize) -> Option<PooledUpload> {
    let aligned = need.max(256).next_multiple_of(256);
    if aligned <= RING_SLAB_BYTES {
        {
            let mut ring = CROSS_RING.lock().unwrap_or_else(|e| e.into_inner());
            for (slab_idx, slot) in ring.iter_mut().enumerate() {
                if let Some(slab) = slot
                    && let Some((off, ticket)) = slab.state.try_alloc(aligned)
                {
                    if crate::watch::prof_refresh() {
                        let mode = if slab.on_card { 2 } else { u64::from(slab.is_wb) };
                        NC_COPY_PROF[4].store(mode, Ordering::Relaxed);
                    }
                    // SAFETY: `off + aligned <= slab.state.cap`, within persistent mapping.
                    let ptr = unsafe { slab.ptr.add(off) };
                    return Some(PooledUpload {
                        buffer: slab.buffer.clone(),
                        ptr,
                        base_offset: off,
                        cap: aligned,
                        on_card: slab.on_card,
                        ring_ticket: Some((slab_idx, ticket)),
                    });
                }
            }
        }
        // No existing slab has room: allocate a new persistent 32 MiB slab
        // (BAR `GPU_UPLOAD` VRAM first when in budget, else WB L0 SysRAM, up
        // to `MAX_RING_SLABS`) outside the lock, then install and claim.
        let can_add = {
            let ring = CROSS_RING.lock().unwrap_or_else(|e| e.into_inner());
            ring.iter().filter(|s| s.is_some()).count() < MAX_RING_SLABS
        };
        let made_slab = if can_add {
            if cross_bar_on() && host.mapped_card_memory() {
                if cross_bar_room(host, RING_SLAB_BYTES as u64) {
                    if let Some((buffer, ptr)) = host.mapped_card_buffer_local(RING_SLAB_BYTES as u64, false) {
                        BAR_CROSS_BYTES.fetch_add(RING_SLAB_BYTES as u64, Ordering::Relaxed);
                        name(&buffer, || "cross-shadow pre-upload ring (BAR 32 MiB)".into());
                        Some((buffer, ptr, false, true))
                    } else {
                        BAR_DIAG[BD_BAR_ALLOC_FAIL].fetch_add(1, Ordering::Relaxed);
                        host.upload_buffer_maybe_wb(RING_SLAB_BYTES as u64, true)
                            .map(|(buffer, ptr, is_wb)| (buffer, ptr, is_wb, false))
                    }
                } else {
                    BAR_DIAG[BD_BAR_BUDGET_REJECT].fetch_add(1, Ordering::Relaxed);
                    host.upload_buffer_maybe_wb(RING_SLAB_BYTES as u64, true)
                        .map(|(buffer, ptr, is_wb)| (buffer, ptr, is_wb, false))
                }
            } else {
                host.upload_buffer_maybe_wb(RING_SLAB_BYTES as u64, true)
                    .map(|(buffer, ptr, is_wb)| (buffer, ptr, is_wb, false))
            }
        } else {
            BAR_DIAG[BD_BAR_RING_FULL].fetch_add(1, Ordering::Relaxed);
            None
        };
        if let Some((buffer, ptr, is_wb, on_card)) = made_slab {
            if crate::watch::prof_refresh() {
                NC_COPY_PROF[3].fetch_add(1, Ordering::Relaxed);
                let mode = if on_card { 2 } else { u64::from(is_wb) };
                NC_COPY_PROF[4].store(mode, Ordering::Relaxed);
            }
            let mut slab = RingSlab {
                buffer,
                ptr,
                state: RingState::new(RING_SLAB_BYTES),
                is_wb,
                on_card,
            };
            let (off, ticket) = slab.state.try_alloc(aligned)?;
            let slice_buf = slab.buffer.clone();
            // SAFETY: `off + aligned <= slab.state.cap`.
            let slice_ptr = unsafe { slab.ptr.add(off) };
            let slab_idx = {
                let mut ring = CROSS_RING.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = ring.iter().position(|s| s.is_none()) {
                    ring[pos] = Some(slab);
                    pos
                } else {
                    let pos = ring.len();
                    ring.push(Some(slab));
                    pos
                }
            };
            return Some(PooledUpload {
                buffer: slice_buf,
                ptr: slice_ptr,
                base_offset: off,
                cap: aligned,
                on_card,
                ring_ticket: Some((slab_idx, ticket)),
            });
        }
    } else {
        BAR_DIAG[BD_BAR_LARGE_FALLBACK].fetch_add(1, Ordering::Relaxed);
    }
    let cap = aligned.next_power_of_two().max(64 << 10);
    let (buffer, ptr, is_wb) = host.upload_buffer_maybe_wb(cap as u64, true)?;
    if crate::watch::prof_refresh() {
        NC_COPY_PROF[3].fetch_add(1, Ordering::Relaxed);
        NC_COPY_PROF[4].store(u64::from(is_wb), Ordering::Relaxed);
    }
    Some(PooledUpload {
        buffer,
        ptr,
        base_offset: 0,
        cap,
        on_card: false,
        ring_ticket: None,
    })
}

fn return_pooled_uploads(uploads: Vec<PooledUpload>) {
    drop(uploads);
}

/// Drops completely idle surplus ring slabs under host commit or VRAM pressure
/// while keeping the hot 2-slab working set warm to avoid per-flight allocation
/// churn.
pub(super) fn trim() {
    let critical = crate::residency::critical_commit();
    let small_shared = crate::residency::shared_is_small();
    let vram_tight = if BAR_CROSS_BYTES.load(Ordering::Relaxed) > 0 {
        vram_tight_cached()
    } else {
        false
    };
    let keep_bar = slab_keep_target(true, critical, vram_tight, small_shared);
    let keep_sys = slab_keep_target(false, critical, vram_tight, small_shared);
    let mut evicted = Vec::new();
    {
        let mut ring = CROSS_RING.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept_bar = 0usize;
        let mut kept_sys = 0usize;
        for slot in ring.iter_mut() {
            if let Some(slab) = slot {
                let (kept, limit) = if slab.on_card {
                    (&mut kept_bar, keep_bar)
                } else {
                    (&mut kept_sys, keep_sys)
                };
                if !slab.state.live.is_empty() {
                    *kept += 1;
                } else if *kept >= limit {
                    evicted.push(slot.take());
                } else {
                    *kept += 1;
                }
            }
        }
    }
    drop(evicted);
}

/// Since the last frame-rate line:
/// `[0]` GPU copy ops, `[1]` total bytes copied (`uploads + ops`), `[2]` submissions with cross_copy,
/// `[3]` fallback waits, `[4]` non-carded fence waits, `[5]` carded reader rehashes,
/// `[6]` non-carded GPU pre-uploads avoiding CPU fence waits,
/// `[7]` non-`Back` (`WriteEvent::Other`) overlap waits,
/// `[8]` submission joins blocked for cross-shadow RAW (`joinable`),
/// `[9]` intra-submission cross-list cross-shadow RAW overlaps still observed,
/// `[10]` same-list cross-shadow RAW overlaps (`Step::GpuWrite(A)` then `Step::Refresh(B)`),
/// `[11]` intra-submission splits performed by `cut_for_intra_raw`,
/// `[12]` inline same-list cross-shadow GPU copy ops recorded,
/// `[13]` inline same-list cross-shadow GPU copy bytes recorded,
/// `[14]` non-carded GPU pre-upload bytes copied in `cross_copy`,
/// `[15]` intra-submission cuts avoided by `VICTORY_CROSS_SPLICE`,
/// `[16]` mid-submission `mid_cross` batches planned.
static STATS: [AtomicU64; 17] = [const { AtomicU64::new(0) }; 17];

pub(super) fn note_fallback_wait() {
    STATS[3].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn note_other_wait() {
    STATS[7].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn note_noncarded_wait() {
    STATS[4].fetch_add(1, Ordering::Relaxed);
}

pub(super) fn note_join_cross_raw() {
    STATS[8].fetch_add(1, Ordering::Relaxed);
}

/// Returns the earliest list index `cut` (`1 <= cut < runs.len()`) where
/// `runs[cut]` refreshes a shadow overlapping an earlier list's write through
/// a *different* shadow (`Step::GpuWrite(writer)` with `!Arc::ptr_eq(writer, reader)`)
/// or through a non-shadow write (`deferred.writes`/`backs`/`texture_backs`/placed copy).
///
/// When [`splice_on`] is enabled, shadow-to-shadow RAW overlaps where the reader
/// is not `in_place`, has no pending flight writes, and is not itself GPU-written
/// anywhere in `runs` are left unsliced and satisfied by [`plan_mid_cross`]
/// splicing a mid-submission `cross_copy` command list right before `cut`.
/// Visits a single `Deferred` without ever holding more than one `HostList`
/// mutex simultaneously (so duplicate list pointers in `runs` can never
/// self-deadlock).
trait DeferredItem {
    fn with_deferred<R>(&self, f: impl FnOnce(&Deferred) -> R) -> R;
}

impl DeferredItem for &HostList {
    #[inline]
    fn with_deferred<R>(&self, f: impl FnOnce(&Deferred) -> R) -> R {
        let def = self.deferred();
        f(&def)
    }
}

#[cfg(test)]
impl DeferredItem for &Deferred {
    #[inline]
    fn with_deferred<R>(&self, f: impl FnOnce(&Deferred) -> R) -> R {
        f(self)
    }
}

pub(super) fn cut_for_intra_raw(runs: &[&HostList]) -> Option<usize> {
    if !on() || runs.len() < 2 {
        return None;
    }
    cut_for_intra_raw_items(runs, splice_on())
}

#[cfg(test)]
fn cut_for_intra_raw_defs(defs: &[&Deferred], splice: bool) -> Option<usize> {
    cut_for_intra_raw_items(defs, splice)
}

fn collect_all_written_ranges<T: DeferredItem>(items: &[T]) -> Vec<(usize, usize, usize)> {
    let mut all_written_ranges: Vec<(usize, usize, usize)> = Vec::new();
    for item in items {
        item.with_deferred(|def| {
            if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                for &(w_ptr, lo, hi) in &summary.gpu_write_ranges {
                    if w_ptr != 0 && lo < hi {
                        all_written_ranges.push((w_ptr, lo, hi));
                    }
                }
            } else {
                for step in &def.copies {
                    if let Step::GpuWrite(shadow, at, len) | Step::GpuWriteResident(shadow, at, len) = step
                        && *len > 0
                    {
                        let (s_start, s_len) = shadow.span();
                        let lo = (*at).max(s_start as usize);
                        let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                        if lo < hi {
                            all_written_ranges.push((Arc::as_ptr(shadow) as usize, lo, hi));
                        }
                    }
                }
            }
        });
    }
    all_written_ranges
}

fn cut_for_intra_raw_items<T: DeferredItem>(items: &[T], splice: bool) -> Option<usize> {
    if items.len() < 2 {
        return None;
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CutCheck {
        Keep,
        Cut,
        NeedAllWritten,
    }
    // W10-2: Build `all_written_ranges` lazily on the first `shadow_hit`
    // (dropping `item`'s lock first via `CutCheck::NeedAllWritten` -> zero
    // nested locks), eliminating Pass 1 (~150 list locks/f) on ~90% of submissions.
    let mut all_written_ranges: Option<Vec<(usize, usize, usize)>> = None;
    let mut written: Vec<(usize, usize, usize)> = Vec::new();
    let mut min_w = usize::MAX;
    let mut max_w = 0usize;
    let mut spliced_any = false;
    for (idx, item) in items.iter().enumerate() {
        loop {
            let status = item.with_deferred(|def| -> CutCheck {
                if idx > 0 && !written.is_empty() {
                    let all_w_ref = all_written_ranges.as_deref();
                    let must_cut_span = |shadow: &Arc<Shadow>, from: usize, to: usize, spliced_any: &mut bool| -> CutCheck {
                        if to <= min_w || from >= max_w {
                            return CutCheck::Keep;
                        }
                        let (r_start, r_len) = shadow.span();
                        let lo = from.max(r_start as usize);
                        let hi = to.min((r_start + r_len) as usize);
                        if lo >= hi {
                            return CutCheck::Keep;
                        }
                        let r_ptr = Arc::as_ptr(shadow) as usize;
                        let mut shadow_hit = false;
                        for &(w_ptr, a, b) in &written {
                            if a < hi && b > lo {
                                if w_ptr == 0 {
                                    return CutCheck::Cut;
                                }
                                if w_ptr != r_ptr {
                                    shadow_hit = true;
                                }
                            }
                        }
                        if !shadow_hit {
                            return CutCheck::Keep;
                        }
                        if !splice || shadow.in_place() || shadow.writes_pending_in(lo, hi) {
                            return CutCheck::Cut;
                        }
                        let Some(all_w) = all_w_ref else {
                            return CutCheck::NeedAllWritten;
                        };
                        let (check_lo, check_hi) = if shadow.carded() {
                            let start = r_start as usize;
                            let rel_lo = lo.saturating_sub(start) / PIECE * PIECE;
                            let rel_hi = hi.saturating_sub(start).next_multiple_of(PIECE);
                            (start.saturating_add(rel_lo), start.saturating_add(rel_hi))
                        } else {
                            (lo, hi)
                        };
                        if all_w
                            .iter()
                            .any(|&(ptr, a, b)| ptr == r_ptr && a < check_hi && b > check_lo)
                        {
                            return CutCheck::Cut;
                        }
                        *spliced_any = true;
                        CutCheck::Keep
                    };
                    if let Some((_, cb)) = &def.coming_bundle {
                        for (shadow, from, to, _) in &cb.spans {
                            let c = must_cut_span(shadow, *from, *to, &mut spliced_any);
                            if c != CutCheck::Keep {
                                return c;
                            }
                        }
                    }
                    if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                        let (sb_min, sb_max) = summary.span_bounds;
                        if sb_max > min_w && sb_min < max_w {
                            for (shadow, from, to, ..) in &summary.spans {
                                let c = must_cut_span(shadow, *from, *to, &mut spliced_any);
                                if c != CutCheck::Keep {
                                    return c;
                                }
                            }
                        }
                    } else {
                        for step in &def.copies {
                            if let Step::Refresh(shadow, at, len) = step
                                && *len > 0
                            {
                                let c = must_cut_span(shadow, *at, at.saturating_add(*len), &mut spliced_any);
                                if c != CutCheck::Keep {
                                    return c;
                                }
                            }
                        }
                    }
                }
                // Record this list's writes for subsequent lists, coalescing
                // overlapping ranges of the same writer to keep `written` compact.
                let mut push_w = |w_ptr: usize, lo: usize, hi: usize| {
                    if lo >= hi {
                        return;
                    }
                    min_w = min_w.min(lo);
                    max_w = max_w.max(hi);
                    for entry in &mut written {
                        if entry.0 == w_ptr && entry.1 <= hi && lo <= entry.2 {
                            entry.1 = entry.1.min(lo);
                            entry.2 = entry.2.max(hi);
                            return;
                        }
                    }
                    written.push((w_ptr, lo, hi));
                };
                for &(at, _, bytes) in &def.writes {
                    if bytes > 0 {
                        push_w(0, at, at.saturating_add(bytes));
                    }
                }
                for &(_, at, [row, rows, pitch]) in &def.backs {
                    let len = rows.saturating_sub(1) * pitch + row;
                    if len > 0 {
                        push_w(0, at, at.saturating_add(len));
                    }
                }
                for tb in &def.texture_backs {
                    let (lo, hi) = tb.range();
                    push_w(0, lo, hi);
                }
                if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                    if splice && !summary.gpu_write_ranges.is_empty() {
                        // Check `shadow.in_place()` so an `in_place` writer forces
                        // `w_ptr == 0` -> fallback cut (matching `plan_mid_cross`),
                        // iterating only `summary.non_refresh` (~99% fewer steps).
                        for &si in &summary.non_refresh {
                            if let Step::GpuWrite(shadow, at, len) | Step::GpuWriteResident(shadow, at, len) =
                                &def.copies[si as usize]
                                && *len > 0
                            {
                                let (s_start, s_len) = shadow.span();
                                let lo = (*at).max(s_start as usize);
                                let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                                let w_ptr = if shadow.in_place() { 0 } else { Arc::as_ptr(shadow) as usize };
                                push_w(w_ptr, lo, hi);
                            }
                        }
                    } else {
                        for &(w_ptr, lo, hi) in &summary.gpu_write_ranges {
                            push_w(w_ptr, lo, hi);
                        }
                    }
                    for &(lo, hi) in &summary.placed_write_ranges {
                        push_w(0, lo, hi);
                    }
                } else {
                    for step in &def.copies {
                        match step {
                            Step::GpuWrite(shadow, at, len) | Step::GpuWriteResident(shadow, at, len) if *len > 0 => {
                                let (s_start, s_len) = shadow.span();
                                let lo = (*at).max(s_start as usize);
                                let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                                let w_ptr = if splice && shadow.in_place() {
                                    0
                                } else {
                                    Arc::as_ptr(shadow) as usize
                                };
                                push_w(w_ptr, lo, hi);
                            }
                            Step::Placed(p) if p.len > 0 => {
                                push_w(0, p.dst, p.dst.saturating_add(p.len));
                            }
                            _ => {}
                        }
                    }
                }
                CutCheck::Keep
            });
            match status {
                CutCheck::Keep => break,
                CutCheck::Cut => {
                    STATS[11].fetch_add(1, Ordering::Relaxed);
                    return Some(idx);
                }
                CutCheck::NeedAllWritten => {
                    all_written_ranges = Some(collect_all_written_ranges(items));
                }
            }
        }
    }
    if spliced_any {
        STATS[15].fetch_add(1, Ordering::Relaxed);
    }
    None
}

/// Plans mid-submission cross-shadow GPU copy batches `(before_run_idx, ops)`
/// for intra-submission RAW hazards left unsliced by [`cut_for_intra_raw`] or
/// joined across `join_cross_raw` by `flight::joinable`.
///
/// Returned entries are strictly sorted in ascending `before_run_idx` order;
/// callers splice them into `lists` in reverse (descending) order so earlier
/// `firsts` indices stay valid.
pub(super) fn plan_mid_cross(runs: &[&HostList]) -> Vec<(usize, Vec<CrossOp>)> {
    if !on() || !splice_on() || runs.len() < 2 {
        return Vec::new();
    }
    plan_mid_cross_items(runs)
}

#[cfg(test)]
fn plan_mid_cross_defs(defs: &[&Deferred]) -> Vec<(usize, Vec<CrossOp>)> {
    plan_mid_cross_items(defs)
}

fn plan_mid_cross_items<T: DeferredItem>(items: &[T]) -> Vec<(usize, Vec<CrossOp>)> {
    if items.len() < 2 {
        return Vec::new();
    }
    let mut writer_shadows: Vec<Arc<Shadow>> = Vec::new();
    let mut writer_map: std::collections::HashMap<usize, usize, std::hash::BuildHasherDefault<AddressHash>> =
        std::collections::HashMap::with_capacity_and_hasher(16, Default::default());
    let mut events: Vec<(WriteEvent<usize>, usize, usize)> = Vec::new();
    let mut latest: Vec<(usize, usize, usize, Option<usize>)> = Vec::new();
    let mut dirty_events = false;
    // `(r_ptr, w_ptr, lo, hi)` spans already copied by an earlier `mid_cross`
    // batch with no intervening write to `[lo, hi)`.
    let mut synced: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut out: Vec<(usize, Vec<CrossOp>)> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        item.with_deferred(|def| {
            if idx > 0 && !events.is_empty() {
                if dirty_events {
                    latest = resolve_latest_writers(&events);
                    dirty_events = false;
                }
                if !latest.is_empty() {
                    let latest_min = latest[0].0;
                    let latest_max = latest[latest.len() - 1].1;
                    let mut ops: Vec<CrossOp> = Vec::new();
                    let mut check_reader = |reader: &Arc<Shadow>, r_from: usize, r_to: usize| {
                        if r_from >= r_to || r_to <= latest_min || r_from >= latest_max || reader.in_place() {
                            return;
                        }
                        let p = latest.partition_point(|s| s.1 <= r_from);
                        if p == latest.len() || latest[p].0 >= r_to {
                            return;
                        }
                        let r_ptr = Arc::as_ptr(reader) as usize;
                        if latest[p].2 == r_ptr && (p + 1 == latest.len() || latest[p + 1].0 >= r_to) {
                            return;
                        }
                        let (r_start, r_size) = reader.span();
                        let from = r_from.max(r_start as usize);
                        let to = r_to.min((r_start + r_size) as usize);
                        if from >= to || to <= latest_min || from >= latest_max {
                            return;
                        }
                        for (writer_opt, lo, hi) in query_latest_writers(&latest[p..], r_ptr, from, to) {
                            let Some(&w_idx) = writer_opt else {
                                continue;
                            };
                            let writer = &writer_shadows[w_idx];
                            if writer.in_place() {
                                continue;
                            }
                            let (w_start, w_size) = writer.span();
                            let lo = lo.max(w_start as usize);
                            let hi = hi.min((w_start + w_size) as usize);
                            if lo >= hi {
                                continue;
                            }
                            let w_ptr = Arc::as_ptr(writer) as usize;
                            if synced
                                .iter()
                                .any(|&(sr, sw, sa, sb)| sr == r_ptr && sw == w_ptr && sa <= lo && hi <= sb)
                            {
                                continue;
                            }
                            // Coalesce overlapping/adjacent ops for the same `(reader, writer)`.
                            if let Some(prev) = ops.iter_mut().find(|op| {
                                Arc::ptr_eq(&op.reader, reader)
                                    && Arc::ptr_eq(&op.writer, writer)
                                    && op.lo <= hi
                                    && lo <= op.hi
                            }) {
                                prev.lo = prev.lo.min(lo);
                                prev.hi = prev.hi.max(hi);
                            } else {
                                ops.push(CrossOp {
                                    reader: reader.clone(),
                                    writer: writer.clone(),
                                    lo,
                                    hi,
                                });
                            }
                        }
                    };
                    if let Some((_, cb)) = &def.coming_bundle {
                        for (shadow, from, to, _) in &cb.spans {
                            check_reader(shadow, *from, *to);
                        }
                    }
                    if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                        let (sb_min, sb_max) = summary.span_bounds;
                        if sb_max > latest_min && sb_min < latest_max {
                            for (shadow, from, to, ..) in &summary.spans {
                                check_reader(shadow, *from, *to);
                            }
                        }
                    } else {
                        for step in &def.copies {
                            if let Step::Refresh(shadow, at, len) = step
                                && *len > 0
                            {
                                check_reader(shadow, *at, at.saturating_add(*len));
                            }
                        }
                    }
                    if !ops.is_empty() {
                        for op in &ops {
                            let r_ptr = Arc::as_ptr(&op.reader) as usize;
                            let w_ptr = Arc::as_ptr(&op.writer) as usize;
                            synced.push((r_ptr, w_ptr, op.lo, op.hi));
                        }
                        out.push((idx, ops));
                    }
                }
            }
            // Record this list's GPU writes for subsequent lists and invalidate any
            // cached `synced` ranges that overlap them.
            let mut record_write = |shadow: &Arc<Shadow>, at: usize, len: usize| {
                if len == 0 || shadow.in_place() {
                    return;
                }
                let (s_start, s_len) = shadow.span();
                let lo = at.max(s_start as usize);
                let hi = at.saturating_add(len).min((s_start + s_len) as usize);
                if lo >= hi {
                    return;
                }
                let ptr = Arc::as_ptr(shadow) as usize;
                let w_idx = *writer_map.entry(ptr).or_insert_with(|| {
                    let i = writer_shadows.len();
                    writer_shadows.push(shadow.clone());
                    i
                });
                events.push((WriteEvent::Back(ptr, w_idx), lo, hi));
                dirty_events = true;
                if !synced.is_empty() {
                    synced.retain(|&(_, _, sa, sb)| sb <= lo || sa >= hi);
                }
            };
            if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                if !summary.gpu_write_ranges.is_empty() {
                    for &si in &summary.non_refresh {
                        if let Step::GpuWrite(shadow, at, len) | Step::GpuWriteResident(shadow, at, len) =
                            &def.copies[si as usize]
                        {
                            record_write(shadow, *at, *len);
                        }
                    }
                }
            } else {
                for step in &def.copies {
                    if let Step::GpuWrite(shadow, at, len) | Step::GpuWriteResident(shadow, at, len) = step {
                        record_write(shadow, *at, *len);
                    }
                }
            }
        });
    }
    if !out.is_empty() {
        STATS[16].fetch_add(out.len() as u64, Ordering::Relaxed);
    }
    out
}

/// Checks whether a single submitted batch still contains cross-list or
/// same-list cross-shadow RAW (`Step::GpuWrite(writer)` followed by
/// `Step::Refresh(reader)` with `!Arc::ptr_eq(writer, reader)`), recording
/// counts in `STATS[9]` / `STATS[10]` for diagnostics.
pub(super) fn check_intra_raw(runs: &[&HostList]) {
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
    }
    #[cfg(feature = "diagnostics")]
    {
    if !on() {
        return;
    }
    let mut written: Vec<(usize, usize, usize)> = Vec::new();
    let mut min_w = usize::MAX;
    let mut max_w = 0usize;
    let mut cross_list_hits = 0u64;
    let mut same_list_hits = 0u64;
    for list in runs {
        let def = list.deferred();
        if !written.is_empty() {
            if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                for &(ref shadow, from, to, ..) in &summary.spans {
                    if to <= min_w || from >= max_w {
                        continue;
                    }
                    let r_ptr = Arc::as_ptr(shadow) as usize;
                    if written.iter().any(|&(w_ptr, a, b)| w_ptr != r_ptr && a < to && b > from) {
                        cross_list_hits += 1;
                    }
                }
            } else {
                for step in &def.copies {
                    if let Step::Refresh(shadow, at, len) = step
                        && *len > 0
                    {
                        let from = *at;
                        let to = from.saturating_add(*len);
                        if to <= min_w || from >= max_w {
                            continue;
                        }
                        let r_ptr = Arc::as_ptr(shadow) as usize;
                        if written.iter().any(|&(w_ptr, a, b)| w_ptr != r_ptr && a < to && b > from) {
                            cross_list_hits += 1;
                        }
                    }
                }
            }
        }
        let has_writes = def
            .summary
            .as_ref()
            .filter(|s| s.copies_len == def.copies.len())
            .is_none_or(|s| !s.gpu_writes.is_empty() || !s.gpu_write_ranges.is_empty());
        if !has_writes {
            continue;
        }
        let mut local_w: Vec<(usize, usize, usize)> = Vec::new();
        let mut l_min = usize::MAX;
        let mut l_max = 0usize;
        for step in &def.copies {
            match step {
                Step::GpuWrite(shadow, at, len) | Step::GpuWriteResident(shadow, at, len) if *len > 0 => {
                    let (s_start, s_len) = shadow.span();
                    let lo = (*at).max(s_start as usize);
                    let hi = at.saturating_add(*len).min((s_start + s_len) as usize);
                    if lo < hi {
                        let ptr = Arc::as_ptr(shadow) as usize;
                        min_w = min_w.min(lo);
                        max_w = max_w.max(hi);
                        written.push((ptr, lo, hi));
                        l_min = l_min.min(lo);
                        l_max = l_max.max(hi);
                        local_w.push((ptr, lo, hi));
                    }
                }
                Step::Refresh(shadow, at, len) if *len > 0 && !local_w.is_empty() => {
                    let (r_start, r_len) = shadow.span();
                    let lo = (*at).max(r_start as usize);
                    let hi = at.saturating_add(*len).min((r_start + r_len) as usize);
                    if lo < hi && hi > l_min && lo < l_max {
                        let r_ptr = Arc::as_ptr(shadow) as usize;
                        if local_w.iter().any(|&(w_ptr, a, b)| w_ptr != r_ptr && a < hi && b > lo) {
                            same_list_hits += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if cross_list_hits > 0 {
        STATS[9].fetch_add(cross_list_hits, Ordering::Relaxed);
    }
    if same_list_hits > 0 {
        STATS[10].fetch_add(same_list_hits, Ordering::Relaxed);
    }
    }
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
        if merge_end == merge_start + 1 {
            covered[merge_start] = (new_lo, new_hi);
        } else if merge_end == merge_start {
            covered.insert(merge_start, (new_lo, new_hi));
        } else {
            covered[merge_start] = (new_lo, new_hi);
            covered.drain(merge_start + 1..merge_end);
        }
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

/// Pure interval resolver for same-list cross-shadow RAW writes: given
/// chronological `(writer_id, payload, lo, hi, seq)` writes already committed
/// to the open command list, returns disjoint `(payload, lo, hi, seq)` segments
/// inside `[r_from, r_to)` whose latest writer is a *different* shadow
/// (`writer_id != reader_id`). Writes by `reader_id` itself supersede earlier
/// writers on their sub-ranges so stale copies never overwrite reader's own
/// newer GPU output.
fn resolve_same_list_overlaps<T: Clone>(
    reader_id: usize,
    r_from: usize,
    r_to: usize,
    writes: &[(usize, T, usize, usize, u64)],
) -> Vec<(T, usize, usize, u64)> {
    if r_from >= r_to || writes.is_empty() {
        return Vec::new();
    }
    let has_other = writes
        .iter()
        .any(|(wid, _, a, b, _)| *wid != reader_id && *a < r_to && *b > r_from);
    if !has_other {
        return Vec::new();
    }
    let mut events: Vec<(WriteEvent<(T, u64)>, usize, usize)> = Vec::new();
    for (wid, payload, a, b, seq) in writes {
        let lo = (*a).max(r_from);
        let hi = (*b).min(r_to);
        if lo < hi {
            events.push((WriteEvent::Back(*wid, (payload.clone(), *seq)), lo, hi));
        }
    }
    let latest = resolve_latest_writers(&events);
    query_latest_writers(&latest, reader_id, r_from, r_to)
        .filter_map(|(payload, lo, hi)| payload.map(|(p, seq)| (p.clone(), lo, hi, *seq)))
        .collect()
}

/// Resolves chronological in-list writes overlapping `reader`'s `[r_from, r_to)`
/// into disjoint `(writer_shadow, lo, hi, seq)` copies from different shadows.
pub(super) fn resolve_same_list_writes(
    reader_id: usize,
    r_from: usize,
    r_to: usize,
    writes: &[(Arc<Shadow>, usize, usize, u64)],
) -> Vec<(Arc<Shadow>, usize, usize, u64)> {
    if r_from >= r_to || writes.is_empty() {
        return Vec::new();
    }
    let has_other = writes.iter().any(|(w, a, b, _)| {
        Arc::as_ptr(w) as usize != reader_id && *a < r_to && *b > r_from
    });
    if !has_other {
        return Vec::new();
    }
    let indexed: Vec<(usize, usize, usize, usize, u64)> = writes
        .iter()
        .enumerate()
        .filter_map(|(idx, (w, a, b, seq))| {
            let lo = (*a).max(r_from);
            let hi = (*b).min(r_to);
            (lo < hi).then_some((Arc::as_ptr(w) as usize, idx, lo, hi, *seq))
        })
        .collect();
    resolve_same_list_overlaps(reader_id, r_from, r_to, &indexed)
        .into_iter()
        .map(|(idx, lo, hi, seq)| (writes[idx].0.clone(), lo, hi, seq))
        .collect()
}

/// Records inline GPU-to-GPU buffer copies inside the currently open `list`
/// from earlier in-list writers into `reader.buffer`, bracketed by Enhanced
/// `D3D12_BUFFER_BARRIER`s (or global `Aliasing` + `UAV` barriers under legacy
/// barrier mode). Must be called **without** holding `list.deferred` lock.
pub(super) fn record_same_list_sync(
    list: &HostList,
    reader: &Arc<Shadow>,
    copies: &[(Arc<Shadow>, usize, usize, u64)],
) -> (u64, u64) {
    if copies.is_empty() || reader.in_place() || !reader.is_backed() {
        return (0, 0);
    }
    let r_raw = reader.buffer.as_raw() as usize;
    let r_width = reader.width();
    let mut valid: Vec<(&Arc<Shadow>, u64, u64, u64, usize, usize)> = Vec::with_capacity(copies.len());
    for (writer, lo, hi, _) in copies {
        if writer.in_place() || !writer.is_backed() || *lo >= *hi {
            continue;
        }
        if Arc::ptr_eq(writer, reader) || writer.buffer.as_raw() as usize == r_raw {
            continue;
        }
        let w_off = writer.offset(*lo as u64);
        let r_off = reader.offset(*lo as u64);
        let want = (*hi - *lo) as u64;
        let max_len = writer.width().saturating_sub(w_off).min(r_width.saturating_sub(r_off));
        let len = want.min(max_len);
        if len == 0 {
            continue;
        }
        valid.push((writer, r_off, w_off, len, *lo, *lo + len as usize));
    }
    if valid.is_empty() {
        return (0, 0);
    }
    // Collect unique writer resources for pre/post barriers.
    let mut unique_writers: Vec<&ID3D12Resource> = Vec::with_capacity(valid.len());
    for &(writer, ..) in &valid {
        let raw = writer.buffer.as_raw() as usize;
        if !unique_writers.iter().any(|r| r.as_raw() as usize == raw) {
            unique_writers.push(&writer.buffer);
        }
    }
    let mut bytes_copied = 0u64;
    let coalesce = cross_coalesce_on();
    let _cm_span = crate::cardmeter::NamedSpanGuard::begin(&list.list, "xfer_cross_sync");
    if let Some(list7) = list.enhanced_list7() {
        let make_barrier = |res: &ID3D12Resource,
                            sb: D3D12_BARRIER_SYNC,
                            sa: D3D12_BARRIER_SYNC,
                            ab: D3D12_BARRIER_ACCESS,
                            aa: D3D12_BARRIER_ACCESS| {
            D3D12_BUFFER_BARRIER {
                SyncBefore: sb,
                SyncAfter: sa,
                AccessBefore: ab,
                AccessAfter: aa,
                pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                Offset: 0,
                Size: u64::MAX,
            }
        };
        let drop_barriers = |bs: &mut [D3D12_BUFFER_BARRIER]| {
            for b in bs {
                // SAFETY: each entry owns one cloned `ID3D12Resource` from `make_barrier`.
                unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
            }
        };
        let exact_acc = super::place::narrow_access();
        let sync_all = if exact_acc {
            if list.is_compute {
                super::place::BUF_SYNC_COMPUTE_ALL
            } else {
                super::place::BUF_SYNC_ALL
            }
        } else {
            D3D12_BARRIER_SYNC_ALL
        };
        let sync_writers = if exact_acc {
            if list.is_compute {
                super::place::BUF_SYNC_COMPUTE_WRITERS
            } else {
                super::place::BUF_SYNC_WRITERS
            }
        } else {
            D3D12_BARRIER_SYNC_ALL
        };
        let mut pre: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(unique_writers.len() + 1);
        for &w_res in &unique_writers {
            pre.push(make_barrier(
                w_res,
                sync_writers,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COMMON,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ));
        }
        pre.push(make_barrier(
            &reader.buffer,
            sync_all,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COMMON,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        ));
        let pre_group = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: pre.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: pre.as_ptr(),
            },
        }];
        // SAFETY: `list` is open; `reader.buffer` and every `writer.buffer` are
        // kept alive in `list.deferred.kept` until list reset, and offsets+lengths
        // were clamped to each resource's width.
        unsafe {
            list7.Barrier(&pre_group);
            let mut emitter = PhysicalCopyEmitter::new(coalesce);
            for &(writer, r_off, w_off, len, ..) in &valid {
                emitter.push(&list.list, &reader.buffer, r_off, &writer.buffer, w_off, len);
                bytes_copied += len;
            }
            emitter.flush(&list.list);
            emitter.record_stats();
        }
        drop_barriers(&mut pre);

        // Read-only `COPY_SOURCE -> COMMON` WAR barrier: zero dirty cache
        // flush while keeping writer buffers accessible (unlike `NO_ACCESS`,
        // which triggers D3D12 id=1332).
        let (war_ab, war_aa) = (
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COMMON,
        );
        let mut post: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(unique_writers.len() + 1);
        post.push(make_barrier(
            &reader.buffer,
            D3D12_BARRIER_SYNC_COPY,
            sync_all,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_COMMON,
        ));
        for &w_res in &unique_writers {
            post.push(make_barrier(
                w_res,
                D3D12_BARRIER_SYNC_COPY,
                sync_writers,
                war_ab,
                war_aa,
            ));
        }
        let post_group = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: post.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: post.as_ptr(),
            },
        }];
        // SAFETY: same open list and live resources.
        unsafe { list7.Barrier(&post_group) };
        drop_barriers(&mut post);
    } else {
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let legacy_sync = [alias, uav];
        // SAFETY: `list` is open; all buffers are live and kept until reset;
        // global Aliasing + UAV barriers order shader writes and copy reads/writes
        // without assuming legacy state tracking on implicitly promoted buffers.
        unsafe {
            crate::barstat::rb(&list.list, &legacy_sync);
            let mut emitter = PhysicalCopyEmitter::new(coalesce);
            for &(writer, r_off, w_off, len, ..) in &valid {
                emitter.push(&list.list, &reader.buffer, r_off, &writer.buffer, w_off, len);
                bytes_copied += len;
            }
            emitter.flush(&list.list);
            emitter.record_stats();
            crate::barstat::rb(&list.list, &legacy_sync);
        }
    }
    let ops = valid.len() as u64;
    STATS[12].fetch_add(ops, Ordering::Relaxed);
    STATS[13].fetch_add(bytes_copied, Ordering::Relaxed);
    (ops, bytes_copied)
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

/// `W6-4`: 5-bucket `other_waits` source breakdown logged in `cross::log`:
/// `[0: landing_other, 1: back_copy, 2: texback, 3: own_copy, 4: late_write]`.
static OTHER_WAIT_WHY: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Exact incremental per-key summary over active in-flight `noncarded_reads`
/// (`W9-2a`, TLS on `victory-submit`). Eliminates the `15×` redundant
/// `flights × reads` scan and all `batch.spans_at` HashMap probes while
/// preserving bit-exact `(max_fence, union_lo, union_hi, any_gpu_written)`.
#[derive(Clone, Copy, Debug)]
struct ActiveNcEntry {
    max_fence: u64,
    gpu_written_fence: Option<u64>,
    lo: usize,
    hi: usize,
    /// Earliest contributing flight fence whose `lo`/`hi` extends beyond the
    /// newest flight's span; when `min_live > stale_at`, the entry recomputes
    /// its exact span for this single key across active `flights`.
    stale_at: Option<u64>,
}

#[derive(Default)]
struct ActiveNcIndex {
    host_id: usize,
    fences: Vec<u64>,
    entries: std::collections::HashMap<
        usize,
        ActiveNcEntry,
        std::hash::BuildHasherDefault<super::AddressHash>,
    >,
    calls: u32,
}

impl ActiveNcIndex {
    #[inline]
    fn fold_entry(
        cur: Option<ActiveNcEntry>,
        fence: u64,
        lo: usize,
        hi: usize,
        gpu_written: bool,
        min_live: u64,
    ) -> ActiveNcEntry {
        match cur {
            None => ActiveNcEntry {
                max_fence: fence,
                gpu_written_fence: gpu_written.then_some(fence),
                lo,
                hi,
                stale_at: None,
            },
            Some(e) if e.max_fence < min_live => ActiveNcEntry {
                max_fence: fence,
                gpu_written_fence: gpu_written.then_some(fence),
                lo,
                hi,
                stale_at: None,
            },
            Some(mut e) if fence == e.max_fence => {
                e.lo = e.lo.min(lo);
                e.hi = e.hi.max(hi);
                if gpu_written {
                    e.gpu_written_fence = Some(e.gpu_written_fence.map_or(fence, |f| f.max(fence)));
                }
                e
            }
            Some(mut e) if fence > e.max_fence => {
                if lo <= e.lo && hi >= e.hi {
                    e.lo = lo;
                    e.hi = hi;
                    e.stale_at = None;
                } else {
                    e.stale_at = Some(e.stale_at.map_or(e.max_fence, |s| s.min(e.max_fence)));
                    e.lo = e.lo.min(lo);
                    e.hi = e.hi.max(hi);
                }
                e.max_fence = fence;
                if gpu_written {
                    e.gpu_written_fence = Some(fence);
                }
                e
            }
            Some(mut e) => {
                // Non-monotonic fence (only possible during full rebuild on test inputs).
                e.stale_at = Some(e.stale_at.map_or(fence, |s| s.min(fence)));
                e.lo = e.lo.min(lo);
                e.hi = e.hi.max(hi);
                if gpu_written {
                    e.gpu_written_fence = Some(e.gpu_written_fence.map_or(fence, |f| f.max(fence)));
                }
                e
            }
        }
    }

    #[inline]
    fn ingest_one(
        &mut self,
        fence: u64,
        key: usize,
        lo: usize,
        hi: usize,
        gpu_written: bool,
        min_live: u64,
    ) {
        match self.entries.entry(key) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(Self::fold_entry(None, fence, lo, hi, gpu_written, min_live));
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let next = Self::fold_entry(Some(*o.get()), fence, lo, hi, gpu_written, min_live);
                o.insert(next);
            }
        }
    }

    fn sync_flights(
        &mut self,
        host_id: usize,
        flights: &[(u64, Arc<Vec<(usize, usize, usize, bool)>>)],
    ) -> Option<u64> {
        if flights.is_empty() {
            self.host_id = host_id;
            self.fences.clear();
            self.entries.clear();
            return None;
        }
        let strictly_inc = flights.windows(2).all(|w| w[0].0 < w[1].0);
        if !strictly_inc {
            // Non-monotonic fences (never happens in production, possible in synthetic
            // tests): invalidate cache and let `query_key` scan `flights` directly so
            // trailing lower fences (e.g. `[(9, J), (8, K)]`) are never filtered out.
            self.host_id = host_id;
            self.fences.clear();
            self.entries.clear();
            return None;
        }
        let min_live = flights[0].0;
        if host_id != 0 && self.host_id == host_id {
            let drop_n = self.fences.partition_point(|&f| f < min_live);
            let kept = self.fences.len() - drop_n;
            if kept <= flights.len()
                && self.fences[drop_n..]
                    .iter()
                    .zip(flights[..kept].iter())
                    .all(|(&a, &(b, _))| a == b)
            {
                self.fences.drain(..drop_n);
                for (fence, reads) in &flights[kept..] {
                    self.fences.push(*fence);
                    for &(key, lo, hi, gpu_written) in reads.iter() {
                        self.ingest_one(*fence, key, lo, hi, gpu_written, min_live);
                    }
                }
                self.calls = self.calls.wrapping_add(1);
                if (self.calls & 63) == 0 || self.entries.len() > 2048 {
                    self.entries.retain(|_, e| e.max_fence >= min_live);
                }
                return Some(min_live);
            }
        }
        self.host_id = host_id;
        self.fences.clear();
        self.entries.clear();
        for (fence, reads) in flights {
            self.fences.push(*fence);
            for &(key, lo, hi, gpu_written) in reads.iter() {
                self.ingest_one(*fence, key, lo, hi, gpu_written, min_live);
            }
        }
        Some(min_live)
    }

    #[inline]
    fn query_key(
        &mut self,
        key: usize,
        min_live: Option<u64>,
        flights: &[(u64, Arc<Vec<(usize, usize, usize, bool)>>)],
    ) -> Option<(u64, usize, usize, bool)> {
        let Some(min_live) = min_live else {
            let mut out: Option<(u64, usize, usize, bool)> = None;
            for (fence, reads) in flights {
                for &(rk, lo, hi, gw) in reads.iter() {
                    if rk == key {
                        out = Some(match out {
                            None => (*fence, lo, hi, gw),
                            Some((mf, mlo, mhi, mgw)) => (mf.max(*fence), mlo.min(lo), mhi.max(hi), mgw || gw),
                        });
                    }
                }
            }
            return out;
        };
        let entry = self.entries.get_mut(&key)?;
        if entry.max_fence < min_live {
            return None;
        }
        if entry.stale_at.is_some_and(|s| s < min_live) {
            let mut exact: Option<ActiveNcEntry> = None;
            for (fence, reads) in flights {
                for &(rk, lo, hi, gpu_written) in reads.iter() {
                    if rk == key {
                        exact = Some(Self::fold_entry(exact, *fence, lo, hi, gpu_written, min_live));
                    }
                }
            }
            if let Some(e) = exact {
                *entry = e;
            } else {
                self.entries.remove(&key);
                return None;
            }
        }
        Some((
            entry.max_fence,
            entry.lo,
            entry.hi,
            entry.gpu_written_fence.is_some_and(|f| f >= min_live),
        ))
    }
}

thread_local! {
    static ACTIVE_NC_TLS: std::cell::RefCell<ActiveNcIndex> =
        std::cell::RefCell::new(ActiveNcIndex::default());
}

/// Pure overlap classifier for `W6-4`: returns the newest matching source tag
/// (`0..5`) in chronological `sources` whose `[a, b)` overlaps `[lo, hi)`.
#[inline]
fn classify_other_wait_source(sources: &[(u8, usize, usize)], lo: usize, hi: usize) -> Option<usize> {
    sources.iter().rev().find(|&&(_, a, b)| a < hi && b > lo).map(|&(tag, _, _)| tag as usize)
}

/// Computes the cross-shadow sync plan against all in-flight and currently
/// landing flights in [`LINE`] for a submission's refreshed `batch` and `runs`.
/// Drops the [`LINE`] lock immediately after snapshotting active writers so no
/// downstream lock (`list.deferred()`, `shadow.pending`) is ever nested under `LINE`.
pub(super) fn plan(batch: &Batch, _runs: &[&HostList]) -> Plan {
    let mut out = Plan::default();
    if !on() || batch.spans.is_empty() {
        return out;
    }
    let (batch_min, batch_max) = if batch.spans_min < batch.spans_max {
        (batch.spans_min, batch.spans_max)
    } else {
        let mut lo = usize::MAX;
        let mut hi = 0usize;
        for slot in &batch.spans {
            if slot.from < slot.to {
                lo = lo.min(slot.from);
                hi = hi.max(slot.to);
            }
        }
        (lo, hi)
    };
    if batch_min >= batch_max {
        return out;
    }
    thread_local! {
        static PLAN_EVENTS_TLS: std::cell::RefCell<Vec<(WriteEvent<usize>, usize, usize)>> =
            const { std::cell::RefCell::new(Vec::new()) };
        static PLAN_WRITER_MAP_TLS: std::cell::RefCell<
            std::collections::HashMap<usize, usize, std::hash::BuildHasherDefault<AddressHash>>,
        > = std::cell::RefCell::new(std::collections::HashMap::with_capacity_and_hasher(32, Default::default()));
        static PLAN_CANDS_TLS: std::cell::RefCell<Vec<(usize, usize, usize, usize)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut writer_shadows: Vec<Arc<Shadow>> = Vec::with_capacity(16);
    let mut writer_in_flight: Vec<bool> = Vec::with_capacity(16);
    let mut writer_map = PLAN_WRITER_MAP_TLS.with_borrow_mut(std::mem::take);
    writer_map.clear();
    let mut intern_writer = |shadow: &Arc<Shadow>, in_flight: bool| -> (usize, usize) {
        let ptr = Arc::as_ptr(shadow) as usize;
        let idx = *writer_map.entry(ptr).or_insert_with(|| {
            let idx = writer_shadows.len();
            writer_shadows.push(shadow.clone());
            writer_in_flight.push(in_flight);
            idx
        });
        if in_flight {
            writer_in_flight[idx] = true;
        }
        (ptr, idx)
    };
    let mut events = PLAN_EVENTS_TLS.with_borrow_mut(std::mem::take);
    events.clear();
    let mut has_back = false;
    // 0. Wave 11 Rank #1 Layer 1: persistent GPU-resident retired writers
    // (`wc_no_back` >= 64 KiB and Layer 2 lazy `BESIDE` pieces), chronologically
    // older than in-flight submissions so newer flights naturally override them.
    crate::shadow::gpu_resident_for_each_overlapping(batch_min, batch_max, |shadow, lo, hi| {
        let (ptr, idx) = intern_writer(shadow, false);
        events.push((WriteEvent::Back(ptr, idx), lo, hi));
        has_back = true;
    });
    let mut other_sources: Vec<(u8, usize, usize)> = Vec::new();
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
                let (ptr, idx) = intern_writer(shadow, true);
                events.push((WriteEvent::Back(ptr, idx), lo, hi));
                has_back = true;
            } else {
                events.push((WriteEvent::Other, lo, hi));
                other_sources.push((0, lo, hi));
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
                                let (ptr, idx) = *interned.get_or_insert_with(|| intern_writer(shadow, true));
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
                            other_sources.push((1, lo, hi));
                        }
                    }
                    for &(from, to) in &flight.texture_back_ranges {
                        let lo = from.max(batch_min);
                        let hi = to.min(batch_max);
                        if lo < hi {
                            events.push((WriteEvent::Other, lo, hi));
                            other_sources.push((2, lo, hi));
                        }
                    }
                    if let Some(own) = &flight.own {
                        for &(_, from, to) in own.copied_ranges() {
                            let lo = from.max(batch_min);
                            let hi = to.min(batch_max);
                            if lo < hi {
                                events.push((WriteEvent::Other, lo, hi));
                                other_sources.push((3, lo, hi));
                            }
                        }
                    }
                }
                Late::Write(at, _, bytes) if *bytes > 0 => {
                    let lo = (*at).max(batch_min);
                    let hi = at.saturating_add(*bytes).min(batch_max);
                    if lo < hi {
                        events.push((WriteEvent::Other, lo, hi));
                        other_sources.push((4, lo, hi));
                    }
                }
                Late::Write(..) | Late::Signal(..) => {}
            }
        }
    }
    if events.is_empty() {
        PLAN_EVENTS_TLS.with_borrow_mut(|v| *v = events);
        PLAN_WRITER_MAP_TLS.with_borrow_mut(|m| *m = writer_map);
        return out;
    }
    let _ = has_back;
    let latest = resolve_latest_writers(&events);
    PLAN_EVENTS_TLS.with_borrow_mut(|v| *v = events);
    PLAN_WRITER_MAP_TLS.with_borrow_mut(|m| *m = writer_map);
    if latest.is_empty() {
        return out;
    }
    let latest_min = latest[0].0;
    let latest_max = latest[latest.len() - 1].1;

    // Store compact indices without cloning `Arc<Shadow>` until committing ops/waits.
    let mut candidates = PLAN_CANDS_TLS.with_borrow_mut(std::mem::take);
    candidates.clear();
    for (span_idx, slot) in batch.spans.iter().enumerate() {
        let (r_from, r_to) = (slot.from, slot.to);
        // Inline `[r_from, r_to)` is a superset of `[from, to)` after clamping
        // to `reader.span()`, so binary-search `latest` BEFORE dereferencing
        // `Shadow` (eliminating ~95–98% of L3 cache misses in `cross::plan`
        // and avoiding a redundant binary search inside `query_latest_writers`).
        if r_from >= r_to || r_to <= latest_min || r_from >= latest_max {
            continue;
        }
        let p = latest.partition_point(|s| s.1 <= r_from);
        if p == latest.len() || latest[p].0 >= r_to {
            continue;
        }
        let reader_id = slot.key();
        if latest[p].2 == reader_id && (p + 1 == latest.len() || latest[p + 1].0 >= r_to) {
            continue;
        }
        let (r_start, r_size) = slot.shadow().span();
        let (from, to) = (r_from.max(r_start as usize), r_to.min((r_start + r_size) as usize));
        if from >= to || to <= latest_min || from >= latest_max {
            continue;
        }
        for (writer_opt, lo, hi) in query_latest_writers(&latest[p..], reader_id, from, to) {
            let Some(&writer_idx) = writer_opt else {
                if let Some(tag) = classify_other_wait_source(&other_sources, lo, hi) {
                    OTHER_WAIT_WHY[tag].fetch_add(1, Ordering::Relaxed);
                }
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
        PLAN_CANDS_TLS.with_borrow_mut(|v| *v = candidates);
        return out;
    }
    // Use pre-collected `batch.gpu_write_ranges` (populated during `copy_spans`
    // from `DeferredSummary::gpu_write_ranges`) instead of re-locking every
    // `HostList::deferred()` mutex and rescanning `Deferred::copies`.
    let reader_writes = &batch.gpu_write_ranges;
    out.ops.reserve(candidates.len());
    for &(span_idx, writer_idx, lo, hi) in &candidates {
        let reader_slot = &batch.spans[span_idx];
        let reader = reader_slot.shadow();
        let writer = &writer_shadows[writer_idx];
        let r_ptr = reader_slot.key();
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
            if writer_in_flight.get(writer_idx).copied().unwrap_or(true) {
                out.waits.push((writer.clone(), lo, hi));
            } else {
                // Retired GPU-resident writer (already completed on GPU):
                // materialize any Layer 2 `PAGE_NOACCESS` BESIDE blocks to
                // title RAM so `in_place` or hazarded readers see exact bytes
                // without a futile flight settle.
                crate::watch::materialize_gpu_resident_range(lo, hi);
                if !reader.in_place() && !writer.in_place() {
                    out.ops.push(CrossOp {
                        reader: reader_slot.clone_arc(),
                        writer: writer.clone(),
                        lo,
                        hi,
                    });
                }
            }
        } else {
            if !reader.asked_ahead() && writer.asked_ahead() {
                out.extra_ask.push((lo, hi));
            }
            out.ops.push(CrossOp {
                reader: reader_slot.clone_arc(),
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
    PLAN_CANDS_TLS.with_borrow_mut(|v| *v = candidates);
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
/// the GPU by a submission as `(shadow_ptr_key, lo, hi, gpu_written)` with zero
/// `Arc` clones and zero hash-map allocations (`batch.spans` is already
/// deduplicated per shadow). `gpu_written` is `true` when shaders, `CrossOp`,
/// or `PreUpload` will write into the buffer on the GPU during this flight.
/// All referenced `Shadow`s remain alive via `Flight::lists`, `Flight::back`,
/// and `Flight::cross` until after `flight.fence` completes.
pub(super) fn empty_noncarded_reads() -> Arc<Vec<(usize, usize, usize, bool)>> {
    static EMPTY: std::sync::OnceLock<Arc<Vec<(usize, usize, usize, bool)>>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

pub(super) fn collect_noncarded_reads(
    batch: &Batch,
    runs: &[&HostList],
    declared: &[Declared],
    picked_written: &[(Arc<Shadow>, usize, usize)],
    ops: &[CrossOp],
    mid_ops: &[(usize, Vec<CrossOp>)],
    uploads: &[PreUpload],
) -> Arc<Vec<(usize, usize, usize, bool)>> {
    if !on() {
        return empty_noncarded_reads();
    }
    let mut out: Vec<(usize, usize, usize, bool)> = Vec::with_capacity(batch.noncarded_spans.len() + 8);
    // Reuse a TLS scratch map `batch.spans` index -> `out` index populated
    // directly from `batch.noncarded_spans` (zero derefs of carded/in-place
    // shadows, zero `batch.spans_at` lookups on base spans, and zero second
    // allocation/memcpy via `Arc::new(out)`).
    thread_local! {
        static SPAN_TO_OUT_TLS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let has_extras = !declared.is_empty()
        || !picked_written.is_empty()
        || !ops.is_empty()
        || !mid_ops.is_empty()
        || !uploads.is_empty()
        || !batch.gpu_write_ranges.is_empty();
    let mut span_to_out = if has_extras {
        let mut v = SPAN_TO_OUT_TLS.with_borrow_mut(std::mem::take);
        v.clear();
        v.resize(batch.spans.len(), u32::MAX);
        v
    } else {
        Vec::new()
    };
    for &(key, span_idx_u32) in &batch.noncarded_spans {
        let span_idx = span_idx_u32 as usize;
        let slot = &batch.spans[span_idx];
        let (start, size) = slot.shadow().span();
        let lo = slot.from.max(start as usize);
        let hi = slot.to.min((start + size) as usize);
        if lo < hi {
            if has_extras {
                span_to_out[span_idx] = out.len() as u32;
            }
            out.push((key, lo, hi, false));
        }
    }
    if has_extras {
        let base_len = out.len();
        let mut add_extra = |shadow: &Arc<Shadow>, from: usize, to: usize, gpu_written: bool| {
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
            if let Some(&span_idx) = batch.spans_at.get(&key) {
                let slot = span_to_out[span_idx];
                if slot != u32::MAX {
                    let entry = &mut out[slot as usize];
                    entry.1 = entry.1.min(lo);
                    entry.2 = entry.2.max(hi);
                    entry.3 |= gpu_written;
                } else {
                    span_to_out[span_idx] = out.len() as u32;
                    out.push((key, lo, hi, gpu_written));
                }
            } else if let Some(entry) = out[base_len..].iter_mut().find(|e| e.0 == key) {
                entry.1 = entry.1.min(lo);
                entry.2 = entry.2.max(hi);
                entry.3 |= gpu_written;
            } else {
                out.push((key, lo, hi, gpu_written));
            }
        };
        for (shadow, ranges) in declared {
            for &(from, to) in ranges {
                add_extra(shadow, from, to, true);
            }
        }
        // Include non-carded (`WC_BAR`) `Step::GpuWriteResident` writes so
        // `stage_noncarded_conflicts` never CPU-refreshes a BAR buffer while a
        // prior flight's shader is still writing it (carded `WC_NO_BACK` is
        // filtered out by `add_extra`).
        if !batch.gpu_write_ranges.is_empty() {
            for list in runs {
                let def = list.deferred();
                if let Some(summary) = def.summary.as_ref().filter(|s| s.copies_len == def.copies.len()) {
                    if !summary.gpu_write_ranges.is_empty() {
                        for &si in &summary.non_refresh {
                            if let Step::GpuWriteResident(shadow, at, len) = &def.copies[si as usize]
                                && *len > 0
                                && !shadow.carded()
                            {
                                add_extra(shadow, *at, at.saturating_add(*len), true);
                            }
                        }
                    }
                } else {
                    for step in &def.copies {
                        if let Step::GpuWriteResident(shadow, at, len) = step
                            && *len > 0
                            && !shadow.carded()
                        {
                            add_extra(shadow, *at, at.saturating_add(*len), true);
                        }
                    }
                }
            }
        }
        for &(ref shadow, at, len) in picked_written {
            add_extra(shadow, at, at.saturating_add(len), true);
        }
        for op in ops {
            add_extra(&op.reader, op.lo, op.hi, true);
            add_extra(&op.writer, op.lo, op.hi, false);
        }
        for (_, mops) in mid_ops {
            for op in mops {
                add_extra(&op.reader, op.lo, op.hi, true);
                add_extra(&op.writer, op.lo, op.hi, false);
            }
        }
        for u in uploads {
            for (dst, runs) in &u.items {
                for &(from, to, _) in runs {
                    add_extra(dst, from, to, true);
                }
            }
        }
        SPAN_TO_OUT_TLS.with_borrow_mut(|s| *s = span_to_out);
    }
    Arc::new(out)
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
struct StagedNoncarded {
    idx: usize,
    key: usize,
    r_from: usize,
    r_to: usize,
    fence: u64,
    dst: Arc<Shadow>,
    dirty: crate::shadow::DirtyRuns,
}

/// Classifies `merged` non-carded conflicts serially with `nothing_new_raw`
/// pre-filtering so clean submissions never wake `wide_each_scoped`, then runs
/// confirmed-dirty `dirty_free_runs` probes in guarded-first LPT order
/// (`0..n_guarded` at grain 1, `ww=1` in chunks of 8) and returns staged
/// uploads sorted by `idx`.
fn scan_noncarded_merged(
    batch: &mut Batch,
    landing_ranges: &[(usize, usize)],
    merged: &[(usize, u64, usize, usize, bool)],
    mut max_host: Option<u64>,
    max_upload_bytes: usize,
    prof: bool,
    t_scan: Option<std::time::Instant>,
) -> (Vec<StagedNoncarded>, Option<u64>) {
    const PAGE_MASK: usize = PIECE - 1;
    let has_title_writes = !batch.front_title_writes.is_empty();
    let wc_bar_no_wait = crate::toggled!("VICTORY_WC_BAR_NO_WAIT");
    let mut to_stage: Vec<StagedNoncarded> = Vec::new();
    let mut total_upload_bytes = 0usize;

    let mut alias_writes: Option<Vec<(usize, usize)>> = None;
    #[derive(Clone, Copy)]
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
        is_guarded: bool,
    }
    thread_local! {
        static DIRTY_JOBS_TLS: std::cell::RefCell<Vec<DirtyJob>> = const { std::cell::RefCell::new(Vec::new()) };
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
    let mut dirty_jobs = DIRTY_JOBS_TLS.with_borrow_mut(std::mem::take);
    dirty_jobs.clear();
    for &(idx, fence, f_lo_raw, f_hi_raw, gpu_written) in merged.iter() {
        let slot = batch.spans[idx];
        let (dst, r_from, r_to) = (slot.shadow(), slot.from, slot.to);
        let key = slot.key();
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
        let needs_snapshot_guard = has_gpu_write && !(dst.is_wc_bar() && wc_bar_no_wait);
        let has_post = (slot.flags & super::refresh::SPAN_POST_REFRESH) != 0;
        let span_matches = slot.pre_from == r_from && slot.pre_to == r_to;
        let landing_touches =
            !landing_ranges.is_empty() && landing_ranges.iter().any(|&(a, b)| a < ov_hi && b > ov_lo);
        if !has_title_writes
            && !needs_snapshot_guard
            && !landing_touches
            && batch.pre_front_ready
            && !batch.front_has_run
            && !has_post
            && span_matches
            && dst.nothing_new_raw(&batch.ahead_snap, ov_lo, ov_hi - ov_lo)
        {
            continue;
        }
        let title_hit = has_title_writes && batch.front_title_writes.iter().any(|&(a, b)| a < r_to && b > r_from);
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
        let is_guarded = !dst.asked_ahead() && !dst.unwatched();

        if only_front && !needs_snapshot_guard && !dst.in_place() && u_from < u_to {
            if !landing_touches && dst.nothing_new_raw(&batch.ahead_snap, ov_lo, ov_hi - ov_lo) {
                continue;
            }
            if landing_touches && dst.nothing_new_raw(&batch.ahead_snap, u_from, u_to - u_from) {
                batch.spans[idx].pre_from = usize::MAX;
                batch.spans[idx].pre_to = 0;
                batch.ahead.insert(key, (r_from, r_to));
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
                is_guarded,
            });
            continue;
        }

        if !has_gpu_write && !batch.front_has_run && !dst.in_place() && u_from < u_to {
            if batch.pre_front_ready && idx < batch.spans.len() {
                batch.spans[idx].pre_from = usize::MAX;
                batch.spans[idx].pre_to = 0;
            }
            batch.deferred_preupload.insert(key, (slot.clone_arc(), u_from, u_to, fence));
            continue;
        }

        if !(needs_snapshot_guard && gpu_written)
            && !landing_touches
            && batch.pre_front_ready
            && !batch.front_has_run
            && !title_hit
            && !alias_hit
            && !dst.in_place()
            && u_from < u_to
        {
            if dst.nothing_new_raw(&batch.ahead_snap, ov_lo, ov_hi - ov_lo) {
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
                is_guarded,
            });
            continue;
        }
        if prof {
            let reason = if needs_snapshot_guard && gpu_written {
                2
            } else if landing_touches {
                3
            } else if !batch.pre_front_ready {
                4
            } else if batch.front_has_run {
                5
            } else if title_hit || alias_hit {
                6
            } else {
                7
            };
            NC_WAIT_WHY[reason].fetch_add(1, Ordering::Relaxed);
            NC_WAIT_WHY[10].fetch_max(s_size >> 10, Ordering::Relaxed);
        }
        max_host = Some(max_host.map_or(fence, |m| m.max(fence)));
    }
    if let Some(t) = t_scan {
        super::SPLIT1_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    if !dirty_jobs.is_empty() {
        let t_dirty = prof.then(std::time::Instant::now);
        if prof {
            super::SPLIT1_PROF[7].fetch_add(dirty_jobs.len() as u64, Ordering::Relaxed);
        }
        let mut n_guarded = 0usize;
        for i in 0..dirty_jobs.len() {
            if dirty_jobs[i].is_guarded {
                dirty_jobs.swap(i, n_guarded);
                n_guarded += 1;
            }
        }
        if n_guarded > 1 {
            dirty_jobs[..n_guarded].sort_unstable_by_key(|j| std::cmp::Reverse(j.u_to - j.u_from));
        }
        let slots = DirtySlots((0..dirty_jobs.len()).map(|_| std::cell::UnsafeCell::new(None)).collect());
        let all_spans = &batch.spans;
        let ahead_snap = &batch.ahead_snap;
        let jobs_ref = &dirty_jobs;
        let run_one = |i: usize| {
            let job = &jobs_ref[i];
            let dirty = all_spans[job.idx]
                .shadow()
                .dirty_free_runs(ahead_snap, job.u_from, job.u_to - job.u_from);
            // SAFETY: each index `i` is written exclusively by this worker.
            unsafe { slots.write(i, dirty) };
        };
        const WIDE_NONCARDED_MIN_BYTES: usize = 256 << 10;
        const WW1_CHUNK: usize = 8;
        let inline_small = wide_noncarded_inline_on();
        let total_scan_bytes: usize = dirty_jobs.iter().map(|j| j.u_to.saturating_sub(j.u_from)).sum();
        let n_ww1 = dirty_jobs.len() - n_guarded;
        let ww1_chunks = n_ww1.div_ceil(WW1_CHUNK);
        let use_wide = n_guarded >= 2
            || should_use_wide_noncarded(dirty_jobs.len(), total_scan_bytes, inline_small, WIDE_NONCARDED_MIN_BYTES);
        if use_wide {
            crate::shadow::wide_each_scoped(n_guarded + ww1_chunks, 1, &|lo, hi| {
                let _in_wide = crate::shadow::enter_refresh_wide();
                for task in lo..hi {
                    if task < n_guarded {
                        run_one(task);
                    } else {
                        let c = task - n_guarded;
                        let j0 = n_guarded + c * WW1_CHUNK;
                        let j1 = (j0 + WW1_CHUNK).min(jobs_ref.len());
                        for j in j0..j1 {
                            run_one(j);
                        }
                    }
                }
            });
        } else {
            for j in 0..jobs_ref.len() {
                run_one(j);
            }
        }
        let mut results: Vec<(DirtyJob, crate::shadow::DirtyRuns)> = dirty_jobs
            .drain(..)
            .zip(slots.0)
            .filter_map(|(job, cell)| cell.into_inner().map(|dirty| (job, dirty)))
            .collect();
        if results.len() > 1 {
            results.sort_unstable_by_key(|(job, _)| job.idx);
        }
        for (job, dirty) in results {
            if job.is_case_a {
                if dirty.runs.is_empty() {
                    batch.spans[job.idx].pre_from = usize::MAX;
                    batch.spans[job.idx].pre_to = 0;
                    batch.ahead.insert(job.key, (job.r_from, job.r_to));
                    continue;
                }
                if total_upload_bytes.saturating_add(dirty.bytes) <= max_upload_bytes {
                    total_upload_bytes += dirty.bytes;
                    to_stage.push(StagedNoncarded {
                        idx: job.idx,
                        key: job.key,
                        r_from: job.r_from,
                        r_to: job.r_to,
                        fence: job.fence,
                        dst: batch.spans[job.idx].clone_arc(),
                        dirty,
                    });
                } else {
                    if prof {
                        NC_WAIT_WHY[1].fetch_add(1, Ordering::Relaxed);
                        NC_WAIT_WHY[11].fetch_max((dirty.bytes >> 10) as u64, Ordering::Relaxed);
                    }
                    max_host = Some(max_host.map_or(job.fence, |m| m.max(job.fence)));
                }
            } else if dirty.runs.is_empty() {
                if job.only_front {
                    batch.spans[job.idx].pre_from = usize::MAX;
                    batch.spans[job.idx].pre_to = 0;
                    batch.ahead.insert(job.key, (job.r_from, job.r_to));
                }
            } else {
                if prof {
                    NC_WAIT_WHY[8].fetch_add(1, Ordering::Relaxed);
                    NC_WAIT_WHY[10].fetch_max(batch.spans[job.idx].shadow().span().1 >> 10, Ordering::Relaxed);
                    NC_WAIT_WHY[11].fetch_max((dirty.bytes >> 10) as u64, Ordering::Relaxed);
                }
                max_host = Some(max_host.map_or(job.fence, |m| m.max(job.fence)));
            }
        }
        if let Some(t) = t_dirty {
            super::SPLIT1_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
    dirty_jobs.clear();
    DIRTY_JOBS_TLS.with_borrow_mut(|slot| *slot = dirty_jobs);
    (to_stage, max_host)
}

pub(super) fn stage_noncarded_conflicts(
    host: &Host,
    batch: &mut Batch,
    writers: &[(Arc<Shadow>, usize, usize)],
    uploads: &mut Vec<PreUpload>,
) -> Option<u64> {
    if batch.spans.is_empty() && writers.is_empty() {
        return None;
    }
    let prof = crate::watch::prof_refresh();
    let t_scan = prof.then(std::time::Instant::now);
    // SAFETY: plain D3D12 fence completion query.
    let host_done = unsafe { host.fence.GetCompletedValue() };
    let (landing_ranges, flights): (Vec<(usize, usize)>, Vec<(u64, Arc<Vec<(usize, usize, usize, bool)>>)>) = {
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
    stage_noncarded_conflicts_with(Some(host), batch, writers, &landing_ranges, &flights, uploads, t_scan)
}

pub(super) fn stage_noncarded_conflicts_with(
    host: Option<&Host>,
    batch: &mut Batch,
    writers: &[(Arc<Shadow>, usize, usize)],
    landing_ranges: &[(usize, usize)],
    flights: &[(u64, Arc<Vec<(usize, usize, usize, bool)>>)],
    uploads: &mut Vec<PreUpload>,
    t_scan: Option<std::time::Instant>,
) -> Option<u64> {
    if crate::watch::is_kept() {
        batch.refresh_ahead_snap_if_stale();
    }
    let prof = crate::watch::prof_refresh();
    if flights.is_empty() {
        if let Some(t) = t_scan {
            super::SPLIT1_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        return None;
    }
    if batch.ahead_snap.is_empty() && crate::watch::is_kept() {
        crate::watch::ahead_snapshot_into(&mut batch.ahead_snap);
    }
    // Align conflict checks to `watch::PAGE` (64 KiB) because guarded/whole-page
    // refreshes copy full 64 KiB pages into `dst.data`.
    const PAGE_MASK: usize = PIECE - 1;
    let max_submission_upload_bytes = max_submission_upload_bytes();
    let mut max_host: Option<u64> = None;

    // 1. Query the incremental active-flight index (`W9-2a`) directly for
    // `batch.noncarded_spans` and `writers`, eliminating the `15×` redundant
    // `flights × reads` scan and all `batch.spans_at` HashMap probes.
    thread_local! {
        static MERGED_TLS: std::cell::RefCell<Vec<(usize, u64, usize, usize, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let any_noncarded_span = !batch.noncarded_spans.is_empty();
    let has_writers = !writers.is_empty();
    if (!any_noncarded_span && !has_writers) || flights.is_empty() {
        if let Some(t) = t_scan {
            super::SPLIT1_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        return None;
    }
    // `(span_idx, max_fence, union_lo, union_hi, any_gpu_written)`
    let mut merged = MERGED_TLS.with_borrow_mut(std::mem::take);
    merged.clear();
    let host_id = host.map_or(0usize, |h| std::ptr::from_ref(h) as usize);
    ACTIVE_NC_TLS.with_borrow_mut(|active_nc| {
        let min_live = active_nc.sync_flights(host_id, flights);
        if has_writers {
            for (w, w_lo, w_hi) in writers {
                let key = Arc::as_ptr(w) as usize;
                let Some((_, u_lo, u_hi, _)) = active_nc.query_key(key, min_live, flights) else {
                    continue;
                };
                if w.writes_pending_in(*w_lo, *w_hi) {
                    continue;
                }
                let (s_start, s_size) = w.span();
                let (s_lo, s_hi) = (s_start as usize, (s_start + s_size) as usize);
                let u_f_lo = (u_lo & !PAGE_MASK).max(s_lo);
                let u_f_hi = (u_hi.saturating_add(PAGE_MASK) & !PAGE_MASK).min(s_hi);
                let w_ov_lo = (w_lo & !PAGE_MASK).max(u_f_lo);
                let w_ov_hi = (w_hi.saturating_add(PAGE_MASK) & !PAGE_MASK).min(u_f_hi);
                if w_ov_lo >= w_ov_hi {
                    continue;
                }
                // Rare overlap with a post-land writer: scan active flights for
                // exact per-flight fence match.
                for (fence, reads) in flights {
                    let fence = *fence;
                    for &(rk, lo, hi, _) in reads.iter() {
                        if rk != key {
                            continue;
                        }
                        let f_lo = (lo & !PAGE_MASK).max(s_lo);
                        let f_hi = (hi.saturating_add(PAGE_MASK) & !PAGE_MASK).min(s_hi);
                        let ov_lo = (w_lo & !PAGE_MASK).max(f_lo);
                        let ov_hi = (w_hi.saturating_add(PAGE_MASK) & !PAGE_MASK).min(f_hi);
                        if ov_lo < ov_hi {
                            let landing_touches = !landing_ranges.is_empty()
                                && landing_ranges.iter().any(|&(a, b)| a < ov_hi && b > ov_lo);
                            if landing_touches || !w.nothing_new_raw(&batch.ahead_snap, ov_lo, ov_hi - ov_lo) {
                                if prof {
                                    NC_WAIT_WHY[0].fetch_add(1, Ordering::Relaxed);
                                }
                                max_host = Some(max_host.map_or(fence, |m| m.max(fence)));
                            }
                        }
                    }
                }
            }
        }
        if any_noncarded_span {
            for &(key, idx_u32) in &batch.noncarded_spans {
                if let Some((fence, lo, hi, gpu_written)) = active_nc.query_key(key, min_live, flights) {
                    merged.push((idx_u32 as usize, fence, lo, hi, gpu_written));
                }
            }
        }
    });
    if merged.is_empty() {
        MERGED_TLS.with_borrow_mut(|m| *m = merged);
        if let Some(t) = t_scan {
            super::SPLIT1_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        return max_host;
    }

    let (to_stage, mut max_host) = scan_noncarded_merged(
        batch,
        landing_ranges,
        &merged,
        max_host,
        max_submission_upload_bytes,
        prof,
        t_scan,
    );
    MERGED_TLS.with_borrow_mut(|m| *m = merged);

    thread_local! {
        static COPIES_TLS: std::cell::RefCell<Vec<(usize, usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
        static CHUNKS_TLS: std::cell::RefCell<Vec<(usize, usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
        static TASKS_TLS: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
        static SIZES_TLS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    if !to_stage.is_empty() {
        let t_copy = prof.then(std::time::Instant::now);
        let mut sizes = SIZES_TLS.with_borrow_mut(std::mem::take);
        sizes.clear();
        sizes.extend(to_stage.iter().map(|s| aligned_upload_runs_bytes(&s.dirty.runs)));
        let batches = pack_upload_batches(&sizes, RING_SLAB_BYTES);
        sizes.clear();
        SIZES_TLS.with_borrow_mut(|slot| *slot = sizes);
        let mut copies = COPIES_TLS.with_borrow_mut(std::mem::take);
        let mut chunks = CHUNKS_TLS.with_borrow_mut(std::mem::take);
        let mut tasks = TASKS_TLS.with_borrow_mut(std::mem::take);
        let mut stage_iter = to_stage.into_iter();
        for (b_start, b_end, batch_bytes) in batches {
            let b_len = b_end - b_start;
            let batch_staged: Vec<StagedNoncarded> = stage_iter.by_ref().take(b_len).collect();
            let t_alloc = prof.then(std::time::Instant::now);
            let upload_opt = host.and_then(|h| take_pooled_upload(h, batch_bytes));
            if let Some(t) = t_alloc {
                NC_COPY_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            if let Some(upload) = upload_opt {
                let host = host.expect("upload requires host");
                let mut items: Vec<(Arc<Shadow>, Vec<(usize, usize, usize)>)> = Vec::with_capacity(batch_staged.len());
                copies.clear();
                let mut to_commit: Vec<(Arc<Shadow>, crate::shadow::DirtyRuns)> = Vec::with_capacity(batch_staged.len());
                let mut off = 0usize;
                for s in batch_staged {
                    let mut runs = Vec::with_capacity(s.dirty.runs.len());
                    for &(a, b) in &s.dirty.runs {
                        let len = b - a;
                        copies.push((a, off, len));
                        runs.push((a, b, off));
                        off = (off + len + 31) & !31;
                    }
                    batch.spans[s.idx].pre_from = usize::MAX;
                    batch.spans[s.idx].pre_to = 0;
                    batch.ahead.insert(s.key, (s.r_from, s.r_to));
                    items.push((s.dst.clone(), runs));
                    to_commit.push((s.dst, s.dirty));
                }
                debug_assert_eq!(off, batch_bytes);
                debug_assert!(off <= upload.cap);
                const COPY_CHUNK: usize = 128 << 10;
                const TASK_TARGET: usize = 32 << 10;
                chunks.clear();
                for &(mut a, mut dst_off, mut len) in &copies {
                    while len > COPY_CHUNK {
                        chunks.push((a, dst_off, COPY_CHUNK));
                        a += COPY_CHUNK;
                        dst_off += COPY_CHUNK;
                        len -= COPY_CHUNK;
                    }
                    if len > 0 {
                        chunks.push((a, dst_off, len));
                    }
                }
                let base_ptr = upload.ptr as usize;
                let upload_on_card = upload.on_card;
                if super::async_cross_copy_on() {
                    let tm = prof.then(std::time::Instant::now);
                    for (dst, dirty) in &to_commit {
                        dst.commit_dirty_runs(dirty);
                    }
                    if let Some(t) = tm {
                        NC_COPY_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                    if !chunks.is_empty() {
                        host.queue_cross_copy_async(base_ptr, upload_on_card, std::mem::take(&mut chunks));
                    }
                } else {
                    const WIDE_NONCARDED_MIN_BYTES: usize = 256 << 10;
                    let inline_small = wide_noncarded_inline_on();
                    let copy_min_bytes = if inline_small { WIDE_NONCARDED_MIN_BYTES } else { 64 << 10 };
                    tasks.clear();
                    if batch_bytes >= copy_min_bytes && chunks.len() >= 2 {
                        // Pack small 4 KiB runs into >= 32 KiB worker tasks to cut
                        // atomic claim traffic on the wide pool.
                        let mut start = 0usize;
                        let mut acc = 0usize;
                        for (i, &(_, _, len)) in chunks.iter().enumerate() {
                            acc += len;
                            if acc >= TASK_TARGET || i + 1 == chunks.len() {
                                tasks.push((start, i + 1));
                                start = i + 1;
                                acc = 0;
                            }
                        }
                    }
                    let n_copy_tasks = tasks.len();
                    let n_commit_tasks =
                        if n_copy_tasks >= 2 && (!inline_small || batch_bytes >= WIDE_NONCARDED_MIN_BYTES) && to_commit.len() >= 8 {
                            to_commit.len().div_ceil(8)
                        } else {
                            0
                        };
                    if n_copy_tasks >= 2 {
                        let chunks_ref = &chunks;
                        let tasks_ref = &tasks;
                        let commit_ref = &to_commit;
                        let copy_jobs = n_copy_tasks.max(usize::from(!chunks.is_empty()));
                        let total_jobs = copy_jobs + n_commit_tasks.max(usize::from(!to_commit.is_empty()));
                        crate::shadow::wide_each_scoped(total_jobs, 1, &|lo, hi| {
                            for job in lo..hi {
                                if job < copy_jobs {
                                    let tc = prof.then(std::time::Instant::now);
                                    let (c_lo, c_hi) = if n_copy_tasks >= 2 {
                                        tasks_ref[job]
                                    } else {
                                        (0, chunks_ref.len())
                                    };
                                    for &(a, dst_off, len) in &chunks_ref[c_lo..c_hi] {
                                        // SAFETY: disjoint non-overlapping slices inside `upload.ptr`.
                                        let dst_ptr = unsafe { (base_ptr as *mut u8).add(dst_off) };
                                        if upload_on_card {
                                            crate::host::copy_mapped_wc_nofence(dst_ptr, a as *const u8, len);
                                        } else {
                                            crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                                        }
                                    }
                                    if upload_on_card {
                                        // SAFETY: flush all non-temporal `vmovntdq` WC stores performed by this worker task.
                                        unsafe { std::arch::x86_64::_mm_sfence() };
                                    }
                                    if let Some(t) = tc {
                                        NC_COPY_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                    }
                                } else {
                                    let tm = prof.then(std::time::Instant::now);
                                    let ci = job - copy_jobs;
                                    let (s_lo, s_hi) = if n_commit_tasks >= 2 {
                                        (ci * 8, ((ci + 1) * 8).min(commit_ref.len()))
                                    } else {
                                        (0, commit_ref.len())
                                    };
                                    for (dst, dirty) in &commit_ref[s_lo..s_hi] {
                                        dst.commit_dirty_runs(dirty);
                                    }
                                    if let Some(t) = tm {
                                        NC_COPY_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                    }
                                }
                            }
                        });
                    } else {
                        let tc = prof.then(std::time::Instant::now);
                        for &(a, dst_off, len) in &chunks {
                            // SAFETY: `upload.ptr` spans `upload.cap >= batch_bytes`,
                            // and `dst_off + len <= batch_bytes`.
                            let dst_ptr = unsafe { (base_ptr as *mut u8).add(dst_off) };
                            if upload_on_card {
                                crate::host::copy_mapped_wc_nofence(dst_ptr, a as *const u8, len);
                            } else {
                                crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                            }
                        }
                        if upload_on_card {
                            // SAFETY: flush all non-temporal `vmovntdq` WC stores performed by this serial batch.
                            unsafe { std::arch::x86_64::_mm_sfence() };
                        }
                        if let Some(t) = tc {
                            NC_COPY_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                        let tm = prof.then(std::time::Instant::now);
                        for (dst, dirty) in &to_commit {
                            dst.commit_dirty_runs(dirty);
                        }
                        if let Some(t) = tm {
                            NC_COPY_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        }
                    }
                }
                STATS[6].fetch_add(items.len() as u64, Ordering::Relaxed);
                if prof {
                    super::SPLIT1_PROF[8].fetch_add(batch_bytes as u64, Ordering::Relaxed);
                }
                uploads.push(PreUpload { upload, items });
            } else {
                if prof {
                    NC_WAIT_WHY[9].fetch_add(1, Ordering::Relaxed);
                }
                for s in batch_staged {
                    max_host = Some(max_host.map_or(s.fence, |m| m.max(s.fence)));
                }
            }
        }
        if let Some(t) = t_copy {
            super::SPLIT1_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        copies.clear();
        chunks.clear();
        tasks.clear();
        COPIES_TLS.with_borrow_mut(|slot| *slot = copies);
        CHUNKS_TLS.with_borrow_mut(|slot| *slot = chunks);
        TASKS_TLS.with_borrow_mut(|slot| *slot = tasks);
    }
    if max_host.is_some()
        && !uploads.is_empty()
        && let Some(host) = host
    {
        host.wait_cross_copied();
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
    const MAX_DEFERRED_UPLOAD_BYTES: usize = RING_SLAB_BYTES;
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
            if crate::watch::prof_refresh() {
                NC_WAIT_WHY[9].fetch_add(1, Ordering::Relaxed);
                NC_WAIT_WHY[11].fetch_max((dirty.bytes >> 10) as u64, Ordering::Relaxed);
            }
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
                    if upload.on_card {
                        crate::host::copy_mapped_wc(dst_ptr, a as *const u8, len);
                    } else {
                        crate::host::copy_mapped(dst_ptr, a as *const u8, len, false);
                    }
                    runs.push((a, b, off));
                    off += len;
                }
                s.dst.commit_dirty_runs(&s.dirty);
                items.push((s.dst, runs));
            }
            STATS[6].fetch_add(items.len() as u64, Ordering::Relaxed);
            if crate::watch::prof_refresh() {
                super::SPLIT1_PROF[8].fetch_add(total_bytes as u64, Ordering::Relaxed);
            }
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

/// Per-buffer access state inside [`record_into`] under Pure Enhanced Barriers.
///
/// Any `CopyDest -> CopySource` or `CopyDest -> ComputeSrv` transition flushes
/// the copy write to `BUF_SYNC_ALL / COMMON` immediately, so later reads (RAR
/// across copy & compute) need no intermediate barrier and the end-of-list
/// `to_done` barrier only needs a lightweight read-only WAR sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrossBufState {
    CopyDest,
    CopySource,
    ComputeSrv,
    CopySourceAndComputeSrv,
}

impl CrossBufState {
    #[inline]
    fn enter_copy_source(
        &mut self,
    ) -> Option<(D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS)> {
        match *self {
            Self::CopyDest => {
                *self = Self::CopySource;
                Some((
                    D3D12_BARRIER_SYNC_COPY,
                    place::BUF_SYNC_ALL,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                    D3D12_BARRIER_ACCESS_COMMON,
                ))
            }
            Self::CopySource | Self::CopySourceAndComputeSrv => None,
            Self::ComputeSrv => {
                *self = Self::CopySourceAndComputeSrv;
                None
            }
        }
    }

    #[inline]
    fn enter_copy_dest(
        &mut self,
    ) -> Option<(D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS)> {
        match *self {
            Self::CopyDest => None,
            Self::CopySource => {
                *self = Self::CopyDest;
                Some((
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                ))
            }
            Self::ComputeSrv => {
                *self = Self::CopyDest;
                Some((
                    D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                ))
            }
            Self::CopySourceAndComputeSrv => {
                *self = Self::CopyDest;
                Some((
                    D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_COPY.0 | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0),
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS(
                        D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0,
                    ),
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                ))
            }
        }
    }

    #[inline]
    fn enter_compute_srv(
        &mut self,
    ) -> Option<(D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS)> {
        match *self {
            Self::CopyDest => {
                *self = Self::ComputeSrv;
                Some((
                    D3D12_BARRIER_SYNC_COPY,
                    place::BUF_SYNC_ALL,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                    D3D12_BARRIER_ACCESS_COMMON,
                ))
            }
            Self::CopySource => {
                *self = Self::CopySourceAndComputeSrv;
                None
            }
            Self::ComputeSrv | Self::CopySourceAndComputeSrv => None,
        }
    }

    #[inline]
    fn to_done(
        self,
    ) -> (D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS) {
        match self {
            Self::CopyDest => (
                D3D12_BARRIER_SYNC_COPY,
                place::BUF_SYNC_ALL,
                D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_ACCESS_COMMON,
            ),
            Self::CopySource => (
                D3D12_BARRIER_SYNC_COPY,
                place::BUF_SYNC_WRITERS,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                D3D12_BARRIER_ACCESS_COMMON,
            ),
            Self::ComputeSrv => (
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                place::BUF_SYNC_WRITERS,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                D3D12_BARRIER_ACCESS_COMMON,
            ),
            Self::CopySourceAndComputeSrv => (
                D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_COPY.0 | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0),
                place::BUF_SYNC_WRITERS,
                D3D12_BARRIER_ACCESS(
                    D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0,
                ),
                D3D12_BARRIER_ACCESS_COMMON,
            ),
        }
    }
}

/// Identifies pre-upload destination buffers (currently in `COPY_DEST`) whose
/// first appearance in `ops` is as a `writer`, so they can transition to
/// `COPY_SOURCE` together in one batched barrier before the `ops` loop starts.
fn prebatch_upload_writers(
    is_upload_dst: impl Fn(usize) -> bool,
    ops_pairs: impl IntoIterator<Item = (usize, usize)>,
) -> Vec<usize> {
    let mut decided: Vec<usize> = Vec::new();
    let mut flip: Vec<usize> = Vec::new();
    for (w, r) in ops_pairs {
        if is_upload_dst(w) && !decided.contains(&w) {
            decided.push(w);
            flip.push(w);
        }
        if is_upload_dst(r) && !decided.contains(&r) {
            decided.push(r);
        }
    }
    flip
}

/// Records the `cross_copy` commands (pre-barriers, `uploads`, `ops`, reader
/// rehashes, and post-barriers) onto an already-open `ID3D12GraphicsCommandList`.
///
/// # Safety
/// `list` must be open for recording on the Direct queue; every `Shadow` buffer
/// and transient `PreUpload` buffer must remain live until the submission's GPU
/// fence completes, start in `COMMON` (`GENERIC_READ` for uploads), and have all
/// copy offsets+lengths in bounds.
unsafe fn record_body_on_open_list(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    ops: &[CrossOp],
    uploads: &[PreUpload],
) -> windows::core::Result<(u64, u64, u64)> {
    let mut bytes_copied = 0u64;
    let mut pre_upload_bytes = 0u64;
    let mut pre_up_bar_bytes = 0u64;
    let mut pre_up_sysram_bytes = 0u64;
    let mut rehashed = 0u64;
    let coalesce = cross_coalesce_on();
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
    let enhanced_on = place::enhanced_barriers(host) && place::narrow_access();
    let list7 = if enhanced_on { list.cast::<ID3D12GraphicsCommandList7>().ok() } else { None };
    let pure_enhanced = list7.is_some() && place::pure_enhanced();
    // SAFETY: caller guarantees `list` is open and every `Shadow` / `PreUpload`
    // buffer is live, in `COMMON` (`GENERIC_READ` for uploads), and in bounds.
    unsafe {
        let _marker = crate::host::markers::scoped_list(list, "Xfer:CrossSync");
        let _cm_span = crate::cardmeter::NamedSpanGuard::begin(list, "xfer_cross_sync");
            // Flush prior shader/copy accesses on the queue before copying from
            // `ops` writers or overwriting `ops` readers / `PreUpload` destinations.
            // Prefer per-buffer Enhanced barriers (capped at 256 unique buffers) so
            // unrelated graphics/compute shaders are not drained on the GPU.
            if !ops.is_empty() || !uploads.is_empty() {
                if let Some(list7) = &list7 {
                    const MAX_WRITER_BARRIERS: usize = 256;
                    let est = ops.len() + uploads.iter().map(|u| u.items.len()).sum::<usize>();
                    let mut seen_w: Vec<usize> = Vec::with_capacity(est.min(MAX_WRITER_BARRIERS + 1));
                    let mut w_bars: Vec<D3D12_BUFFER_BARRIER> =
                        Vec::with_capacity(est.min(MAX_WRITER_BARRIERS));
                    let mut overflow = false;
                    // Emit WAR/WAW barriers for `PreUpload` destinations first
                    // (since `uploads` execute before `ops`), ensuring prior-flight
                    // shader reads/writes on `WC_BAR` or non-carded buffers finish
                    // before `CopyBufferRegion` overwrites them.
                    'upload_pre: for u in uploads {
                        for (dst, _) in &u.items {
                            let raw = dst.buffer.as_raw() as usize;
                            if seen_w.contains(&raw) {
                                continue;
                            }
                            if seen_w.len() >= MAX_WRITER_BARRIERS {
                                overflow = true;
                                break 'upload_pre;
                            }
                            seen_w.push(raw);
                            w_bars.push(place::borrowed_buf_barrier(
                                &dst.buffer,
                                place::BUF_SYNC_ALL,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_ACCESS_COMMON,
                                D3D12_BARRIER_ACCESS_COPY_DEST,
                            ));
                        }
                    }
                    if !overflow {
                        for op in ops {
                            let raw = op.writer.buffer.as_raw() as usize;
                            if seen_w.contains(&raw) {
                                continue;
                            }
                            if seen_w.len() >= MAX_WRITER_BARRIERS {
                                overflow = true;
                                break;
                            }
                            seen_w.push(raw);
                            let (sync_before, access_before) =
                                mid_cross_writer_barrier_params(op.writer.write_src_mask());
                            w_bars.push(place::borrowed_buf_barrier(
                                &op.writer.buffer,
                                sync_before,
                                D3D12_BARRIER_SYNC_COPY,
                                access_before,
                                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                            ));
                        }
                    }
                    // Also emit WAR barriers on unique readers so mid-submission
                    // `mid_cross` copies never overwrite a buffer while an earlier
                    // list in the same ExecuteCommandLists is still reading it
                    // (`ACCESS_COMMON` is required with non-`SYNC_NONE` `SyncBefore`).
                    if !overflow {
                        for op in ops {
                            let raw = op.reader.buffer.as_raw() as usize;
                            if seen_w.contains(&raw) {
                                continue;
                            }
                            if seen_w.len() >= MAX_WRITER_BARRIERS {
                                overflow = true;
                                break;
                            }
                            seen_w.push(raw);
                            w_bars.push(place::borrowed_buf_barrier(
                                &op.reader.buffer,
                                place::BUF_SYNC_ALL,
                                D3D12_BARRIER_SYNC_COPY,
                                D3D12_BARRIER_ACCESS_COMMON,
                                D3D12_BARRIER_ACCESS_COPY_DEST,
                            ));
                        }
                    }
                    if !overflow && !w_bars.is_empty() {
                        place::emit_buf_barriers(list7, &w_bars);
                    } else {
                        if overflow {
                            BAR_DIAG[BD_W_BARS_OVERFLOW].fetch_add(1, Ordering::Relaxed);
                        }
                        let g = [D3D12_GLOBAL_BARRIER {
                            SyncBefore: place::BUF_SYNC_ALL,
                            SyncAfter: D3D12_BARRIER_SYNC_COPY,
                            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                        }];
                        crate::barstat::enhanced(1, 0, 0);
                        crate::barstat::note_enhanced_global_sync(
                            g[0].SyncBefore == D3D12_BARRIER_SYNC_ALL,
                            g[0].SyncAfter == D3D12_BARRIER_SYNC_ALL,
                        );
                        list7.Barrier(&[D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_GLOBAL,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 {
                                pGlobalBarriers: g.as_ptr(),
                            },
                        }]);
                    }
                } else {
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
            }
            if pure_enhanced && let Some(list7) = &list7 {
                // Pure Enhanced Barriers path: zero mixed legacy `ResourceBarrier`
                // calls, pre-batched upload-to-op transitions, stack-batched
                // intra-op transitions, and read-only WAR post-barriers.
                let mut state_map: std::collections::HashMap<
                    usize,
                    (BufRef, CrossBufState),
                    std::hash::BuildHasherDefault<AddressHash>,
                > = std::collections::HashMap::with_capacity_and_hasher(
                    ops.len() + uploads.len() + 2,
                    Default::default(),
                );
                // 1. Pre-uploads replacing CPU refreshes on conflicting non-carded buffers.
                for (ui, u) in uploads.iter().enumerate() {
                    for (ii, (dst, _)) in u.items.iter().enumerate() {
                        let d_raw = dst.buffer.as_raw() as usize;
                        state_map
                            .entry(d_raw)
                            .or_insert((BufRef::UploadDst(ui, ii), CrossBufState::CopyDest));
                    }
                }
                let mut segs: Vec<(usize, usize)> = Vec::new();
                let mut next_segs: Vec<(usize, usize)> = Vec::new();
                let mut emitter = PhysicalCopyEmitter::new(coalesce);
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
                                emitter.push(
                                    list,
                                    &dst.buffer,
                                    dst.offset(a as u64),
                                    &u.upload.buffer,
                                    (u.upload.base_offset + src_off + (a - run_from)) as u64,
                                    len,
                                );
                                bytes_copied += len;
                                pre_upload_bytes += len;
                                if u.upload.on_card {
                                    pre_up_bar_bytes += len;
                                } else {
                                    pre_up_sysram_bytes += len;
                                }
                            }
                        }
                    }
                }
                emitter.flush(list);
                // Pre-batch upload destinations whose first `ops` role is `writer`.
                if !state_map.is_empty() && !ops.is_empty() {
                    let flip = prebatch_upload_writers(
                        |k| state_map.contains_key(&k),
                        ops.iter().map(|op| (op.writer.buffer.as_raw() as usize, op.reader.buffer.as_raw() as usize)),
                    );
                    if !flip.is_empty() {
                        let mut pre_bars: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(flip.len());
                        for k in flip {
                            if let Some((buf, st)) = state_map.get_mut(&k)
                                && let Some((sb, sa, ab, aa)) = st.enter_copy_source()
                            {
                                pre_bars.push(place::borrowed_buf_barrier(res_of(*buf), sb, sa, ab, aa));
                            }
                        }
                        place::emit_buf_barriers(list7, &pre_bars);
                    }
                }
                // 2. Cross-shadow GPU-to-GPU copies from in-flight writers to readers.
                for (i, op) in ops.iter().enumerate() {
                    let mut step_bars: [std::mem::MaybeUninit<D3D12_BUFFER_BARRIER>; 2] =
                        [std::mem::MaybeUninit::uninit(), std::mem::MaybeUninit::uninit()];
                    let mut step_n = 0usize;
                    let w_raw = op.writer.buffer.as_raw() as usize;
                    match state_map.entry(w_raw) {
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            if let Some((sb, sa, ab, aa)) = e.get_mut().1.enter_copy_source() {
                                step_bars[step_n].write(place::borrowed_buf_barrier(&op.writer.buffer, sb, sa, ab, aa));
                                step_n += 1;
                            }
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert((BufRef::OpWriter(i), CrossBufState::CopySource));
                        }
                    }
                    let r_raw = op.reader.buffer.as_raw() as usize;
                    match state_map.entry(r_raw) {
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            if let Some((sb, sa, ab, aa)) = e.get_mut().1.enter_copy_dest() {
                                step_bars[step_n].write(place::borrowed_buf_barrier(&op.reader.buffer, sb, sa, ab, aa));
                                step_n += 1;
                            }
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert((BufRef::OpReader(i), CrossBufState::CopyDest));
                        }
                    }
                    if step_n > 0 {
                        emitter.flush(list);
                        let bars = std::slice::from_raw_parts(step_bars.as_ptr().cast(), step_n);
                        place::emit_buf_barriers(list7, bars);
                    }
                    let len = (op.hi - op.lo) as u64;
                    emitter.push(
                        list,
                        &op.reader.buffer,
                        op.reader.offset(op.lo as u64),
                        &op.writer.buffer,
                        op.writer.offset(op.lo as u64),
                        len,
                    );
                    bytes_copied += len;
                }
                emitter.flush(list);
                emitter.record_stats();
                // 3. Re-hash carded readers so `card_check` won't mistake forwarded bytes
                // for shader writes of a later submission.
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
                        let mut to_srv: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(to_rehash.len());
                        for (reader, _) in &to_rehash {
                            let raw = reader.buffer.as_raw() as usize;
                            if let Some((_, st)) = state_map.get_mut(&raw)
                                && let Some((sb, sa, ab, aa)) = st.enter_compute_srv()
                            {
                                to_srv.push(place::borrowed_buf_barrier(&reader.buffer, sb, sa, ab, aa));
                            }
                        }
                        place::emit_buf_barriers(list7, &to_srv);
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
                // 4. End-of-list Enhanced barriers: flush remaining `COPY_DEST` writes
                // to `BUF_SYNC_ALL / COMMON` and issue read-only WAR syncs (`BUF_SYNC_WRITERS / COMMON`)
                // for readers/sources with zero ROP/RTV/DSV stalls.
                if !state_map.is_empty() {
                    let mut done: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(state_map.len());
                    for &(buf, st) in state_map.values() {
                        let (sb, sa, ab, aa) = st.to_done();
                        done.push(place::borrowed_buf_barrier(res_of(buf), sb, sa, ab, aa));
                    }
                    place::emit_buf_barriers(list7, &done);
                }
            } else {
                let mut state_map: std::collections::HashMap<
                    usize,
                    (BufRef, D3D12_RESOURCE_STATES),
                    std::hash::BuildHasherDefault<AddressHash>,
                > = std::collections::HashMap::with_capacity_and_hasher(
                    ops.len() + uploads.len() + 2,
                    Default::default(),
                );
                // 1. Pre-uploads replacing CPU refreshes on conflicting non-carded buffers.
                // Buffers start in `COMMON` and implicitly promote to `COPY_DEST` on first
                // `CopyBufferRegion` without any explicit transition barrier (Microsoft Learn:
                // D3D12 Common State Promotion); record `COPY_DEST` in `state_map` so later
                // `COPY_DEST -> COPY_SOURCE` or end-of-list `-> COMMON` stays tracked.
                for (ui, u) in uploads.iter().enumerate() {
                    for (ii, (dst, _)) in u.items.iter().enumerate() {
                        let d_raw = dst.buffer.as_raw() as usize;
                        state_map
                            .entry(d_raw)
                            .or_insert((BufRef::UploadDst(ui, ii), D3D12_RESOURCE_STATE_COPY_DEST));
                    }
                }
                let mut segs: Vec<(usize, usize)> = Vec::new();
                let mut next_segs: Vec<(usize, usize)> = Vec::new();
                let mut emitter = PhysicalCopyEmitter::new(coalesce);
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
                                emitter.push(
                                    list,
                                    &dst.buffer,
                                    dst.offset(a as u64),
                                    &u.upload.buffer,
                                    (u.upload.base_offset + src_off + (a - run_from)) as u64,
                                    len,
                                );
                                bytes_copied += len;
                                pre_upload_bytes += len;
                                if u.upload.on_card {
                                    pre_up_bar_bytes += len;
                                } else {
                                    pre_up_sysram_bytes += len;
                                }
                            }
                        }
                    }
                }
                emitter.flush(list);
                // 2. Cross-shadow GPU-to-GPU copies from in-flight writers to readers.
                for (i, op) in ops.iter().enumerate() {
                    let w_raw = op.writer.buffer.as_raw() as usize;
                    match state_map.entry(w_raw) {
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            let cur = &mut e.get_mut().1;
                            if *cur != D3D12_RESOURCE_STATE_COPY_SOURCE {
                                emitter.flush(list);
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
                                emitter.flush(list);
                                crate::barstat::rb(list, &[transition(&op.reader.buffer, *cur, D3D12_RESOURCE_STATE_COPY_DEST)]);
                                *cur = D3D12_RESOURCE_STATE_COPY_DEST;
                            }
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            // Implicit promotion from `COMMON` to `COPY_DEST` on `CopyBufferRegion`.
                            e.insert((BufRef::OpReader(i), D3D12_RESOURCE_STATE_COPY_DEST));
                        }
                    }
                    let len = (op.hi - op.lo) as u64;
                    emitter.push(
                        list,
                        &op.reader.buffer,
                        op.reader.offset(op.lo as u64),
                        &op.writer.buffer,
                        op.writer.offset(op.lo as u64),
                        len,
                    );
                    bytes_copied += len;
                }
                emitter.flush(list);
                emitter.record_stats();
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
            }
        if pre_up_bar_bytes != 0 {
            BAR_DIAG[BD_PRE_UP_BAR_BYTES].fetch_add(pre_up_bar_bytes, Ordering::Relaxed);
        }
        if pre_up_sysram_bytes != 0 {
            BAR_DIAG[BD_PRE_UP_SYSRAM_BYTES].fetch_add(pre_up_sysram_bytes, Ordering::Relaxed);
        }
        Ok((bytes_copied, pre_upload_bytes, rehashed))
    }
}

fn store_recorded(
    ops: &[CrossOp],
    uploads: Vec<PreUpload>,
    slot: CrossSlot,
    prelude: Option<Prelude>,
    bytes_copied: u64,
    pre_upload_bytes: u64,
    rehashed: u64,
) {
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
    STATS[14].fetch_add(pre_upload_bytes, Ordering::Relaxed);
}

/// Fuses `cross_copy` directly onto the tail of an open `card_sync` command list
/// (`W3-C1`), eliminating a separate `CROSS_WORK` allocator/list reset, close,
/// and `ExecuteCommandLists` list-slot boundary while keeping `card_sync` ->
/// `cross_copy` GPU order and identical Enhanced Barriers.
///
/// # Safety
/// Same as [`record_body_on_open_list`]; `list` must be open and submitted on
/// the same flight whose `Flight.cross` holds the `CrossWork` paired with `slot`.
pub(super) unsafe fn record_on_open_list(
    host: &Host,
    list: &ID3D12GraphicsCommandList,
    ops: &[CrossOp],
    uploads: Vec<PreUpload>,
    slot: CrossSlot,
) -> windows::core::Result<()> {
    if ops.is_empty() && uploads.is_empty() {
        return Ok(());
    }
    // SAFETY: caller upholds `record_body_on_open_list`'s invariants.
    let (bytes_copied, pre_upload_bytes, rehashed) =
        unsafe { record_body_on_open_list(host, list, ops, &uploads)? };
    store_recorded(ops, uploads, slot, None, bytes_copied, pre_upload_bytes, rehashed);
    Ok(())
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
    // SAFETY: `prelude` came from `CROSS_WORK` (only returned after its GPU
    // fence completed) or was freshly created; every `Shadow` buffer and
    // transient `PreUpload` buffer is live and kept in `Recorded` until this
    // flight's GPU fence completes, starts in `COMMON` (`GENERIC_READ` for
    // uploads), and every offset+length lies inside its buffer.
    let recorded = unsafe {
        (|| -> windows::core::Result<(ID3D12CommandList, u64, u64, u64)> {
            crate::cardmeter::cancel_list(list);
            allocator.Reset()?;
            list.Reset(allocator, None)?;
            let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
            let (bytes_copied, pre_upload_bytes, rehashed) =
                record_body_on_open_list(host, list, ops, &uploads)?;
            crate::cardmeter::end(list, timed);
            list.Close()?;
            let cl: ID3D12CommandList = list.cast()?;
            Ok((cl, bytes_copied, pre_upload_bytes, rehashed))
        })()
    };
    let (cl, bytes_copied, pre_upload_bytes, rehashed) = match recorded {
        Ok(res) => res,
        Err(e) => {
            crate::cardmeter::cancel_list(list);
            fail(format_args!("cross-shadow GPU copy list could not be recorded ({e})"))
        }
    };
    store_recorded(ops, uploads, slot, Some(prelude), bytes_copied, pre_upload_bytes, rehashed);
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
        if let Some(prelude) = rec.prelude {
            crate::cardmeter::cancel_list(&prelude.1);
            CROSS_WORK.lock().unwrap_or_else(|e| e.into_inner()).push(prelude);
        }
    }
}

pub(super) fn log(frames: f64) {
    let s: [u64; 17] = std::array::from_fn(|i| STATS[i].swap(0, Ordering::Relaxed));
    if s.iter().all(|&n| n == 0) {
        return;
    }
    let ow: [u64; 5] = std::array::from_fn(|i| OTHER_WAIT_WHY[i].swap(0, Ordering::Relaxed));
    let bd: [u64; 9] = std::array::from_fn(|i| BAR_DIAG[i].swap(0, Ordering::Relaxed));
    let (bar_live_slabs, bar_retained_slabs) = {
        let ring = CROSS_RING.lock().unwrap_or_else(|e| e.into_inner());
        let mut live = 0usize;
        let mut retained = 0usize;
        for slab in ring.iter().flatten() {
            if slab.on_card {
                retained += 1;
                if !slab.state.live.is_empty() {
                    live += 1;
                }
            }
        }
        (live, retained)
    };
    tracing::info!(
        "cross-shadow GPU syncs per frame (VICTORY_CROSS_SHADOW_SYNC=1): {:.2} ops ({:.1} KB total, {:.1} KB pre-up [bar={:.1} KB sysram={:.1} KB], BAR {} MB, bar_live_slabs={}, bar_retained_slabs={}, bar_alloc_fail={}, bar_budget_reject={}, bar_ring_full={}, bar_large_dedicated_fallback={}, w_bars_overflow={}, copy_regions={:.1}->{:.1}) in {:.2} submissions; \
         {:.2} fallback waits ({:.2} other: land={:.2} bk={:.2} tb={:.2} own={:.2} lw={:.2}), {:.2} non-carded fence waits, {:.2} pre-uploads, {:.2} reader rehashes, \
         {:.2} join_cross_raw, {:.2} intra_cuts ({:.2} spliced, {:.2} mid_batches), {:.2} intra_part_raw, {:.2} same_list_raw ({:.2} synced, {:.1} KB)",
        s[0] as f64 / frames,
        s[1] as f64 / 1024.0 / frames,
        s[14] as f64 / 1024.0 / frames,
        bd[BD_PRE_UP_BAR_BYTES] as f64 / 1024.0 / frames,
        bd[BD_PRE_UP_SYSRAM_BYTES] as f64 / 1024.0 / frames,
        BAR_CROSS_BYTES.load(Ordering::Relaxed) >> 20,
        bar_live_slabs,
        bar_retained_slabs,
        bd[BD_BAR_ALLOC_FAIL],
        bd[BD_BAR_BUDGET_REJECT],
        bd[BD_BAR_RING_FULL],
        bd[BD_BAR_LARGE_FALLBACK],
        bd[BD_W_BARS_OVERFLOW],
        bd[BD_COPY_REGIONS_RAW] as f64 / frames,
        bd[BD_COPY_REGIONS_MERGED] as f64 / frames,
        s[2] as f64 / frames,
        s[3] as f64 / frames,
        s[7] as f64 / frames,
        ow[0] as f64 / frames,
        ow[1] as f64 / frames,
        ow[2] as f64 / frames,
        ow[3] as f64 / frames,
        ow[4] as f64 / frames,
        s[4] as f64 / frames,
        s[6] as f64 / frames,
        s[5] as f64 / frames,
        s[8] as f64 / frames,
        s[11] as f64 / frames,
        s[15] as f64 / frames,
        s[16] as f64 / frames,
        s[9] as f64 / frames,
        s[10] as f64 / frames,
        s[12] as f64 / frames,
        s[13] as f64 / 1024.0 / frames,
    );
    if crate::watch::prof_refresh() {
        let w: [u64; 12] = std::array::from_fn(|i| NC_WAIT_WHY[i].swap(0, Ordering::Relaxed));
        if w[..10].iter().any(|&n| n != 0) {
            tracing::info!(
                "nc_wait_why/f: writers={:.2} cap_a={:.2} c_gpu_wr={:.2} c_land={:.2} c_nopre={:.2} c_run={:.2} c_ta={:.2} c_inp={:.2} c_dirty={:.2} alloc_def={:.2} (max_sh={}KB max_dirty={}KB)",
                w[0] as f64 / frames,
                w[1] as f64 / frames,
                w[2] as f64 / frames,
                w[3] as f64 / frames,
                w[4] as f64 / frames,
                w[5] as f64 / frames,
                w[6] as f64 / frames,
                w[7] as f64 / frames,
                w[8] as f64 / frames,
                w[9] as f64 / frames,
                w[10],
                w[11],
            );
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/cross.rs"]
mod tests;
