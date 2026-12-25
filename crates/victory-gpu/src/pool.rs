//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a staging/upload block; pieces of more than half of one are not pooled.
const BLOCK: u64 = 64 << 20;
/// Bytes of a `SHARED` L0 CPU-buffer pool block (`16 MiB` fits `4 × BUFFER_MOST`
/// (`4 MiB`) while cutting L0 system-RAM commit amplification 4× vs `64 MiB` on
/// PC spill).
const SHARED_BLOCK: u64 = 16 << 20;
/// Bytes of a large (`> 512 KiB`, 64 KiB-aligned) streamed-texture block
/// (`16 MiB` holds `2..16` multi-MB mip textures with zero `64–512 KiB`
/// survivor/mip-churn contamination).
const TEX_BLOCK: u64 = 16 << 20;
/// Upper byte bound (`512 KiB`) for the medium 64 KiB-aligned texture pool
/// (`MED_TEXTURES`), isolating `64–512 KiB` decals/detail maps and `held_only()`
/// partial-mip churn from `1–8 MiB` world textures.
const MED_TEX_MAX: u64 = 512 << 10;
/// Bytes of a medium (`<= 512 KiB`, 64 KiB-aligned) streamed-texture block.
const MED_TEX_BLOCK: u64 = 8 << 20;
/// Bytes of a small (4 KiB-aligned, `<= 64 KiB`) streamed-texture block (`4 MiB`
/// halves per-survivor pinning amplification vs `8 MiB` on the 88% small class).
const SMALL_TEX_BLOCK: u64 = 4 << 20;
/// Device-local UAV buffer pool block size (16 MiB) and max pooled item size (4 MiB).
const BUF_BLOCK: u64 = 16 << 20;
const BUF_MAX_ITEM: u64 = 4 << 20;
const BUF_ALIGN: u64 = 64 << 10;
const BUF_SPARE_KEPT: usize = 1;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// Default Green-zone cap on empty 16 MiB blocks kept in `TEXTURES` (96 MiB)
/// when `VICTORY_SPARE_BLOCKS` is unset.
const TEXTURE_SPARE_CAP: usize = 6;
/// Default Green-zone cap on empty 8 MiB blocks kept in `MED_TEXTURES` (32 MiB)
/// when `VICTORY_SPARE_BLOCKS` is unset.
const MED_SPARE_CAP: usize = 4;
/// Default Green-zone cap on empty 4 MiB blocks kept in `SMALL` (24 MiB)
/// when `VICTORY_SPARE_BLOCKS` is unset.
const SMALL_SPARE_CAP: usize = 6;
/// The same of blocks of staging buffers, which are the PC's memory. Keep
/// this cache to 128 MiB of host RAM while idle;
/// host-memory pressure reduces it further to one block or none.
const STAGING_KEPT: usize = 2;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
// CPU-visible pools must never inherit the texture/VRAM spare budget on
// their allocation path. Publish these even if a pool is busy during room().
static STAGING_SPARES: AtomicUsize = AtomicUsize::new(SPARE);
static BUFFER_SPARES: AtomicUsize = AtomicUsize::new(SPARE);
static LOCAL_UAV_SPARES: AtomicUsize = AtomicUsize::new(BUF_SPARE_KEPT);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 %, else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let host_low = crate::residency::host_room_low() || crate::ram::should_trim_spares();
    let zone = crate::host::vram_zone(memory);
    let limit = if host_low { SPARE } else { spares(memory, !pressure) };
    // Scale empty texture blocks with VRAM budget (12 blocks = 768 MiB on 24 GiB
    // instead of keeping 64 empty blocks = 4 GiB of VRAM + Windows commit across
    // save reloads) unless `VICTORY_SPARE_BLOCKS` was explicitly set.
    let explicit_spare = std::env::var_os("VICTORY_SPARE_BLOCKS").is_some();
    let critical = crate::residency::critical_commit();
    let texture_limit = {
        let base = if explicit_spare {
            limit
        } else {
            texture_spares(memory, limit, Some(ahead()))
        };
        if !critical && zone == crate::host::VramZone::Yellow {
            base.max(1)
        } else {
            base
        }
    };
    SPARES.store(texture_limit, Ordering::Relaxed);
    let (staging_limit, buffers_limit) = host_spares(limit, pressure, host_low, critical);
    STAGING_SPARES.store(staging_limit, Ordering::Relaxed);
    BUFFER_SPARES.store(buffers_limit, Ordering::Relaxed);
    let (local_uav_limit, local_uav_cap) = local_uav_budget(memory, critical);
    LOCAL_UAV_SPARES.store(local_uav_limit, Ordering::Relaxed);
    crate::host::trim_spare_local_uavs_to(local_uav_cap);
    let tick = now();
    trim_upload_recycle(
        tick,
        upload_recycle_cap(crate::residency::physical_free(), host_low, critical),
    );
    let (drop_bytes, max_drop, min_idle_ms) = if critical || zone == crate::host::VramZone::Red {
        (128u64 << 20, 4usize, 2_000u64)
    } else {
        (64u64 << 20, 2usize, 10_000u64)
    };
    // A full pool can become idle while another subsystem needs the VRAM.
    // Rate-limit block destruction by bytes (`64 MiB/sweep` Green, `128 MiB/sweep`
    // Red/critical) so smaller `8 MiB`/`4 MiB` blocks drain at the same byte rate
    // without causing synchronous `CreateHeap`/WDDM storms.
    let med_limit = if explicit_spare {
        texture_limit
    } else {
        texture_limit.min(MED_SPARE_CAP)
    };
    let small_limit = if explicit_spare {
        texture_limit
    } else {
        texture_limit.min(SMALL_SPARE_CAP)
    };
    let tex_drop = (drop_bytes / TEX_BLOCK).max(max_drop as u64) as usize;
    let med_drop = (drop_bytes / MED_TEX_BLOCK).max(max_drop as u64) as usize;
    let small_drop = (drop_bytes / SMALL_TEX_BLOCK).max(max_drop as u64) as usize;
    let mut retired_heaps: Vec<(ID3D12Heap, u64)> = Vec::new();
    if let Ok(mut pool) = TEXTURES.try_lock() {
        let bs = pool.block_size;
        retired_heaps.extend(pool.reclaim_paced_take(tick, texture_limit, true, tex_drop, min_idle_ms).into_iter().map(|h| (h, bs)));
    }
    if let Ok(mut pool) = MED_TEXTURES.try_lock() {
        let bs = pool.block_size;
        retired_heaps.extend(pool.reclaim_paced_take(tick, med_limit, true, med_drop, min_idle_ms).into_iter().map(|h| (h, bs)));
    }
    if let Ok(mut pool) = SMALL.try_lock() {
        let bs = pool.block_size;
        retired_heaps.extend(pool.reclaim_paced_take(tick, small_limit, true, small_drop, min_idle_ms).into_iter().map(|h| (h, bs)));
    }
    refresh_hud_texture_stats();
    if let Ok(mut pool) = LOCAL_UAVS.try_lock() {
        let bs = pool.block_size;
        retired_heaps.extend(pool.reclaim_paced_take(tick, local_uav_limit, true, max_drop, min_idle_ms).into_iter().map(|h| (h, bs)));
    }
    // Lower residency priority and hand retired empty heaps to `victory-heap-release`
    // strictly off-lock so WDDM teardown never stalls pool locks or frame threads.
    if !retired_heaps.is_empty() {
        let device = crate::host::host().map(|h| h.device.clone());
        for (heap, bytes) in retired_heaps {
            if let Some(dev) = device.as_ref() {
                crate::residency::lower_retired_heap(dev, &heap);
            }
            crate::heap_release::defer_heap(heap, bytes);
        }
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        pool.reclaim_paced(tick, staging_limit, true, max_drop, min_idle_ms);
    }
    for buffers in [&UPLOADS, &SHARED] {
        if let Ok(mut pool) = buffers.try_lock() {
            pool.reclaim_paced(tick, buffers_limit, true, max_drop, min_idle_ms);
        }
    }
    if stats_on() {
        static ASKED: AtomicU64 = AtomicU64::new(0);
        if ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(5) {
            stats();
        }
    }
}

