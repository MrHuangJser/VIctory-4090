//! Pooled device-local scratch buffers (`UAV_SPARE`) for [`HostList`].
//!
//! Creating a committed `D3D12_HEAP_TYPE_DEFAULT` UAV buffer costs a synchronous
//! `CreateCommittedResource` (64 KiB minimum alignment), `MakeResident`, and
//! [`mapped`] copy-queue fence wait (`0.30-1.60 ms` per call). `HostList`
//! recycles its per-recording `between` buffers at [`HostList::reset`] and its
//! `card_budget`, `indirect_args`, and `batch_args` buffers when dropped
//! (`IDLE_MOST` overflow or `VICTORY_ALLOCATOR_TRIM` idle-list trim) through
//! [`UAV_SPARE`], keyed by exact `Width` in power-of-two multiples of 64 KiB.
//!
//! Only buffers verified to be back in `D3D12_RESOURCE_STATE_COMMON` and past
//! every in-flight GPU submission ([`retire_uavs`]) enter [`UAV_SPARE`], and
//! only scratch consumers that overwrite their ranges before reading take from
//! it (`Host::uav_buffer` preserves zero-initialized semantics for `Shadow`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::*;

/// Byte width of [`HostList::card_budget`]: 64 KiB matches D3D12 default-heap
/// placement alignment and shares the 64 KiB bucket with `ahead` and scratch.
pub(super) const CARD_BUDGET_BYTES: u64 = crate::ahead::SIZE;

/// Byte width of one [`HostList::batch_args`] buffer (`8 * 256 * 32 == 64 KiB`).
pub(super) const BATCH_ARGS_BYTES: u64 =
    (BATCHES as u64) * (crate::indirect::batch::JOBS as u64) * (crate::indirect::batch::SLOT as u64);

/// Maximum bytes kept in [`UAV_SPARE`] on >= 32+ GiB hosts (`Wave 21 Track C2`:
/// 32 MiB = 2× `UAV_SPARE_WARM_FLOOR`).
const UAV_SPARE_MOST: u64 = 32 << 20;

/// Maximum bytes kept in [`UAV_SPARE`] when [`crate::residency::limited_host_ram`] is true.
const UAV_SPARE_LIMITED: u64 = 32 << 20;

/// Largest single scratch UAV buffer rounded to a power of two and cached.
const UAV_SPARE_MAX_ITEM: u64 = 16 << 20;

/// Warm floor retained under mild pressure or 10 s idle-watermark trims so
/// steady-state command list churn does not fall back to `mapped()` stalls.
const UAV_SPARE_WARM_FLOOR: u64 = 16 << 20;

/// Small device-local VRAM floor retained under host commit pressure when VRAM
/// itself is not critical (`UAV_SPARE` holds `D3D12_HEAP_TYPE_DEFAULT` placed
/// buffers, not host RAM, so keeping 4 MiB avoids `CreateCommittedResource` /
/// `mapped()` spikes during host-memory trims).
const UAV_SPARE_HOST_PRESSURE_FLOOR: u64 = 4 << 20;

static UAV_SPARE: Mutex<Spare<ID3D12Resource>> = Mutex::new(Spare::new());

type RetiredBatch = (u64, Vec<(ID3D12Resource, u64)>);
static RETIRED_UAVS: Mutex<VecDeque<RetiredBatch>> = Mutex::new(VecDeque::new());

/// Logical widths held for completion outside the general retirement queue.
static AWAITING_BYTES: AtomicU64 = AtomicU64::new(0);

pub(super) fn report_owners() {
    tracing::info!(awaiting_bytes = AWAITING_BYTES.load(Ordering::Relaxed),
        spare_bytes = UAV_SPARE_STATS[3].load(Ordering::Relaxed), "scratch UAV pool ownership");
}

/// `[hits, misses, kept_count, kept_bytes, trimmed_bytes]`.
pub(crate) static UAV_SPARE_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

#[cfg(test)]
static TEST_POOL_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether [`HostList`] shares device-local scratch UAV buffers through
/// [`UAV_SPARE`] (always on in production; tests may toggle via `TEST_POOL_MODE`).
pub(super) fn uav_pool() -> bool {
    #[cfg(test)]
    if TEST_POOL_MODE.load(Ordering::Relaxed) == 1 {
        return false;
    }
    true
}

