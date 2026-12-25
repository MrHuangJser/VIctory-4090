//! Loading-phase pipeline worker expansion (`VICTORY_LOADING_PSO_BOOST`, default
//! on; `=0` disables, adapted from `3a24812f`).
//!
//! While the title is still in startup/menus/world loading, spawning temporary
//! extra pipeline compilation workers up to `min(logical_cpus, 24)` drains cold
//! or refreshed pipeline queues dramatically faster without running out of host
//! memory (`HEADROOM_FLOOR_BYTES = 7 GiB` physical & commit floor, disabled on
//! `limited_host_ram()` hosts). The moment the first 3D gameplay frame arrives
//! (`>= 500` draws in one frame via [`crate::pipeline::end_loading_phase`]),
//! all extra workers are woken to exit cleanly and
//! [`crate::drivercache::note_loading_active(false)`] drops driver-cache
//! trimming immediately back to `THREAD_PRIORITY_IDLE`.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_LOADING_WORKERS: usize = 24;
/// Minimum free physical RAM and available commit headroom (`7 GiB`) required
/// for temporary loading-phase PSO workers to take another compilation job.
pub(super) const HEADROOM_FLOOR_BYTES: u64 = 7 << 30;

static LOADING_ENDED: AtomicBool = AtomicBool::new(false);

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::toggled!("VICTORY_LOADING_PSO_BOOST"))
}

/// Pure calculation of how many temporary loading-phase workers to spawn on top
/// of `base_workers`, capped at `min(logical_cpus, 24)` and returning `0` on
/// limited-RAM hosts.
pub(super) fn extra_workers_for(
    base_workers: usize,
    logical_cpus: usize,
    on: bool,
    limited_ram: bool,
) -> usize {
    if !on || limited_ram {
        return 0;
    }
    logical_cpus
        .min(MAX_LOADING_WORKERS)
        .saturating_sub(base_workers)
}

pub(super) fn extra_workers(base_workers: usize) -> usize {
    if cfg!(test)
        || LOADING_ENDED.load(Ordering::Acquire)
        || crate::residency::limited_host_ram()
    {
        return 0;
    }
    let logical = std::thread::available_parallelism().map_or(base_workers, |n| n.get());
    extra_workers_for(base_workers, logical, enabled(), false)
}

/// Pure memory-headroom gate for temporary loading-phase PSO workers: requires
/// both free physical RAM and available commit headroom to stay at least
/// `7 GiB`.
#[inline]
pub(super) fn has_headroom(avail_phys: u64, avail_commit: u64) -> bool {
    avail_phys.min(avail_commit) >= HEADROOM_FLOOR_BYTES
}

/// Returns `true` while the title has not yet reached its first 3D world frame.
#[inline]
pub(super) fn still_loading() -> bool {
    !LOADING_ENDED.load(Ordering::Acquire)
}

/// Permanently ends loading-phase PSO worker expansion and returns `true` on
/// the single winning transition (also returning `drivercache` to `IDLE`).
pub(super) fn mark_ended() -> bool {
    if !LOADING_ENDED.swap(true, Ordering::AcqRel) {
        crate::drivercache::note_loading_active(false);
        true
    } else {
        false
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/pipeline/make/loading.rs"]
mod tests;