fn texture_spares(memory: Option<[u64; 4]>, limit: usize, ripe_ahead: Option<usize>) -> usize {
    match (memory, ripe_ahead) {
        (Some([budget, ..]), Some(ripe_ahead)) => {
            // Ripe::now and Pool::rested share SPARES. Cap default Green-zone
            // empty blocks to `TEXTURE_SPARE_CAP` (192 MiB) while still
            // honoring explicit `VICTORY_RIPE_BLOCKS` (`ripe_ahead`).
            let cap = (TEXTURE_SPARE_CAP as u64).max(ripe_ahead as u64);
            let scaled = (budget / 32 / BLOCK)
                .max(ripe_ahead as u64)
                .max(STAGING_KEPT as u64)
                .min(cap)
                .min(SPARE_KEPT as u64);
            limit.min(scaled as usize)
        }
        _ => limit,
    }
}

/// The independent idle-block budgets for CPU-visible storage. No live
/// allocations or pieces still within REST are affected.
fn host_spares(texture_limit: usize, pressure: bool, host_low: bool, critical: bool) -> (usize, usize) {
    if critical {
        (0, 0)
    } else if pressure || host_low {
        (1, 1)
    } else {
        (texture_limit.min(STAGING_KEPT), BUFFERS_KEPT)
    }
}

/// Whether VRAM is in the `Green` pressure zone with comfortable headroom
/// for keeping device-local spare heaps and UAV buffers warm.
#[cfg_attr(not(test), allow(dead_code))]
fn vram_has_room(memory: Option<[u64; 4]>) -> bool {
    match memory {
        Some([budget, used, ..]) if budget > 0 => {
            crate::host::vram_zone_step(crate::host::VramZone::Green, budget, used)
                == crate::host::VramZone::Green
        }
        _ => false,
    }
}

/// Idle-block count and spare-buffer byte cap for VRAM-resident `DEFAULT`-heap
/// UAV pools. Uses unified [`crate::host::VramZone`] so `Yellow` keeps `>= 1`
/// warm spare block (preventing `CreateHeap` WDDM stalls) while `Red`/critical
/// releases to `0`.
fn local_uav_budget(memory: Option<[u64; 4]>, critical: bool) -> (usize, u64) {
    if critical {
        return (0, 0);
    }
    let Some([budget, used, ..]) = memory else {
        return (0, 32 << 20);
    };
    if budget == 0 {
        return (0, 32 << 20);
    }
    match crate::host::vram_zone_step(crate::host::current_vram_zone(), budget, used) {
        crate::host::VramZone::Green => (BUF_SPARE_KEPT, 32 << 20),
        crate::host::VramZone::Yellow => (1, 32 << 20),
        crate::host::VramZone::Red => (0, 16 << 20),
    }
}

/// Total VRAM bytes currently backed by `LOCAL_UAVS` 16 MiB blocks (`hostmem` Track E).
pub(crate) fn local_uavs_bytes() -> u64 {
    LOCAL_UAVS
        .try_lock()
        .map_or(0, |p| (p.blocks.len() as u64).saturating_mul(BUF_BLOCK))
}

/// Minimum available physical RAM (`2 GiB`) required to keep the `8 MiB`
/// persistently-mapped upload recycle cache warm; below this, trim to `0` so
/// 32 GiB hosts never push Windows into standby-list / page-file stalls.
const UPLOAD_RECYCLE_MIN_PHYS_FREE: u64 = 2 << 30;

/// Byte cap for the persistently-mapped recycled upload buffer cache (`8 MiB`
/// when `avail_phys >= 2 GiB` and `!host_low && !critical`, else `0`).
fn upload_recycle_cap(physical_free: u64, host_low: bool, critical: bool) -> u64 {
    if host_low
        || critical
        || (physical_free > 0 && physical_free < UPLOAD_RECYCLE_MIN_PHYS_FREE)
    {
        0
    } else {
        UPLOAD_RECYCLE_CAP
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && budget > 0 => {
            match crate::host::vram_zone_step(crate::host::current_vram_zone(), budget, used) {
                crate::host::VramZone::Green => spare_kept(),
                crate::host::VramZone::Yellow => SPARE,
                crate::host::VramZone::Red => 0,
            }
        }
        _ => SPARE,
    }
}

/// Empty blocks let go to Windows, and their bytes, since the start (both
/// pools: a texture block and a staging block are the PC's memory alike).
static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn let_go() -> [u64; 2] {
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed)]
}

/// [`SPARE_KEPT`], or `VICTORY_SPARE_BLOCKS` (from [`SPARE`] to it): the
/// empty blocks of textures kept while the card has room. They are the
/// card's memory, which the system counts against the PC's commit: 64 of
/// them are 4 GiB.
fn spare_kept() -> usize {
    static KEPT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| {
        std::env::var("VICTORY_SPARE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(SPARE_KEPT, |n| n.clamp(SPARE, SPARE_KEPT))
    })
}

/// How many empty blocks of textures are kept now, for the log.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn spares_now() -> usize {
    SPARES.load(Ordering::Relaxed)
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

const DEFAULT_RIPE_BLOCKS: usize = 12;

/// Whether textures' uploads take their memory from the staging pool
/// (`VICTORY_STAGING_POOL`; default on, even with `VICTORY_TEXTURE_POOL=0`;
/// `0`: as the texture pool is). With the texture pool off it was off too, and
/// every upload made a committed upload buffer of its own in system memory and
/// waited for it to be resident: on a 16 GB PC 157,000-175,000 residency waits
/// (52 s) against 31,000 (25 s) in the same room, 34.6 s of making staging
/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| {
        let unset = if cfg!(test) { DEFAULT_RIPE_BLOCKS } else { 0 };
        std::env::var("VICTORY_RIPE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(unset)
    })
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
    /// Bytes of its pieces taken and not free again (resting ones count).
    held: u64,
    /// Timestamp (ms) when this block became completely empty (`0` while held).
    empty_since: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Size of each heap/buffer block in bytes (`BLOCK` or `BUF_BLOCK`).
    block_size: u64,
    /// Bytes in the free ranges of retained blocks.
    free_bytes: u64,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    budget: &'static AtomicUsize,
    retry_growth_at: u64,
    /// Blocks being made ahead by a thread outside the lock ([`take_from`]),
    /// counted as empty ones so that no two threads make the same one.
    making_ahead: usize,
}

impl<B: Clone> Pool<B> {
    #[cfg(test)]
    const fn new(most: usize) -> Pool<B> {
        Self::with_budget(most, &SPARES)
    }

    const fn with_budget(most: usize, budget: &'static AtomicUsize) -> Pool<B> {
        Self::with_budget_and_block(most, budget, BLOCK)
    }

    const fn with_budget_and_block(most: usize, budget: &'static AtomicUsize, block_size: u64) -> Pool<B> {
        Pool { blocks: Vec::new(), block_size, free_bytes: 0, resting: VecDeque::new(), spare: 0, most, budget, retry_growth_at: 0, making_ahead: 0 }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    /// (`make` runs with the pool borrowed; the pools of the process are
    /// taken from with [`take_from`], which makes blocks with their lock let go.)
    #[cfg(test)]
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    #[cfg(test)]
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        let (i, start) = match self.cut(len, align, now, ripe)? {
            Some(found) => found,
            None => {
                if !self.may_grow(now) {
                    return None;
                }
                let Some(memory) = make() else {
                    self.failed_growth(now);
                    return None;
                };
                self.add_and_cut(memory, ripe.started, len, align)?
            }
        };
        if self.short_ahead(now, ripe) {
            match make() {
                Some(memory) => {
                    self.add(memory, ripe.started);
                }
                None => self.failed_growth(now),
            }
        }
        self.taken(i, start, len, ripe)
    }