pub(super) fn uav_spare_limit() -> u64 {
    if crate::residency::limited_host_ram() {
        UAV_SPARE_LIMITED
    } else {
        UAV_SPARE_MOST
    }
}

/// Rounds a scratch UAV request to a power-of-two multiple of 64 KiB up to
/// [`UAV_SPARE_MAX_ITEM`] (64 KiB multiples above that), keeping bucket counts
/// small while every buffer keeps `GetDesc().Width == requested_bucket_size`.
pub(super) fn uav_bucket_size(size: u64) -> u64 {
    let min = crate::ahead::SIZE;
    let clamped = size.max(min);
    if clamped <= UAV_SPARE_MAX_ITEM {
        clamped
            .checked_next_power_of_two()
            .unwrap_or_else(|| clamped.next_multiple_of(min))
    } else {
        clamped.next_multiple_of(min)
    }
}

/// Takes a `COMMON`-state device-local UAV buffer of exact `size` bytes from
/// [`UAV_SPARE`], falling back to [`Host::uav_buffer`] (`ahead::card_if_ready`
/// for 64 KiB, then fresh creation).
pub(super) fn take_uav(host: &Host, size: u64) -> Option<ID3D12Resource> {
    if uav_pool()
        && size <= UAV_SPARE_MAX_ITEM
        && let Some(buffer) = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        UAV_SPARE_STATS[0].fetch_add(1, Ordering::Relaxed);
        UAV_SPARE_STATS[2].fetch_sub(1, Ordering::Relaxed);
        let prev = UAV_SPARE_STATS[3].fetch_sub(size, Ordering::Relaxed);
        crate::hostmem::set_uav_spare_bytes(prev.saturating_sub(size));
        return Some(buffer);
    }
    UAV_SPARE_STATS[1].fetch_add(1, Ordering::Relaxed);
    host.uav_buffer_local(size)
}

/// Returns `COMMON`-state UAV buffers whose GPU work has completed to
/// [`UAV_SPARE`], freeing any overflow past [`uav_spare_limit`] outside the lock.
pub(super) fn give_uavs(buffers: Vec<(ID3D12Resource, u64)>) {
    if buffers.is_empty() {
        return;
    }
    let pool_on = uav_pool();
    let limit = uav_spare_limit();
    let mut freed = Vec::new();
    {
        let mut spare = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (buffer, size) in buffers {
            let rejected = if pool_on && size <= UAV_SPARE_MAX_ITEM {
                spare.give(buffer, size, limit)
            } else {
                Some(buffer)
            };
            match rejected {
                None => {
                    UAV_SPARE_STATS[2].fetch_add(1, Ordering::Relaxed);
                    let prev = UAV_SPARE_STATS[3].fetch_add(size, Ordering::Relaxed);
                    crate::hostmem::set_uav_spare_bytes(prev.saturating_add(size));
                }
                Some(buffer) => freed.push(buffer),
            }
        }
    }
    maybe_window_trim();
    drop(freed);
}

/// Returns `buffers` to [`UAV_SPARE`] once all currently started or queued GPU
/// submissions have completed, or immediately when none are in flight.
pub(super) fn retire_uavs(buffers: Vec<(ID3D12Resource, u64)>) {
    let started = STARTED.load(Ordering::Acquire) + crate::queue::queued();
    let finished = FINISHED.load(Ordering::Acquire);
    retire_uavs_at(buffers, started, finished);
}

fn retire_uavs_at(buffers: Vec<(ID3D12Resource, u64)>, started: u64, finished: u64) {
    if buffers.is_empty() {
        return;
    }
    if !uav_pool() {
        drop(buffers);
        return;
    }
    if started <= finished {
        give_uavs(buffers);
        return;
    }
    if owner_stats_on() {
        AWAITING_BYTES.fetch_add(buffers.iter().map(|(_, size)| size).sum(), Ordering::Relaxed);
    }
    RETIRED_UAVS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, buffers));
}