    /// Where a piece of `len` bytes was cut from a block there is: `None`
    /// if it is never pooled, `Some(None)` if no block has room.
    fn cut(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> Option<Option<(usize, u64)>> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { self.block_size } else { self.block_size / 2 } {
            return None;
        }
        self.rested(now);
        let mut found = None;
        // The fullest block with room first.
        let mut order: Vec<usize> = (0..self.blocks.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(self.blocks[i].as_ref().map_or(0, |b| b.held)));
        for i in order {
            if let Some(block) = self.blocks[i].as_mut()
                && ripe.is(block)
                && let Some(start) = block.free.take(len, align)
            {
                found = Some((i, start));
                break;
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        if let Some((i, _)) = found {
            self.free_bytes -= len;
            if let Some(block) = self.blocks[i].as_mut() {
                block.empty_since = 0;
            }
        }
        Some(found)
    }

    /// Whether a block may be made now: a failed 64 MiB block must not
    /// trigger another driver call for each small texture. Existing free
    /// ranges remain usable during backoff.
    fn may_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    fn failed_growth(&mut self, now: u64) {
        self.retry_growth_at = now.saturating_add(500);
    }

    /// Adds a block just made and cuts the piece from it.
    fn add_and_cut(&mut self, memory: B, made: u64, len: u64, align: u64) -> Option<(usize, u64)> {
        let i = self.add(memory, made);
        let block = self.blocks[i].as_mut()?;
        let start = block.free.take(len, align)?;
        block.empty_since = 0;
        self.free_bytes -= len;
        Some((i, start))
    }

    /// Whether a block is to be made ahead: fewer are empty (or being made)
    /// than are wanted.
    fn short_ahead(&self, now: u64, ripe: Ripe) -> bool {
        ripe.ahead > 0
            && self.may_grow(now)
            && self.blocks.iter().flatten().filter(|b| b.free.whole(self.block_size)).count() + self.making_ahead < ripe.ahead
    }

    /// The piece cut at `start` of block `i`, its memory, and whether it was
    /// used before.
    fn taken(&mut self, i: usize, start: u64, len: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let block = self.blocks[i].as_mut()?;
        if ripe.ahead > 0 && !ripe.is(block) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
            }
        }
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        block.held += len;
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        let now_ts = crate::host::now_ms();
        self.blocks[i] = Some(Block {
            memory,
            free: Ranges::new(self.block_size),
            used_to: 0,
            made,
            since: now_ts,
            held: 0,
            empty_since: now_ts.max(1),
        });
        self.free_bytes += self.block_size;
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Returns an UNUSED reservation directly back to its block's free list
    /// without waiting `REST` (safe because no D3D12 resource was ever placed
    /// on it).
    fn release_unused(&mut self, piece: Piece) {
        if let Some(block) = self.blocks.get_mut(piece.block).and_then(Option::as_mut) {
            block.free.give(piece.start, piece.len);
            block.held = block.held.saturating_sub(piece.len);
            self.free_bytes += piece.len;
            if block.held == 0 {
                block.empty_since = crate::host::now_ms().max(1);
            }
        }
    }

    /// Strict no-growth allocation from an already-resident block (`P0-B2`):
    /// never calls `make()` and never triggers `short_ahead()`.
    fn take_reuse_only(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let (i, start) = self.cut(len, align, now, ripe)??;
        self.taken(i, start, len, ripe)
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, self.budget.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        self.reclaim_paced(now, limit, sweep, usize::MAX, 0);
    }

    /// Reclaims rested pieces and drops excess empty blocks, rate-limited by
    /// `max_drop` blocks per call and requiring each dropped block to have been
    /// continuously empty for at least `min_idle_ms`.
    fn reclaim_paced(&mut self, now: u64, limit: usize, sweep: bool, max_drop: usize, min_idle_ms: u64) {
        let _ = self.reclaim_paced_take(now, limit, sweep, max_drop, min_idle_ms);
    }

    fn reclaim_paced_take(
        &mut self,
        now: u64,
        limit: usize,
        sweep: bool,
        max_drop: usize,
        min_idle_ms: u64,
    ) -> Vec<B> {
        let mut evicted = Vec::new();
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                self.free_bytes += piece.len;
                block.held = block.held.saturating_sub(piece.len);
                if block.free.whole(self.block_size) {
                    if block.empty_since == 0 {
                        block.empty_since = now.max(1);
                    }
                    any = true;
                }
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            let mut dropped = 0;
            for slot in &mut self.blocks {
                if let Some(b) = slot.as_mut()
                    && b.free.whole(self.block_size)
                {
                    if b.empty_since == 0 {
                        b.empty_since = now.max(1);
                    }
                    spare += 1;
                    if spare > most
                        && dropped < max_drop
                        && (min_idle_ms == 0 || now.saturating_sub(b.empty_since) >= min_idle_ms)
                    {
                        if let Some(gone) = slot.take() {
                            evicted.push(gone.memory);
                        }
                        self.free_bytes -= self.block_size;
                        LET_GO[0].fetch_add(1, Ordering::Relaxed);
                        LET_GO[1].fetch_add(self.block_size, Ordering::Relaxed);
                        dropped += 1;
                    }
                }
            }
        }
        evicted
    }

    #[cfg(any(test, feature = "diagnostics"))]
    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    /// What the blocks hold now, for [`stats`].
    fn census(&self) -> Census {
        let mut c = Census::default();
        for block in self.blocks.iter().flatten() {
            c.blocks += 1;
            c.empty += u64::from(block.free.whole(self.block_size));
            let mut free = 0;
            for &len in block.free.0.values() {
                free += len;
                c.ranges += 1;
                c.largest = c.largest.max(len);
                if len >= 1 << 20 {
                    c.wide += len;
                }
            }
            c.free += free;
            // (Pieces that rest count as taken: they are not free yet.)
            c.full[((self.block_size - free) * 4 / self.block_size).min(3) as usize] += 1;
        }
        c.resting = self.resting.iter().map(|(_, piece)| piece.len).sum();
        c
    }

    /// The blocks by how full they are: under a quarter, a quarter to a
    /// half, a half to three quarters, and more.
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    fn fullness(&self) -> [u64; 4] {
        let mut n = [0u64; 4];
        for block in self.blocks.iter().flatten() {
            n[((block.held * 4 / self.block_size) as usize).min(3)] += 1;
        }
        n
    }
}

/// Whether a piece is cut from the fullest block that has room for it
/// (`VICTORY_POOL_FULLEST=0`: from the first one, as before). Cut from the
/// first one, new textures filled the holes old ones left in every block, so
/// that a block was seldom empty and let go: in run f-s1 the texture blocks
/// A pool's blocks at one moment: how many there are and how many of them
/// are empty; the bytes free in them now, in how many ranges, the largest of
/// those, and the bytes in ranges of 1 MiB and more; the bytes of pieces
/// given back that rest; and the blocks by how full they are, in quarters.
#[derive(Default)]
struct Census {
    blocks: u64,
    empty: u64,
    free: u64,
    ranges: u64,
    largest: u64,
    wide: u64,
    resting: u64,
    full: [u64; 4],
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> =
    Mutex::new(Pool::with_budget_and_block(SPARE_KEPT, &SPARES, TEX_BLOCK));
/// Dedicated 8 MiB blocks for medium (`<= 512 KiB`, 64 KiB-aligned) textures
/// so small decals and `held_only()` partial-mip churn never pin `16 MiB`
/// multi-MB world-texture blocks.
static MED_TEXTURES: Mutex<Pool<ID3D12Heap>> =
    Mutex::new(Pool::with_budget_and_block(SPARE_KEPT, &SPARES, MED_TEX_BLOCK));
/// Blocks of their own for the textures placed at multiples of 4 KiB
/// ([`small_placement`], [`small_apart`]).
static SMALL: Mutex<Pool<ID3D12Heap>> =
    Mutex::new(Pool::with_budget_and_block(SPARE_KEPT, &SPARES, SMALL_TEX_BLOCK));

/// Whether the textures placed at multiples of 4 KiB are cut from blocks of
/// their own, never beside a texture of 64 KiB multiples
/// (`VICTORY_POOL_SMALL_APART=0`: from the same blocks, as before).
///
/// Run f-ps1 (`VICTORY_POOL_SMALL=1`, the same blocks): the house's walls
/// black from their first frame, every time, and no line in the log. A probe
/// on the card (RTX 4070 Ti SUPER) placed ten kinds of the title's small
/// textures side by side at 4 KiB, eight of a kind and one of each, and all
/// The pool a texture of `alignment` is cut from, and whether it is the
/// one of small textures.
#[cfg(test)]
fn pool_for(alignment: u64, apart: bool) -> (&'static Mutex<Pool<ID3D12Heap>>, bool) {
    let small = apart && alignment < 64 << 10;
    (if small { &SMALL } else { &TEXTURES }, small)
}

/// 3-tier size-class routing for streamed textures:
/// - `SMALL` (`4 MiB` blocks): 4 KiB-aligned small textures (`<= 64 KiB`).
/// - `MED_TEXTURES` (`8 MiB` blocks): 64 KiB-aligned medium textures (`<= 512 KiB`).
/// - `TEXTURES` (`16 MiB` blocks): large (`> 512 KiB`, `1–8 MiB`) mip textures.
fn texture_pool_for(size: u64, alignment: u64, apart: bool) -> (&'static Mutex<Pool<ID3D12Heap>>, u64) {
    if apart && alignment < (64 << 10) {
        (&SMALL, SMALL_TEX_BLOCK)
    } else if size <= MED_TEX_MAX {
        (&MED_TEXTURES, MED_TEX_BLOCK)
    } else {
        (&TEXTURES, TEX_BLOCK)
    }
}

/// Pure tier classifier (`0 = SMALL`, `1 = MED`, `2 = LARGE`) and block size
/// for unit tests verifying 3-tier size-class isolation.
#[cfg(test)]
pub(crate) fn texture_tier_for(size: u64, alignment: u64, apart: bool) -> (u8, u64) {
    if apart && alignment < (64 << 10) {
        (0, SMALL_TEX_BLOCK)
    } else if size <= MED_TEX_MAX {
        (1, MED_TEX_BLOCK)
    } else {
        (2, TEX_BLOCK)
    }
}
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::with_budget(STAGING_KEPT, &STAGING_SPARES));
static UPLOADS: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));
static SHARED: Mutex<Pool<ID3D12Heap>> =
    Mutex::new(Pool::with_budget_and_block(BUFFERS_KEPT, &BUFFER_SPARES, SHARED_BLOCK));
/// 16 MiB device-local buffer heaps for internal UAV scratch / hash / budget buffers.
static LOCAL_UAVS: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget_and_block(BUF_SPARE_KEPT, &LOCAL_UAV_SPARES, BUF_BLOCK));

/// Allocates a device-local `ALLOW_UNORDERED_ACCESS` buffer (`<= 4 MiB`)
/// placed inside a pooled 16 MiB `ALLOW_ONLY_BUFFERS` heap, avoiding both
/// per-buffer driver allocations and synchronous `host::mapped()` stalls.
pub(crate) fn local_uav_buffer(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
    if !on() || size == 0 || size > BUF_MAX_ITEM {
        return None;
    }
    let alloc = size.next_multiple_of(BUF_ALIGN);
    let (piece, heap, _) = take_from(&LOCAL_UAVS, alloc, BUF_ALIGN, || Ripe::ALL, || {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BUF_BLOCK,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation of a non-bindless device-local buffer heap.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, bytes = BUF_BLOCK, "no block of local buffer memory");
            return None;
        }
        if let Some(ref h) = heap {
            crate::residency::set_heap(device, h, crate::residency::Priority::Elevated);
            crate::hostmem::heap(crate::hostmem::Pool::Copies, h);
        }
        heap
    })?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: `piece` is exclusively owned, 64 KiB aligned inside `heap`, and
    // `heap` stays alive while any placed resource exists on it.
    let result = unsafe {
        device.CreatePlacedResource(&heap, piece.start, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made)
    };
    match (result, made) {
        (Ok(()), Some(made)) => {
            give_back_to(&made, piece, 0, &LOCAL_UAVS);
            Some(made)
        }
        _ => {
            lock(&LOCAL_UAVS).give(piece, now());
            None
        }
    }
}

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A growth callback can defer before making a driver allocation. Only
/// an allocation actually tried and refused starts the growth backoff.
enum BlockGrowth<B> {
    Deferred,
    Attempted(Option<B>),
}

/// [`Pool::take_ripe`] of a pool behind a lock, with blocks made while the
/// lock is let go. Making one is a 64 MiB heap or upload buffer, made
/// resident and waited for until it is mapped (`crate::host::resident`,
/// `crate::host::mapped`): a tenth of a millisecond to some, but over a
/// second near the card's budget (`MakeResident` waits for the system to
/// evict first). Under the lock every thread that took a texture, or gave
/// one back, waited for that.
///
/// `ripe` is asked again once a block is made: a block is ripe once the
/// submissions begun before it was made have finished, so its mark is
/// taken after the making (a mark taken before would be too low).
///
/// Two threads that both find no room may each make a block; the second
/// is a block made ahead, or a spare that [`Pool::reclaim`] lets go.
fn take_from<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    take_from_with_growth(pool, len, align, true, ripe, || BlockGrowth::Attempted(make()))
}

fn take_from_with_ahead<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    allow_ahead_growth: bool,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    take_from_with_growth(pool, len, align, allow_ahead_growth, ripe, || BlockGrowth::Attempted(make()))
}

fn take_from_with_growth<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    allow_ahead_growth: bool,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> BlockGrowth<B>,
) -> Option<(Piece, B, bool)> {
    let first = ripe();
    let mut p = lock(pool);
    let (i, start) = match p.cut(len, align, now(), first)? {
        Some(found) => found,
        None => {
            if !p.may_grow(now()) {
                return None;
            }
            drop(p);
            let made = make();
            let mark = ripe().started;
            p = lock(pool);
            let memory = match made {
                BlockGrowth::Deferred => return None,
                BlockGrowth::Attempted(Some(memory)) => memory,
                BlockGrowth::Attempted(None) => {
                    p.failed_growth(now());
                    return None;
                }
            };
            p.add_and_cut(memory, mark, len, align)?
        }
    };
    let ahead = allow_ahead_growth && p.short_ahead(now(), first);
    if ahead {
        p.making_ahead += 1;
    }
    let taken = p.taken(i, start, len, first);
    drop(p);
    if ahead {
        /// Counts the block as made (or not) even if `make` unwinds.
        struct Making<B: Clone + 'static>(&'static Mutex<Pool<B>>);
        impl<B: Clone + 'static> Drop for Making<B> {
            fn drop(&mut self) {
                let mut p = lock(self.0);
                p.making_ahead = p.making_ahead.saturating_sub(1);
            }
        }
        let making = Making(pool);
        let made = make();
        let mark = ripe().started;
        let mut p = lock(pool);
        // Counted off under the same lock the block is added under.
        std::mem::forget(making);
        p.making_ahead = p.making_ahead.saturating_sub(1);
        match made {
            BlockGrowth::Deferred => {}
            BlockGrowth::Attempted(Some(memory)) => {
                p.add(memory, mark);
            }
            BlockGrowth::Attempted(None) => p.failed_growth(now()),
        }
    }
    taken
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);
/// Cached `(total_heap_bytes, free_bytes)` across `&TEXTURES` + `&MED_TEXTURES`
/// + `&SMALL`, refreshed once per second in [`room`] so HUD sampling takes zero locks.
static HUD_TEX_POOL: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn refresh_hud_texture_stats() {
    let mut total = 0u64;
    let mut free = 0u64;
    for p in [&TEXTURES, &MED_TEXTURES, &SMALL] {
        if let Ok(guard) = p.try_lock() {
            let count = guard.blocks.iter().flatten().count() as u64;
            total = total.saturating_add(count * guard.block_size);
            free = free.saturating_add(guard.free_bytes);
        }
    }
    if total > 0 || HELD.load(Ordering::Relaxed) == 0 {
        HUD_TEX_POOL[0].store(total, Ordering::Relaxed);
        HUD_TEX_POOL[1].store(free, Ordering::Relaxed);
    }
}

/// Lock-free `(held_bytes, heap_total_bytes, free_bytes)` for the F3 HUD.
pub(crate) fn hud_texture_bytes() -> (u64, u64, u64) {
    (
        HELD.load(Ordering::Relaxed),
        HUD_TEX_POOL[0].load(Ordering::Relaxed),
        HUD_TEX_POOL[1].load(Ordering::Relaxed),
    )
}

/// Free bytes available for placement in existing texture blocks.
/// Returned pieces begin contributing when reclaim makes their ranges reusable.
pub(crate) fn texture_room() -> u64 {
    lock(&TEXTURES).free_bytes + lock(&MED_TEXTURES).free_bytes + lock(&SMALL).free_bytes
}

/// The widest free range of the texture blocks now (all 3 tiers): a texture no
/// wider is placed without a new block. Unlike [`texture_room`], pieces that
/// rest are not in it, nor is free space split into ranges too small to use.
pub(crate) fn texture_widest_free() -> u64 {
    let widest = |p: &Pool<_>| p.blocks.iter().flatten().flat_map(|b| b.free.0.values()).copied().max().unwrap_or(0);
    widest(&lock(&TEXTURES))
        .max(widest(&lock(&MED_TEXTURES)))
        .max(widest(&lock(&SMALL)))
}