/// Drains UAV batches whose in-flight submission fence `finished` has completed.
pub(super) fn drain_retired_uavs(finished: u64) {
    let ready: Vec<Vec<(ID3D12Resource, u64)>> = {
        let mut retired = RETIRED_UAVS.lock().unwrap_or_else(|e| e.into_inner());
        let n = retired.iter().take_while(|(at, _)| *at <= finished).count();
        if n == 0 {
            return;
        }
        retired.drain(..n).map(|(_, list)| list).collect()
    };
    for list in ready {
        if owner_stats_on() {
            AWAITING_BYTES.fetch_sub(list.iter().map(|(_, size)| size).sum(), Ordering::Relaxed);
        }
        give_uavs(list);
    }
}

fn high_vram_usage() -> (bool, bool) {
    let Some([budget, used, ..]) = host().and_then(|h| h.video_memory()) else {
        return (false, false);
    };
    if budget == 0 {
        return (false, false);
    }
    let pct = u128::from(used) * 100 / u128::from(budget);
    (pct >= 88, pct >= 95)
}

fn maybe_window_trim() {
    if allocator_trim().is_none() {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now >= last + 10_000
        && LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let (vram_high, _) = high_vram_usage();
        let floor = if vram_high { 0 } else { UAV_SPARE_WARM_FLOOR };
        window_trim_uav_spare(floor);
    }
}

fn window_trim_uav_spare(floor: u64) {
    let trimmed = UAV_SPARE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim_above(floor);
    account_trimmed(trimmed);
}

/// Trims [`UAV_SPARE`] down to `max_bytes` immediately.
pub(super) fn trim_uav_spare_to(max_bytes: u64) {
    let trimmed = UAV_SPARE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim_to(max_bytes);
    account_trimmed(trimmed);
}

/// Target byte ceiling for [`UAV_SPARE`] under current VRAM and host-memory
/// pressure, or `None` when idle-watermark trimming applies.
pub(super) fn sweep_uav_spare_floor(
    vram_high: bool,
    vram_critical: bool,
    host_pressured: bool,
    host_critical_commit: bool,
    keeps_under_pressure: bool,
) -> Option<u64> {
    if vram_critical {
        Some(0)
    } else if host_critical_commit || (host_pressured && !keeps_under_pressure) {
        Some(UAV_SPARE_HOST_PRESSURE_FLOOR)
    } else if host_pressured || vram_high {
        Some(UAV_SPARE_WARM_FLOOR)
    } else {
        None
    }
}

/// Called when host memory is pressured (`trim_spare_chunks`).
pub(super) fn trim_uav_spare_pressure() {
    let (_, vram_critical) = high_vram_usage();
    let floor = sweep_uav_spare_floor(
        false,
        vram_critical,
        true,
        crate::residency::critical_commit(),
        keeps_under_pressure(),
    )
    .unwrap_or(UAV_SPARE_WARM_FLOOR);
    trim_uav_spare_to(floor);
}

/// Once-per-second sweep hook (`Host::sweep`): trims on VRAM or host pressure
/// and advances the 10-second idle-watermark window when `allocator_trim` is on.
pub(super) fn sweep_uav_spare() {
    let (vram_high, vram_critical) = high_vram_usage();
    match sweep_uav_spare_floor(
        vram_high,
        vram_critical,
        crate::residency::pressured(),
        crate::residency::critical_commit(),
        keeps_under_pressure(),
    ) {
        Some(floor) => trim_uav_spare_to(floor),
        None => maybe_window_trim(),
    }
}

fn account_trimmed(trimmed: Vec<(ID3D12Resource, u64)>) {
    if trimmed.is_empty() {
        return;
    }
    let count = trimmed.len() as u64;
    let bytes: u64 = trimmed.iter().map(|(_, s)| *s).sum();
    UAV_SPARE_STATS[2].fetch_sub(count, Ordering::Relaxed);
    let prev = UAV_SPARE_STATS[3].fetch_sub(bytes, Ordering::Relaxed);
    crate::hostmem::set_uav_spare_bytes(prev.saturating_sub(bytes));
    UAV_SPARE_STATS[4].fetch_add(bytes, Ordering::Relaxed);
    drop(trimmed);
}

#[cfg(test)]
#[path = "../../tests/unit/host/uav_pool.rs"]
mod tests;