/// Sample the large, medium, and small texture pools separately under their own locks.
/// A returned piece stays in its heap while resting. Free ranges can be fragmented.
/// These are logical heap bytes, independent of driver residency and process commit.
pub(crate) fn report_texture_owners() {
    let normal = lock(&TEXTURES).census();
    let med = lock(&MED_TEXTURES).census();
    let small = lock(&SMALL).census();
    let blocks = normal.blocks + med.blocks + small.blocks;
    let heap_bytes = normal.blocks * TEX_BLOCK + med.blocks * MED_TEX_BLOCK + small.blocks * SMALL_TEX_BLOCK;
    let free_bytes = normal.free + med.free + small.free;
    let resting_bytes = normal.resting + med.resting + small.resting;
    tracing::info!(blocks, heap_bytes, occupied_bytes = heap_bytes - free_bytes - resting_bytes,
        free_bytes, resting_bytes, largest_free_bytes = normal.largest.max(med.largest).max(small.largest),
        empty_blocks = normal.empty + med.empty + small.empty, "texture heap ownership");
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn memory() -> [u64; 2] {
    [
        (lock(&TEXTURES).blocks() as u64 * (TEX_BLOCK >> 20))
            + (lock(&MED_TEXTURES).blocks() as u64 * (MED_TEX_BLOCK >> 20))
            + (lock(&SMALL).blocks() as u64 * (SMALL_TEX_BLOCK >> 20)),
        lock(&STAGING).blocks() as u64 * (BLOCK >> 20),
    ]
}

/// Whether the texture blocks are counted in the log every five seconds
/// (`VICTORY_POOL_STATS=1`; off by default): how full the blocks are, how
/// their free bytes lie, the textures by the size of their pieces, and what
/// the small ones would hold at multiples of 4 KiB ([`small_placement`]),
/// which costs one more question of the host for each texture made.
///
/// What it showed on an RTX 4070 Laptop (8 GiB), Series S profile,
/// 2026-11-27, five minutes into a run with `VICTORY_POOL_SMALL=0`: 57
/// blocks (3,648 MB) for 2,387 MB of textures, 1,260 MB of them free in 1,655
/// ranges, 25 blocks less than half full and none empty; 13,363 of 15,836
/// textures in pieces of 64 KiB, and 13,748 that would hold 222 MB at
/// multiples of 4 KiB where they held 907 MB.
fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_STATS").is_some_and(|v| v == "1"))
}

/// The live textures by their piece's bytes (64 KiB and less, to 256 KiB, to
/// 1 MiB, to 4 MiB, more): how many, and the bytes.
static LIVE: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
/// The live textures that could lie at multiples of 4 KiB and do not: how
/// many, the bytes their pieces hold, and the bytes they would hold there.
static SMALLER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn class(len: u64) -> usize {
    match len {
        0..=0x1_0000 => 0,
        0x1_0001..=0x4_0000 => 1,
        0x4_0001..=0x10_0000 => 2,
        0x10_0001..=0x40_0000 => 3,
        _ => 4,
    }
}

/// A texture took `piece` (`made`) or gave it back; `small`: the bytes it
/// would hold at multiples of 4 KiB, 0 if it could not lie there or was not
/// asked ([`stats_on`]).
fn counted(piece: Piece, small: u64, made: bool) {
    let step = |counter: &AtomicU64, by: u64| {
        if made {
            counter.fetch_add(by, Ordering::Relaxed);
        } else {
            counter.fetch_sub(by, Ordering::Relaxed);
        }
    };
    let live = &LIVE[class(piece.len)];
    step(&live[0], 1);
    step(&live[1], piece.len);
    if small != 0 {
        step(&SMALLER[0], 1);
        step(&SMALLER[1], piece.len);
        step(&SMALLER[2], small);
    }
}

/// The log's line of [`stats_on`].
fn stats() {
    let c = lock(&TEXTURES).census();
    let live: [[u64; 2]; 5] = std::array::from_fn(|i| std::array::from_fn(|j| LIVE[i][j].load(Ordering::Relaxed)));
    let smaller: [u64; 3] = std::array::from_fn(|i| SMALLER[i].load(Ordering::Relaxed));
    let mb = |bytes: u64| bytes >> 20;
    tracing::info!(
        "texture blocks (VICTORY_POOL_STATS=1): {} of them ({} MB), {} MB held by {} textures, {} MB free now in {} ranges (the largest \
         {} KB; {} MB of it in ranges of 1 MiB and more), {} MB resting, {} blocks empty; blocks by how full: {} under a quarter, {} \
         under a half, {} under three quarters, {} above; textures by their piece: {} of 64 KiB ({} MB), {} to 256 KiB ({} MB), {} to \
         1 MiB ({} MB), {} to 4 MiB ({} MB), {} larger ({} MB); {} of them could lie at multiples of 4 KiB and would hold {} MB where \
         they hold {} MB",
        c.blocks,
        mb(c.blocks * TEX_BLOCK),
        mb(HELD.load(Ordering::Relaxed)),
        live.iter().map(|l| l[0]).sum::<u64>(),
        mb(c.free),
        c.ranges,
        c.largest >> 10,
        mb(c.wide),
        mb(c.resting),
        c.empty,
        c.full[0],
        c.full[1],
        c.full[2],
        c.full[3],
        live[0][0],
        mb(live[0][1]),
        live[1][0],
        mb(live[1][1]),
        live[2][0],
        mb(live[2][1]),
        live[3][0],
        mb(live[3][1]),
        live[4][0],
        mb(live[4][1]),
        smaller[0],
        mb(smaller[2]),
        mb(smaller[1]),
    );
}

/// For the memory line: texture blocks by how full they are ([`Pool::fullness`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn texture_fullness() -> [u64; 4] {
    lock(&TEXTURES).fullness()
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = take_from_with_growth(&STAGING, bytes, 512, true, || Ripe::ALL, || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return BlockGrowth::Deferred;
        }
        let made = host.upload_buffer(BLOCK).map(|(buffer, data)| {
            crate::host::name(&buffer, || "staging of textures (a block)".into());
            Upload(buffer, data)
        });
        BlockGrowth::Attempted(made)
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    /// What [`counted`] was told of it.
    small: u64,
    /// The pool the piece goes back to.
    to: &'static Mutex<Pool<ID3D12Heap>>,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            if std::ptr::eq(gone.to, &TEXTURES)
                || std::ptr::eq(gone.to, &MED_TEXTURES)
                || std::ptr::eq(gone.to, &SMALL)
            {
                HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
                counted(gone.piece, gone.small, false);
            }
            lock(gone.to).give(gone.piece, now());
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (as before; `VICTORY_POOL_SMALL=0`:
/// at multiples of 64 KiB, as every other texture).
///
/// Ported from Belobug/VIctory-Belobug-AMD c278f0d, where 64 KiB multiples
/// are the default: the two device losses of the night of 2026-11-25 with
/// the pool in that fork's report (runs steps-ab2 and start-3) faulted in
/// the same kind of texture: 256x256, block-compressed, 7 levels, placed at
/// a 4 KiB multiple that is no 64 KiB one (offsets 0x406000 and 0x3fe6000 of
/// their blocks), never used before, read by the card the moment its slot
/// was made; the descriptor's base of both lies 0xa000 into the piece, on a
/// 64 KiB multiple, and its first level of 32 KiB from there ends 0x2000
/// past the piece. Why the card faulted there is not proven; textures at
/// 64 KiB multiples have none of that, for some memory (at most 60 KiB a
/// small texture). On an RTX 2060 (driver 621.14) the descriptor's base
/// moved with the offset and no further. The same build, Series S, the
/// switch alone: 13,259 textures of 64 KiB and less held 152 MB, 5,021 MB
/// in use against 5,839 MB with it off, the settled frame 12.5-13 fps
/// (77-80 ms, the card about 93 % busy) against about 10 fps and 100 ms.
/// No device loss. The texture queue was still just over its line (5,044
/// against 4,579). Logs victory-nvidia-play-20261128-202800 and
/// victory-nvidia-play-20261128-194556.
fn small_placement() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_none_or(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly. (Ported
/// from Belobug/VIctory-Belobug-AMD c278f0d.)
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            tracing::error!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
/// Holds both a chronological eviction queue and an `O(1)` lookup map so
/// 35,000+ marina texture creations never degrade into an `O(N^2)` linear scan.
struct RecentTextures {
    order: VecDeque<(usize, u64)>,
    seen: std::collections::HashMap<usize, u64>,
}

static RECENT: std::sync::LazyLock<Mutex<RecentTextures>> = std::sync::LazyLock::new(|| {
    Mutex::new(RecentTextures {
        order: VecDeque::new(),
        seen: std::collections::HashMap::new(),
    })
});

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    let recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    recent.seen.get(&raw).is_some_and(|&ts| ts >= since)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(&(old_raw, old_ts)) = recent.order.front() {
            if old_ts + 1000 >= now {
                break;
            }
            recent.order.pop_front();
            if recent.seen.get(&old_raw) == Some(&old_ts) {
                recent.seen.remove(&old_raw);
            }
        }
        recent.order.push_back((raw, now));
        recent.seen.insert(raw, now);
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Prune settled entries only when `finished` actually advances (or the map
    // grows large) instead of scanning all 10k+ entries on every texture made
    // while `finished` is frozen during world/BLAS loading. `begun_before`
    // filters `begun > finished` on read and `insert` overwrites reused pointers.
    let last_pruned = UNSEEN_PRUNED.load(Ordering::Relaxed);
    if (finished > last_pruned && unseen.len() >= 256) || unseen.len() >= 16384 {
        unseen.retain(|_, b| *b > finished);
        UNSEEN_PRUNED.store(finished, Ordering::Relaxed);
    }
    unseen.insert(raw, begun);
}

static UNSEEN_PRUNED: AtomicU64 = AtomicU64::new(0);

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made (with
/// `crate::descriptor::host::show_new_later` only). Ported from
/// Belobug/VIctory-Belobug-AMD 4cd2d13.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index (`crate::descriptor::host::show_new_later`).
/// Every device loss with the pool in the report of
/// Belobug/VIctory-Belobug-AMD (runs n08, n11, n15, steps-ab2, start-3 and a
/// user's play-1125-2107) was a page fault at the first byte of a texture
/// made that very millisecond, its title slot changed "at once" while lists
/// sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// The private data a resource cut from a block holds ([`Reclaim`]).
const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

/// Whether `resource` was cut from a block of this module's.
#[cfg(test)]
fn in_block(resource: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    // SAFETY: asks only the size of the private data, if there is any.
    unsafe { resource.GetPrivateData(&KEY, &mut size, None) }.is_ok() && size > 0
}

/// Whether `texture` was placed inside a pool block (so D3D12 aliasing
/// barriers are legal on it; committed fallback textures > `TEXTURE_BLOCK`
/// must not receive aliasing barriers or `Close()` fails with `E_INVALIDARG`).
pub(crate) fn is_pooled(texture: &ID3D12Resource) -> bool {
    if !on() {
        return false;
    }
    let mut size = 0u32;
    // SAFETY: querying presence with `None` writes only `size` and does not AddRef.
    unsafe { texture.GetPrivateData(&KEY, &mut size, None).is_ok() }
}

/// Makes `texture` (a texture or a buffer) give `piece` back to `to` when
/// the last reference to it goes.
fn give_back_to(texture: &ID3D12Resource, piece: Piece, small: u64, to: &'static Mutex<Pool<ID3D12Heap>>) {
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, small, to }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// Shape key for caching `ID3D12Device::GetResourceAllocationInfo` across
/// identical pooled texture descriptions (cuts ~55k driver COM queries during
/// marina load down to ~200 unique shapes).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct AllocKey {
    device: usize,
    dimension: i32,
    width: u64,
    height: u32,
    depth_or_array: u16,
    mip_levels: u16,
    format: i32,
    sample_count: u32,
    sample_quality: u32,
    layout: i32,
    flags: i32,
    small: bool,
}

/// Cached `(size_in_bytes, alignment, desc_alignment)` from `GetResourceAllocationInfo`.
static ALLOC_INFO: std::sync::LazyLock<std::sync::RwLock<std::collections::HashMap<AllocKey, (u64, u64, u64)>>> =
    std::sync::LazyLock::new(Default::default);

/// An actually-reserved free slice in an already-resident texture pool heap
/// (`P0-B2`). Dropping without consumption immediately returns the slice to
/// the pool with zero VRAM growth and zero `REST` delay.
pub(crate) struct TextureReuseReservation {
    pool: &'static Mutex<Pool<ID3D12Heap>>,
    piece: Option<Piece>,
    heap: ID3D12Heap,
    again: bool,
}

impl Drop for TextureReuseReservation {
    fn drop(&mut self) {
        if let Some(piece) = self.piece.take() {
            lock(self.pool).release_unused(piece);
        }
    }
}

thread_local! {
    /// Active strict no-growth reuse scope on the calling thread (`P0-B2`):
    /// `(reuse_only_active, optional pre-reserved slice)`.
    static TEXTURE_REUSE_SCOPE: std::cell::RefCell<(bool, Option<TextureReuseReservation>)> =
        const { std::cell::RefCell::new((false, None)) };
    /// Set when a strict no-growth reuse allocation misses transiently (`P0-7`)
    /// so callers park for retry without poisoning `r.host.refused = true` or
    /// marking the slot `Told::Done`.
    static TEXTURE_REUSE_MISSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Notes that a strict no-growth reuse allocation missed transiently on this thread.
#[inline]
pub(crate) fn note_texture_reuse_miss() {
    TEXTURE_REUSE_MISSED.set(true);
}

/// Consumes and returns whether a strict no-growth reuse allocation missed transiently.
#[inline]
pub(crate) fn take_texture_reuse_miss() -> bool {
    TEXTURE_REUSE_MISSED.replace(false)
}

/// RAII guard installing a strict no-growth texture reuse reservation on the
/// calling thread. While active, [`texture`] and `resource::host_texture_as`
/// will NEVER call `CreateHeap` or `CreateCommittedResource`.
pub(crate) struct TextureReuseGuard {
    prev: (bool, Option<TextureReuseReservation>),
}

impl TextureReuseGuard {
    pub(crate) fn enter(reservation: TextureReuseReservation) -> Self {
        let prev = TEXTURE_REUSE_SCOPE.with_borrow_mut(|slot| std::mem::replace(slot, (true, Some(reservation))));
        Self { prev }
    }
}

impl Drop for TextureReuseGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.prev);
        let leftover = TEXTURE_REUSE_SCOPE.with_borrow_mut(|slot| std::mem::replace(slot, prev));
        drop(leftover);
    }
}

/// Whether the current thread is inside a strict no-growth [`TextureReuseGuard`].
#[inline]
pub(crate) fn is_texture_reuse_only() -> bool {
    TEXTURE_REUSE_SCOPE.with_borrow(|slot| slot.0)
}

/// Reserves a free slice of at least `len` bytes from an already-resident
/// texture pool block without ever calling `CreateHeap` or `short_ahead()`
/// (`P0-B2` + `P0-7`). Uses `4 KiB` alignment for `<= 64 KiB` small textures
/// so `texture_pool_for` routes into `SMALL` just like `pool::texture`, and
/// `64 KiB` alignment for larger textures. Returns `None` if no existing pool
/// block can satisfy it right now.
pub(crate) fn reserve_texture_reuse(len: u64, align: u64) -> Option<TextureReuseReservation> {
    if !on() {
        return None;
    }
    let min_align = if len <= (64 << 10) { 4 << 10 } else { 64 << 10 };
    let align = align.max(min_align);
    let aligned_len = len.max(1).div_ceil(align).saturating_mul(align);
    let (pool, _) = texture_pool_for(aligned_len, align, true);
    let (piece, heap, again) = lock(pool).take_reuse_only(aligned_len, align, now(), Ripe::now())?;
    Some(TextureReuseReservation { pool, piece: Some(piece), heap, again })
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    // SAFETY: caller upholds `desc` validity.
    unsafe { texture_with_heap(device, desc, state) }.map(|(res, _)| res)
}

/// Like [`texture`], also returning the raw `ID3D12Heap::as_raw()` address of
/// the backing texture pool heap so `HostTexture::pageable_raw()` can settle
/// asynchronous residency fences on live bindless publication (`P0-R1-2`).
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture_with_heap(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<(ID3D12Resource, usize)> {
    // SAFETY: caller upholds `desc` validity.
    unsafe { texture_with_heap_ex(device, desc, state) }.map(|(res, heap, _)| (res, heap))
}

/// Like [`texture_with_heap`], also returning whether the placed resource was
/// created with Enhanced Barriers initial layout (`CreatePlacedResource2` at
/// `D3D12_BARRIER_LAYOUT_COMMON`) rather than a legacy resource state.
///
/// Only streamed texture pools (`TEXTURES`, `MED_TEXTURES`, `SMALL`) use this
/// path — buffer pools (`STAGING`, `SHARED`, `LOCAL_UAV`) stay strictly Legacy.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture_with_heap_ex(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<(ID3D12Resource, usize, bool)> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    let want_small = small_placement();
    let alloc_key = AllocKey {
        device: device.as_raw() as usize,
        dimension: d.Dimension.0,
        width: d.Width,
        height: d.Height,
        depth_or_array: d.DepthOrArraySize,
        mip_levels: d.MipLevels,
        format: d.Format.0,
        sample_count: d.SampleDesc.Count,
        sample_quality: d.SampleDesc.Quality,
        layout: d.Layout.0,
        flags: d.Flags.0,
        small: want_small,
    };
    let (info_size, info_align) = if let Some(&(sz, al, desc_al)) = ALLOC_INFO
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&alloc_key)
    {
        d.Alignment = desc_al;
        (sz, al)
    } else {
        d.Alignment = if want_small { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
        // SAFETY: plain queries.
        let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
        if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
            d.Alignment = 0;
            // SAFETY: plain query.
            info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
        }
        if info.SizeInBytes != u64::MAX {
            let mut cache = ALLOC_INFO.write().unwrap_or_else(|e| e.into_inner());
            if cache.len() < 4096 {
                cache.insert(alloc_key, (info.SizeInBytes, info.Alignment, d.Alignment));
            }
        }
        (info.SizeInBytes, info.Alignment)
    };
    let info = D3D12_RESOURCE_ALLOCATION_INFO { SizeInBytes: info_size, Alignment: info_align };
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    // For the census ([`stats_on`]): what its piece would be at multiples of
    // 4 KiB, if it does not lie at those and the host would have it there.
    let small = if stats_on() && info.Alignment > u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) {
        // SAFETY: the caller's description.
        let mut at = unsafe { *desc };
        at.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
        // SAFETY: a plain query.
        let there = unsafe { device.GetResourceAllocationInfo(0, &[at]) };
        if there.SizeInBytes != u64::MAX && there.Alignment == at.Alignment { there.SizeInBytes } else { 0 }
    } else {
        0
    };
    let (pool, block_bytes) = texture_pool_for(info.SizeInBytes, info.Alignment.max(1), true);
    let reuse_only = is_texture_reuse_only();
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = if reuse_only {
        let align = info.Alignment.max(1);
        let taken_from_reserved = TEXTURE_REUSE_SCOPE.with_borrow_mut(|slot| {
            let res = slot.1.as_mut()?;
            if !std::ptr::eq(res.pool, pool) {
                return None;
            }
            let piece = res.piece?;
            if piece.len >= info.SizeInBytes && piece.start.is_multiple_of(align) {
                let p = res.piece.take()?;
                Some((p, res.heap.clone(), res.again))
            } else {
                None
            }
        });
        match taken_from_reserved {
            Some(found) => found,
            None => lock(pool).take_reuse_only(info.SizeInBytes, align, now(), Ripe::now())?,
        }
    } else {
        // Sample pressure outside the pool lock (`P0-B2` / `P1-B4`): suppress
        // speculative `short_ahead()` heap pre-allocation whenever `!room_lately()`
        // or `VramZone != Green`, while leaving `Pool::cut`'s `Ripe::ahead`
        // large-pool limit untouched.
        let allow_ahead_growth = crate::resource::room_lately()
            && crate::host::current_vram_zone() == crate::host::VramZone::Green;
        take_from_with_ahead(pool, info.SizeInBytes, info.Alignment.max(1), allow_ahead_growth, Ripe::now, || {
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: block_bytes,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::fresh(1),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation.
            if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "no block of texture memory");
            }
            if let Some(h) = &heap {
                if let Err(e) = crate::residency::enqueue_or_sync(device, h, true) {
                    tracing::warn!(error = %e, "a block of texture memory is not resident");
                    return None;
                }
                crate::hostmem::heap(crate::hostmem::Pool::Streamed, h);
            }
            heap
        })?
    };
    let mut made: Option<ID3D12Resource> = None;
    let enhanced = crate::barriers::title_enhanced();
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken. `CreatePlacedResource2` is used only when `title_enhanced()`
    // confirmed `ID3D12Device10` + Enhanced Barriers support.
    let (result, is_enhanced) = if enhanced
        && let Ok(device10) = device.cast::<ID3D12Device10>()
    {
        let desc1 = D3D12_RESOURCE_DESC1 {
            Dimension: d.Dimension,
            Alignment: d.Alignment,
            Width: d.Width,
            Height: d.Height,
            DepthOrArraySize: d.DepthOrArraySize,
            MipLevels: d.MipLevels,
            Format: d.Format,
            SampleDesc: d.SampleDesc,
            Layout: d.Layout,
            Flags: d.Flags,
            SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
        };
        (
            unsafe {
                device10.CreatePlacedResource2(
                    &heap,
                    piece.start,
                    &desc1,
                    D3D12_BARRIER_LAYOUT_COMMON,
                    None,
                    None,
                    &mut made,
                )
            },
            true,
        )
    } else {
        (
            unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) },
            false,
        )
    };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            counted(piece, small, true);
            give_back_to(&made, piece, small, pool);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, block_bytes);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(pool).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some((made, heap.as_raw() as usize, is_enhanced))
        }
        _ => {
            lock(pool).give(piece, now());
            None
        }
    }
}

/// Whether upload buffers and shared buffers (the PC's memory, which the
/// CPU maps) of up to [`BUFFER_MOST`] are cut from blocks
/// (`VICTORY_BUFFER_POOL=0`: each an allocation of its own, as before).
///
/// Each was a committed resource made resident on the thread that asked
/// for it, about a millisecond each and up to 22 ms while the system pages.
/// A play log of 2026-11-28 02:20
/// counted in each 5 seconds of play 300 to 441 upload buffers made (355 to
/// 693 ms of waiting) and 220 to 382 shared buffers (180 to 790 ms), on the
/// threads that translate and submit the title's lists; the card's own
/// buffers were 44 to 51 (about 30 ms). Cut from a block, a buffer is one
/// placement and one mapping; the block's residency is waited for once per
/// 64 MiB.
///
/// A piece used before is zeroed by the CPU before it is handed out: a
/// committed buffer starts as zeros, and callers count on that (the host
/// copies of title buffers are compared against their card side, which
/// began as zeros). The card's own buffers are not pooled: no CPU can zero
/// them.
pub(crate) fn buffers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // Off on a small host by default: the pool's 64 MiB L0 blocks sit
        // there until they are empty whole (a single cached piece pins one),
        // and with under 24 GiB of RAM the L0 caches of ours add up past
        // the 8 GiB Windows gives the card (issue #1520). A switch decides
        // as before.
        std::env::var_os("VICTORY_BUFFER_POOL").map_or_else(|| !crate::residency::small_host_ram(), |v| v != "0")
    })
}

/// The largest buffer [`cpu_buffer`] cuts from a block; larger ones are
/// allocations of their own.
const BUFFER_MOST: u64 = 4 << 20;

/// Empty blocks of buffers kept ([`room`]): they are the PC's memory, and
/// commit charge (a log of 2026-11-28 had 674 MB of it left).
const BUFFERS_KEPT: usize = 2;

/// The piece a buffer of `size` bytes takes in a block: buffers lie at
/// multiples of 64 KiB. `None`: larger than [`BUFFER_MOST`], not cut from
/// a block.
fn buffer_piece(size: u64) -> Option<u64> {
    (size <= BUFFER_MOST).then(|| size.max(1).next_multiple_of(u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT)))
}

/// Where a buffer of [`cpu_buffer`] lies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CpuBuffer {
    /// An upload buffer (`crate::host::Host::upload_buffer`): the card
    /// reads it, the CPU writes it (write-combined).
    Upload,
    /// A shared buffer (`crate::host::Host::shared_buffer_now`): the PC's
    /// memory, cached, which shaders may read and write.
    Shared,
}

/// Buffers cut from blocks since the start, by kind (upload, shared).
pub(crate) static CUT_BUFFERS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Upload buffers satisfied from the persistently-mapped recycle cache without
/// calling `CreatePlacedResource` or `ID3D12Resource::Map` (`DxgkLock2`).
static RECYCLED_UPLOAD_HITS: AtomicU64 = AtomicU64::new(0);

/// Minimum bucket size for recycled upload buffers (64 KiB placement alignment).
const RECYCLE_MIN: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
/// Power-of-two buckets from `64 KiB` (`2^16`) through `4 MiB` (`2^22` = `BUFFER_MOST`).
const RECYCLE_BUCKETS: usize = 7;
/// Maximum bytes kept in the persistently-mapped upload recycle cache (`8 MiB`)
/// when `avail_phys >= 2 GiB` and host memory is not low or critical.
const UPLOAD_RECYCLE_CAP: u64 = 8 << 20;
/// Milliseconds an unheld recycled upload buffer stays warm before `room()` drops it.
const UPLOAD_RECYCLE_IDLE_MS: u64 = 30_000;

/// Whether `cpu_buffer(CpuBuffer::Upload, ..)` recycles persistently-mapped
/// placed buffers (`VICTORY_POOL_RECYCLE`, on unless `0`). Bypassed if legacy
/// `VICTORY_BUFFER_POOL=1` (`host::recycle`) is explicitly enabled so the two
/// refcount-based caches never contend over the same COM refcount.
fn upload_recycle_on() -> bool {
    static LEGACY_RECYCLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let legacy = *LEGACY_RECYCLE.get_or_init(|| std::env::var_os("VICTORY_BUFFER_POOL").is_some_and(|v| v == "1"));
    crate::toggled!("VICTORY_POOL_RECYCLE") && !legacy
}

/// Power-of-two bucket `(index, capacity_bytes)` for a recycled upload buffer,
/// or `None` when `size > BUFFER_MOST`.
fn recycle_bucket(size: u64) -> Option<(usize, u64)> {
    if size > BUFFER_MOST {
        return None;
    }
    let cap = size.max(RECYCLE_MIN).next_power_of_two();
    let idx = (cap.trailing_zeros() - RECYCLE_MIN.trailing_zeros()) as usize;
    (idx < RECYCLE_BUCKETS).then_some((idx, cap))
}

struct RecycledUpload {
    buffer: ID3D12Resource,
    data: usize,
    cap: u64,
    device: usize,
    /// Timestamp when the cache was first observed as the sole owner (0 while held).
    unheld_since: u64,
}

// SAFETY: D3D12 resources are free-threaded; `data` is the persistent CPU mapping address.
unsafe impl Send for RecycledUpload {}

struct UploadRecycle {
    buckets: [Vec<RecycledUpload>; RECYCLE_BUCKETS],
    bytes: u64,
    cap_bytes: u64,
}

static UPLOAD_RECYCLE: Mutex<UploadRecycle> = Mutex::new(UploadRecycle {
    buckets: [const { Vec::new() }; RECYCLE_BUCKETS],
    bytes: 0,
    cap_bytes: UPLOAD_RECYCLE_CAP,
});

/// Reuses a persistently-mapped placed upload buffer whose only remaining COM
/// reference belongs to the cache (meaning every caller and GPU command list
/// has finished with it and dropped its reference), zeroing `size` bytes
/// outside the lock before returning.
fn take_recycled_upload(device: &ID3D12Device, bucket_idx: usize, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let dev = device.as_raw() as usize;
    let found = {
        let mut cache = lock(&UPLOAD_RECYCLE);
        let bucket = &mut cache.buckets[bucket_idx];
        let mut hit = None;
        for entry in bucket.iter_mut() {
            if entry.device == dev && crate::host::references(&entry.buffer) == 1 {
                entry.unheld_since = 0;
                hit = Some((entry.buffer.clone(), entry.data as *mut u8));
                break;
            }
        }
        hit
    };
    if let Some((buf, ptr)) = found {
        if size > 0 {
            // SAFETY: exclusive caller ownership (refcount transitioned 1 -> 2
            // under lock), and `entry.cap >= size`.
            unsafe { std::ptr::write_bytes(ptr, 0, size as usize) };
        }
        RECYCLED_UPLOAD_HITS.fetch_add(1, Ordering::Relaxed);
        return Some((buf, ptr));
    }
    None
}

/// Retains a freshly placed & persistently mapped upload buffer in the recycle
/// cache if within the active byte cap.
fn keep_recycled_upload(device: &ID3D12Device, bucket_idx: usize, cap: u64, buffer: &ID3D12Resource, data: *mut u8) {
    let mut cache = lock(&UPLOAD_RECYCLE);
    if cache.bytes.saturating_add(cap) > cache.cap_bytes {
        return;
    }
    cache.bytes += cap;
    cache.buckets[bucket_idx].push(RecycledUpload {
        buffer: buffer.clone(),
        data: data as usize,
        cap,
        device: device.as_raw() as usize,
        unheld_since: 0,
    });
}

/// Drops idle or over-cap entries from the persistently-mapped upload recycle
/// cache. Dropping a cache entry releases its COM reference so its underlying
/// `Piece` returns to `UPLOADS` via `Reclaim` once any live caller drops it.
fn trim_upload_recycle(now_ms: u64, cap_bytes: u64) {
    let mut cache = lock(&UPLOAD_RECYCLE);
    cache.cap_bytes = cap_bytes;
    if cap_bytes == 0 {
        for bucket in &mut cache.buckets {
            bucket.clear();
        }
        cache.bytes = 0;
        return;
    }
    let total_bytes = cache.bytes;
    let mut removed = 0u64;
    for bucket in &mut cache.buckets {
        let mut i = 0;
        while i < bucket.len() {
            let entry = &mut bucket[i];
            if crate::host::references(&entry.buffer) > 1 {
                entry.unheld_since = 0;
                i += 1;
                continue;
            }
            if entry.unheld_since == 0 {
                entry.unheld_since = now_ms.max(1);
                i += 1;
            } else if now_ms.saturating_sub(entry.unheld_since) >= UPLOAD_RECYCLE_IDLE_MS
                || total_bytes.saturating_sub(removed) > cap_bytes
            {
                let dropped = bucket.swap_remove(i);
                removed += dropped.cap;
            } else {
                i += 1;
            }
        }
    }
    cache.bytes = total_bytes.saturating_sub(removed);
}

/// A buffer of `size` bytes in a block of `kind`, mapped, all zeros: what
/// `Host::upload_buffer` or `Host::shared_buffer_now` would have made.
/// `None`: not pooled (switched off, or larger than [`BUFFER_MOST`]) or the
/// host refused; the caller makes an allocation of its own then.
pub(crate) fn cpu_buffer(device: &ID3D12Device, kind: CpuBuffer, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if !buffers_on() {
        return None;
    }
    const ALIGN: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
    // Only `CpuBuffer::Upload` uses the persistently-mapped recycle cache:
    // `CpuBuffer::Shared` backs `Shadow` buffers whose `let_go_idle` eviction
    // checks `host::references(&s.buffer) == 1` and `Shadow::width()` reads
    // `GetDesc().Width` directly.
    let recycle_slot = if kind == CpuBuffer::Upload && upload_recycle_on() {
        let (idx, cap) = recycle_bucket(size)?;
        if let Some(hit) = take_recycled_upload(device, idx, size) {
            return Some(hit);
        }
        Some((idx, cap))
    } else {
        None
    };
    let (len, width) = match recycle_slot {
        Some((_, cap)) => (cap, cap),
        None => (buffer_piece(size)?, size.max(1)),
    };
    let pool = match kind {
        CpuBuffer::Upload => &UPLOADS,
        CpuBuffer::Shared => &SHARED,
    };
    let (piece, heap, again) = take_from(pool, len, ALIGN, || Ripe::ALL, || {
        let properties = match kind {
            CpuBuffer::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            CpuBuffer::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: if kind == CpuBuffer::Shared { SHARED_BLOCK } else { BLOCK },
            Properties: properties,
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, ?kind, "no block of buffers");
            return None;
        }
        let heap = heap?;
        let waited = crate::host::resident(device, &heap).and_then(|()| match kind {
            CpuBuffer::Upload => Ok(()),
            CpuBuffer::Shared => crate::host::mapped(device),
        });
        if let Err(e) = waited {
            tracing::warn!(error = %e, ?kind, "a block of buffers is not resident");
            return None;
        }
        let mem_pool = match kind {
            CpuBuffer::Upload => {
                crate::residency::set_heap(device, &heap, crate::residency::Priority::Low);
                crate::hostmem::Pool::Upload
            }
            CpuBuffer::Shared => crate::hostmem::Pool::Copies,
        };
        crate::hostmem::heap(mem_pool, &heap);
        Some(heap)
    })?;
    let (flags, state) = match kind {
        CpuBuffer::Upload => (D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ),
        CpuBuffer::Shared => (D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: width,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let placed = unsafe { device.CreatePlacedResource(&heap, piece.start, &desc, state, None, &mut made) };
    let Some(made) = placed.ok().and(made) else {
        lock(pool).give(piece, now());
        return None;
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the whole of a CPU-visible buffer.
    if unsafe { made.Map(0, None, Some(&mut data)) }.is_err() || data.is_null() {
        lock(pool).give(piece, now());
        return None;
    }
    if again {
        // SAFETY: the mapping holds `size` bytes, ours alone.
        unsafe { std::ptr::write_bytes(data.cast::<u8>(), 0, size as usize) };
    }
    give_back_to(&made, piece, 0, pool);
    if let Some((idx, cap)) = recycle_slot {
        keep_recycled_upload(device, idx, cap, &made, data.cast());
    }
    CUT_BUFFERS[kind as usize].fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    crate::book::made(&made, || match kind {
        CpuBuffer::Upload => "an upload buffer in a block".into(),
        CpuBuffer::Shared => "a shared buffer in a block".into(),
    });
    Some((made, data.cast()))
}

#[cfg(test)]
#[path = "../tests/unit/pool.rs"]
mod tests;
