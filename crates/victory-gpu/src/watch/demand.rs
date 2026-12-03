//! Stage C lazy demand-readback (`PAGE_NOACCESS`) guard infrastructure.
//!
//! Large GPU-written carded buffers (`>= 16 MiB`) whose bytes are rarely or
//! never read by the title CPU can arm dirty 64 KiB blocks as `PAGE_NOACCESS`
//! via [`arm_demand_blocks`] instead of eagerly DMA-fetching and CPU-merging
//! them on every flight. On the first CPU read, CPU write, `safecopy` read,
//! kernel write, or alias mapping touching an armed block, this module invokes
//! the registered pull handler to materialize the block's GPU bytes (writing
//! through [`crate::inplace::beside_raw`] while the title VA remains
//! `PAGE_NOACCESS` for physical-page views so sibling threads never observe
//! torn/stale bytes), restores `PAGE_READWRITE`, and resumes execution
//! transparently.
//!
//! Ported and adapted from `dakisback2/VIctory-Nvidia-Linux` (`905f89a`,
//! `6b440b8`, `f2617c2`).
//!
//! # Lock Ordering
//! - Strict one-way hierarchy: `MAPPING.read` -> `DEMAND_LOCKS` ->
//!   (`HANDLER.read()` briefly to clone the `Arc`, dropped before calling
//!   `pull`) -> `pull` -> `GUARDS`.
//! - Unmap/free disarm ([`disarm_demand_range_on_unmap`]) is always invoked
//!   while the caller already holds `GUARDS` covering the range (never
//!   acquiring `DEMAND_LOCKS`), strictly serializing with [`arm_demand_blocks`],
//!   [`disarm_demand_range`], and [`materialize_demand_block`]'s `VirtualProtect`
//!   while preventing any AB-BA deadlock with `MAPPING.write()`.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use super::*;

type DemandPullFn = dyn Fn(usize, bool, Option<usize>) -> bool + Send + Sync;

/// Lock-free bitmap of 64 KiB blocks currently armed `PAGE_NOACCESS` for lazy
/// GPU-to-CPU demand readback.
pub(super) static DEMAND: Bits = Bits::new();

/// Number of 64 KiB blocks currently armed in [`DEMAND`]. When `0` (default
/// when `VICTORY_LAZY_LAND` is off), all hot paths short-circuit on a single
/// atomic load.
static DEMAND_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Sticky flag set once the first Stage C `PAGE_NOACCESS` block is armed so
/// VEH READ-fault retries (`readable(at)`) stay zero-cost when Stage C is unused
/// yet still recover threads that trapped on `PAGE_NOACCESS` right before
/// another thread finished restoring `PAGE_READWRITE` and dropping `DEMAND_ACTIVE` to `0`.
static DEMAND_EVER_ARMED: AtomicBool = AtomicBool::new(false);

/// Cumulative demand counters: `[read_faults, write_faults, kernel_pulls, disarms]`.
static DEMAND_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Per-shard serialization locks for demand arm/materialize/disarm so two
/// threads faulting on the same 64 KiB block pull it from the GPU once.
static DEMAND_LOCKS: [Mutex<()>; GUARD_SHARDS] = [const { Mutex::new(()) }; GUARD_SHARDS];

/// Registered pull handler invoked as `pull(block, is_write, beside_addr)`.
static HANDLER: RwLock<Option<Arc<DemandPullFn>>> = RwLock::new(None);

thread_local! {
    /// Re-entrancy guard preventing a pull callback from deadlocking on itself
    /// if it ever faults on a `PAGE_NOACCESS` block in the same shard.
    static IN_DEMAND_PULL: Cell<bool> = const { Cell::new(false) };
}

struct PullGuard;

impl PullGuard {
    fn enter() -> Option<Self> {
        if IN_DEMAND_PULL.replace(true) {
            return None;
        }
        Some(PullGuard)
    }
}

impl Drop for PullGuard {
    fn drop(&mut self) {
        IN_DEMAND_PULL.set(false);
    }
}

#[inline]
fn demand_lock(block: usize) -> std::sync::MutexGuard<'static, ()> {
    DEMAND_LOCKS[guard_shard(block)].lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn in_word(base: usize, from: usize, to: usize) -> u64 {
    let shift = from - base;
    let count = to - from;
    if count >= 64 {
        u64::MAX
    } else {
        ((1u64 << count) - 1) << shift
    }
}

/// Lock-free fast check whether any 64 KiB block is currently armed for
/// lazy demand readback.
#[inline]
pub(super) fn demand_active() -> bool {
    DEMAND_ACTIVE.load(Ordering::SeqCst) != 0
}

/// Public lock-free fast check for `victory-hle` (`xmem.rs`) whether any Stage C
/// `PAGE_NOACCESS` demand block is currently armed (`DEMAND_ACTIVE != 0`).
#[inline]
pub fn title_memory_demand_active() -> bool {
    demand_active()
}

/// Proactively materializes every Stage C `PAGE_NOACCESS` demand-guarded block
/// overlapping any `(at, len)` range in `ranges`. Call OUTSIDE `xmem::PHYSICAL`
/// and `title_memory_remapping()` (`MAPPING.write()`) to avoid AB-BA deadlocks.
pub fn title_memory_pull_demand_ranges(ranges: &[(usize, usize)]) {
    if !demand_active() {
        return;
    }
    for &(at, len) in ranges {
        materialize_demand_range(at, len, false, true);
    }
}

/// Lock-free check whether any `(at, len)` range in `ranges` overlaps an armed
/// Stage C `DEMAND` block. Safe to call while holding `MAPPING.write()` so
/// `xmem` can drop locks, pull, and retry if a block was armed concurrently.
pub fn title_memory_has_demand_ranges(ranges: &[(usize, usize)]) -> bool {
    if !demand_active() {
        return false;
    }
    ranges.iter().any(|&(at, len)| has_demand_in(at, len))
}

/// Proactively materializes every Stage C `PAGE_NOACCESS` demand-guarded block
/// currently showing any physical section range `(section, offset, len)` in
/// `sections`. Call OUTSIDE `xmem::PHYSICAL` and `title_memory_remapping()`.
pub fn title_memory_pull_demand_sections(sections: &[(usize, u64, usize)]) {
    if !demand_active() {
        return;
    }
    for &(section, offset, len) in sections {
        if len == 0 {
            continue;
        }
        for (at, n) in crate::inplace::views_of_section(section, offset, len) {
            materialize_demand_range(at, n, false, true);
        }
    }
}

/// Check whether any existing view of any `(section, offset, len)` in `sections`
/// currently overlaps an armed Stage C `DEMAND` block (never acquires
/// `DEMAND_LOCKS` or invokes `pull`; safe under `MAPPING.write()`).
pub fn title_memory_has_demand_sections(sections: &[(usize, u64, usize)]) -> bool {
    if !demand_active() {
        return false;
    }
    for &(section, offset, len) in sections {
        if len == 0 {
            continue;
        }
        for (at, n) in crate::inplace::views_of_section(section, offset, len) {
            if has_demand_in(at, n) {
                return true;
            }
        }
    }
    false
}

/// Sticky lock-free check whether any Stage C `PAGE_NOACCESS` block has ever
/// been armed in this process.
#[inline]
pub(super) fn demand_ever_armed() -> bool {
    DEMAND_EVER_ARMED.load(Ordering::Acquire)
}

/// Lock-free check whether any 64 KiB block overlapping `[at, at + len)` is
/// currently armed `PAGE_NOACCESS` for lazy demand readback. O(1) fast path
/// when `DEMAND_ACTIVE == 0`.
#[inline]
pub(crate) fn has_demand_in(at: usize, len: usize) -> bool {
    if !demand_active() || len == 0 {
        return false;
    }
    let first = at / BLOCK;
    let last = at.saturating_add(len).div_ceil(BLOCK).min(Bits::MAX_BLOCKS);
    first < last && DEMAND.any(first, last)
}

/// Proactively materializes every `PAGE_NOACCESS` demand-guarded block
/// overlapping `[at, at + len)` on the calling thread (for submit/relay paths
/// to pull GPU bytes ahead of acquiring `CARD_WORK`/`QUEUE_ORDER` locks so no
/// re-entrant VEH fault occurs under locks).
pub(crate) fn pull_demand_range(at: usize, len: usize) {
    materialize_demand_range(at, len, false, true);
}

/// Registers (or replaces) the GPU-to-CPU pull callback invoked when a
/// `PAGE_NOACCESS`-armed 64 KiB block is touched on the CPU.
pub(crate) fn register_demand_handler(
    pull: impl Fn(usize, bool, Option<usize>) -> bool + Send + Sync + 'static,
) {
    install();
    *HANDLER.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(pull));
}

#[cfg(test)]
pub(super) fn clear_demand_handler() {
    *HANDLER.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Returns `[armed_now, read_faults, write_faults, kernel_pulls, disarms]`.
pub(crate) fn demand_stats() -> [u64; 5] {
    [
        DEMAND_ACTIVE.load(Ordering::Relaxed) as u64,
        DEMAND_STATS[0].load(Ordering::Relaxed),
        DEMAND_STATS[1].load(Ordering::Relaxed),
        DEMAND_STATS[2].load(Ordering::Relaxed),
        DEMAND_STATS[3].load(Ordering::Relaxed),
    ]
}

/// Arms `blocks` (64 KiB block numbers) as `PAGE_NOACCESS` for lazy GPU-to-CPU
/// demand readback, skipping aliased views, uncommitted holes, foreign blocks,
/// and ranges undergoing kernel/mapping changes. Returns how many blocks were
/// newly armed.
pub(crate) fn arm_demand_blocks(blocks: &[usize]) -> usize {
    use windows_sys::Win32::System::Memory::{
        PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualProtect,
    };
    if blocks.is_empty() {
        return 0;
    }
    install();
    let mut armed = 0usize;
    for &block in blocks {
        if block >= Bits::MAX_BLOCKS || DEMAND.any(block, block + 1) {
            continue;
        }
        let va = block * BLOCK;
        if crate::inplace::any_aliased_spans(&[(va, BLOCK)]) {
            continue;
        }
        // Non-blocking `MAPPING.try_read()` so arming never races an active
        // `MAPPING.write()` remap and never blocks a writer.
        let Some(_reading) = title_memory_reading_now() else {
            continue;
        };
        let _d = demand_lock(block);
        let s = guard_shard(block);
        let mut g = guard_lock(s);
        // Physical-page view blocks whose `g.clean` bit is clear may hold a
        // pending CPU write not yet scanned by `watch::writes()`; arming them
        // `PAGE_NOACCESS` would hide that write from `guard_with_publishable`.
        let is_view_block =
            VIEW_BLOCKS.any(block, block + 1) || crate::inplace::has_mapped_block(block);
        if DEMAND.any(block, block + 1)
            || crate::inplace::any_aliased_spans(&[(va, BLOCK)])
            || g.absent.contains(block)
            || g.foreign.contains(&block)
            || g.left_alone(block)
            || g.aliased.contains(block)
            || (is_view_block && !g.clean.contains(block))
        {
            continue;
        }
        // Publish `DEMAND` ahead of `VirtualProtect(PAGE_NOACCESS)` so any
        // thread faulting immediately sees the bit set.
        DEMAND_EVER_ARMED.store(true, Ordering::Release);
        DEMAND.set(block);
        DEMAND_ACTIVE.fetch_add(1, Ordering::SeqCst);
        // Dekker re-check against a concurrent view mapping that published
        // `ALIASED_BLOCKS` + `PAGES_TWICE` before calling `views_mapped`.
        if crate::inplace::any_aliased_spans(&[(va, BLOCK)]) {
            if DEMAND.fetch_clear(block) {
                DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
            }
            continue;
        }
        let was_protected = g.protected.remove(block);
        let was_clean = g.clean.remove(block);
        PUBLISHED.clear(block);
        PROTECTED.clear(block);

        let mut old = 0u32;
        // SAFETY: committed title memory block; only changing protection to
        // `PAGE_NOACCESS` while holding `MAPPING.read`, `DEMAND_LOCKS`, and shard `GUARDS`.
        let ok = unsafe { VirtualProtect(va as *const _, BLOCK, PAGE_NOACCESS, &mut old) } != 0;
        if ok && matches!(old, PAGE_READWRITE | PAGE_READONLY) {
            armed += 1;
            continue;
        }
        // Roll back unexpected protection or failed `VirtualProtect`.
        if ok {
            // SAFETY: restoring the prior foreign protection returned by OS.
            unsafe { VirtualProtect(va as *const _, BLOCK, old, &mut old) };
        }
        if DEMAND.fetch_clear(block) {
            DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
        }
        if was_protected && old == PAGE_READONLY {
            PROTECTED.set(block);
            g.protected.insert(block);
            if was_clean {
                g.clean.insert(block);
            }
        }
    }
    armed
}

/// Restores `PAGE_READWRITE` and drops `DEMAND` tracking on all armed blocks in
/// `[at, at + len)` without invoking the pull callback.
pub(crate) fn disarm_demand_range(at: usize, len: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READWRITE, VirtualProtect};
    if !demand_active() || len == 0 {
        return;
    }
    let first = at / BLOCK;
    let last = at.saturating_add(len).div_ceil(BLOCK).min(Bits::MAX_BLOCKS);
    if first >= last || !DEMAND.any(first, last) {
        return;
    }
    let mut block = first;
    while block < last {
        if !DEMAND.piece_present(block) {
            block = ((block / Bits::PIECE_BLOCKS) + 1)
                .saturating_mul(Bits::PIECE_BLOCKS)
                .min(last);
            continue;
        }
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = in_word(word * 64, block, until);
        let bits = DEMAND.word_load(word) & mask;
        for bit in BitsOf(bits) {
            let b = word * 64 + bit;
            let _d = demand_lock(b);
            let _g = guard_lock(guard_shard(b));
            if !DEMAND.any(b, b + 1) {
                continue;
            }
            let mut old = 0u32;
            // SAFETY: disarming our own `PAGE_NOACCESS` guard before clearing
            // `DEMAND` so racing threads faulting on `PAGE_NOACCESS` never
            // observe `DEMAND == 0`.
            let ok = unsafe {
                VirtualProtect((b * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old)
            } != 0;
            if ok && old != PAGE_NOACCESS && old != PAGE_READWRITE {
                // SAFETY: address had a foreign protection; restore it.
                unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, old, &mut old) };
            }
            if DEMAND.fetch_clear(b) {
                DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                DEMAND_STATS[3].fetch_add(1, Ordering::Relaxed);
            }
        }
        block = until;
    }
}

/// Disarms armed demand blocks in `[first, last)` during unmapping/remapping/freeing.
///
/// Caller MUST hold `GUARDS` covering `[first, last)` (or `GuardSet::lock`).
/// Never acquires `DEMAND_LOCKS` (preventing AB-BA deadlocks with `MAPPING.write()`).
/// When `restore_rw` is true, restores `PAGE_READWRITE` BEFORE clearing `DEMAND`.
pub(super) fn disarm_demand_range_on_unmap(first: usize, last: usize, restore_rw: bool) -> usize {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READWRITE, VirtualProtect};
    if !demand_active() {
        return 0;
    }
    let last = last.min(Bits::MAX_BLOCKS);
    if first >= last || !DEMAND.any(first, last) {
        return 0;
    }
    let mut total = 0usize;
    let mut block = first;
    while block < last {
        if !DEMAND.piece_present(block) {
            block = ((block / Bits::PIECE_BLOCKS) + 1)
                .saturating_mul(Bits::PIECE_BLOCKS)
                .min(last);
            continue;
        }
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = in_word(word * 64, block, until);
        let bits = DEMAND.word_load(word) & mask;
        if bits != 0 {
            if restore_rw {
                for bit in BitsOf(bits) {
                    let b = word * 64 + bit;
                    let mut old = 0u32;
                    // SAFETY: caller holds `GUARDS` covering `b`; restore
                    // `PAGE_READWRITE` BEFORE clearing `DEMAND`.
                    let ok = unsafe {
                        VirtualProtect((b * BLOCK) as *const _, BLOCK, PAGE_READWRITE, &mut old)
                    } != 0;
                    if ok && old != PAGE_NOACCESS && old != PAGE_READWRITE {
                        // SAFETY: restore unexpected foreign protection.
                        unsafe { VirtualProtect((b * BLOCK) as *const _, BLOCK, old, &mut old) };
                    }
                }
            }
            let cleared = DEMAND.fetch_clear_word(word, bits);
            if cleared != 0 {
                let n = cleared.count_ones() as usize;
                DEMAND_ACTIVE.fetch_sub(n, Ordering::AcqRel);
                DEMAND_STATS[3].fetch_add(n as u64, Ordering::Relaxed);
                total += n;
            }
        }
        block = until;
    }
    total
}

/// Materializes a single `PAGE_NOACCESS` demand-guarded 64 KiB block on CPU
/// fault (`is_kernel == false`) or ahead of a kernel write / alias mapping
/// (`is_kernel == true`). Returns `true` if the block was demand-guarded and
/// is now accessible (`PAGE_READWRITE`), so a VEH fault can resume execution.
pub(super) fn materialize_demand_block(block: usize, is_write: bool, is_kernel: bool) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READWRITE, VirtualProtect};
    if block >= Bits::MAX_BLOCKS || !demand_active() || !DEMAND.any(block, block + 1) {
        return false;
    }
    let Some(_reentry) = PullGuard::enter() else {
        return false;
    };
    let _d = demand_lock(block);
    let va = block * BLOCK;
    if !DEMAND.any(block, block + 1) {
        return !is_kernel && if is_write { writable(va) } else { readable(va) };
    }
    let handler = HANDLER.read().unwrap_or_else(|e| e.into_inner()).clone();
    let beside_addr = crate::inplace::beside_raw(va, BLOCK);

    let ok = if let Some(addr) = beside_addr {
        // Physical-page view: materialize through whole-section view while title VA
        // stays `PAGE_NOACCESS` so sibling threads cannot observe partial bytes.
        let pulled = handler.as_ref().is_none_or(|f| f(block, is_write, Some(addr)));
        if pulled {
            let _g = guard_lock(guard_shard(block));
            if DEMAND.any(block, block + 1) {
                let mut old = 0u32;
                // SAFETY: restoring access to our own `PAGE_NOACCESS` block after
                // whole-section materialization completed.
                let vp = unsafe {
                    VirtualProtect(va as *const _, BLOCK, PAGE_READWRITE, &mut old)
                } != 0;
                let expected = vp && matches!(old, PAGE_NOACCESS | PAGE_READWRITE);
                if vp && !expected {
                    // SAFETY: restore unexpected foreign protection.
                    unsafe { VirtualProtect(va as *const _, BLOCK, old, &mut old) };
                }
                if DEMAND.fetch_clear(block) {
                    DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                }
                expected
            } else {
                false
            }
        } else {
            false
        }
    } else {
        // Non-view (`MEM_WRITE_WATCH`) allocation: restore `PAGE_READWRITE`
        // before invoking `pull` so the callback can write directly to `va`.
        let vp_ok = {
            let _g = guard_lock(guard_shard(block));
            if !DEMAND.any(block, block + 1) {
                return false;
            }
            let mut old = 0u32;
            // SAFETY: restoring access to our own `PAGE_NOACCESS` block so `pull`
            // can write materialized GPU bytes into `va`.
            let vp = unsafe {
                VirtualProtect(va as *const _, BLOCK, PAGE_READWRITE, &mut old)
            } != 0;
            if !vp {
                if DEMAND.fetch_clear(block) {
                    DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                }
                false
            } else if old != PAGE_NOACCESS && old != PAGE_READWRITE {
                // SAFETY: unexpected foreign protection; restore it.
                unsafe { VirtualProtect(va as *const _, BLOCK, old, &mut old) };
                if DEMAND.fetch_clear(block) {
                    DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                }
                false
            } else {
                true
            }
        };
        if !vp_ok {
            return false;
        }
        let pulled = handler.as_ref().is_none_or(|f| f(block, is_write, None));
        if DEMAND.fetch_clear(block) {
            DEMAND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
        }
        pulled
    };

    if ok {
        let stat_idx = if is_kernel {
            2
        } else if is_write {
            1
        } else {
            0
        };
        DEMAND_STATS[stat_idx].fetch_add(1, Ordering::Relaxed);
    }
    ok
}

/// Materializes every `PAGE_NOACCESS` demand-guarded block overlapping
/// `[at, at + len)` before a kernel write or alias view mapping.
pub(super) fn materialize_demand_range(at: usize, len: usize, is_write: bool, is_kernel: bool) {
    if !demand_active() || len == 0 {
        return;
    }
    let first = at / BLOCK;
    let last = at.saturating_add(len).div_ceil(BLOCK).min(Bits::MAX_BLOCKS);
    if first >= last || !DEMAND.any(first, last) {
        return;
    }
    let mut block = first;
    while block < last {
        if !DEMAND.piece_present(block) {
            block = ((block / Bits::PIECE_BLOCKS) + 1)
                .saturating_mul(Bits::PIECE_BLOCKS)
                .min(last);
            continue;
        }
        let word = block / 64;
        let until = ((word + 1) * 64).min(last);
        let mask = in_word(word * 64, block, until);
        let bits = DEMAND.word_load(word) & mask;
        for bit in BitsOf(bits) {
            let _ = materialize_demand_block(word * 64 + bit, is_write, is_kernel);
        }
        block = until;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stage C lazy demand-readback (`watch/demand.rs`): verifies `PAGE_NOACCESS`
    /// read fault, write fault, transparent `safecopy::copy`, `kernel_writing`
    /// pre-pull, `pull_demand_range`, `disarm_demand_range`, concurrent dual-thread
    /// single-pull deduplication, `guard_with_publishable` skipping `DEMAND` blocks,
    /// aliased-view refusal, and lock-free unmap disarm on real Win32 views.
    #[test]
    fn demand_noaccess_read_write_safecopy_kernel_concurrent_and_disarm() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::*;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        const BLOCKS: usize = 5;
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: creating a 5-block placeholder + anonymous pagefile section + 1-block alias slot + 1 write-watch block.
        let (at, alias_at, section, ww_at) = unsafe {
            let at = VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                BLOCKS * BLOCK,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            ) as usize;
            let alias_at = VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                BLOCK,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            ) as usize;
            let section = CreateFileMappingW(
                -1isize as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                (BLOCKS * BLOCK) as u32,
                std::ptr::null(),
            );
            let ww_at = VirtualAlloc(
                std::ptr::null(),
                BLOCK,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            ) as usize;
            (at, alias_at, section, ww_at)
        };
        assert_ne!(at, 0);
        assert_ne!(alias_at, 0);
        assert!(!section.is_null());
        assert_ne!(ww_at, 0);

        crate::inplace::title_memory_section(section as usize, (BLOCKS * BLOCK) as u64, false);
        // Map blocks 0..BLOCKS as one contiguous physical-page view.
        // SAFETY: mapping our test section onto the reserved placeholder.
        let mapped = unsafe {
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                at as *const _,
                0,
                BLOCKS * BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        assert!(!mapped.Value.is_null());
        crate::inplace::title_memory_view(at, BLOCKS * BLOCK, section as usize, 0);

        let first_block = at / BLOCK;
        let ww_block = ww_at / BLOCK;
        let pulls = Arc::new([const { AtomicUsize::new(0) }; BLOCKS]);
        let saw_beside = Arc::new([const { AtomicUsize::new(0) }; BLOCKS]);
        let pulls_cb = pulls.clone();
        let saw_beside_cb = saw_beside.clone();
        register_demand_handler(move |block, _is_write, beside| {
            if block == ww_block {
                let target = beside.unwrap_or(block * BLOCK);
                // SAFETY: `target` is our committed `MEM_WRITE_WATCH` block restored to RW.
                unsafe { (target as *mut u8).write_volatile(0xB7) };
                return true;
            }
            let Some(rel) = block.checked_sub(first_block).filter(|&r| r < BLOCKS) else {
                return false;
            };
            pulls_cb[rel].fetch_add(1, Ordering::SeqCst);
            let target = if let Some(addr) = beside {
                saw_beside_cb[rel].fetch_add(1, Ordering::SeqCst);
                addr
            } else {
                block * BLOCK
            };
            let fill = 0xA0u8 + rel as u8;
            // SAFETY: `target` is our 64 KiB `WholeView` (or restored RW title block).
            unsafe { (target as *mut u8).write_volatile(fill) };
            true
        });

        let all_blocks: Vec<usize> = (first_block..first_block + BLOCKS).collect();
        // Physical-page views not yet marked `g.clean` by `watch::writes()` must
        // refuse arming so pending CPU writes cannot be dropped.
        assert_eq!(arm_demand_blocks(&all_blocks), 0, "un-guarded view blocks must not arm");
        let _ = super::super::writes(at, at + BLOCKS * BLOCK, true).expect("view");

        assert_eq!(arm_demand_blocks(&all_blocks), BLOCKS);
        assert!(has_demand_in(at, BLOCKS * BLOCK));
        assert!(title_memory_has_demand_sections(&[(section as usize, 0, BLOCK)]));
        assert!(
            crate::inplace::beside(at, BLOCK).is_none(),
            "inplace::beside must refuse armed DEMAND blocks to prevent stale reads"
        );

        // `writes()` / `guard_with_publishable()` must skip DEMAND blocks without
        // turning `PAGE_NOACCESS` into `PAGE_READONLY` or marking them published.
        let _ = super::super::writes(at, at + BLOCKS * BLOCK, true);
        assert!(has_demand_in(at, BLOCKS * BLOCK));
        assert!(!super::super::published(at, at + BLOCKS * BLOCK));

        // Block 0: CPU READ fault materializes `0xA0` via `beside`.
        // SAFETY: VEH intercepts `PAGE_NOACCESS` and restores access before resuming.
        let b0 = unsafe { (at as *const u8).read_volatile() };
        assert_eq!(b0, 0xA0);
        assert_eq!(pulls[0].load(Ordering::SeqCst), 1);
        assert_eq!(saw_beside[0].load(Ordering::SeqCst), 1);
        assert!(!has_demand_in(at, BLOCK));

        // Block 1: CPU WRITE fault materializes `0xA1` at offset 0, then lands `0xCD` at offset 4.
        // SAFETY: VEH intercepts WRITE fault on `PAGE_NOACCESS` block 1.
        unsafe { ((at + BLOCK + 4) as *mut u8).write_volatile(0xCD) };
        // SAFETY: block 1 is now `PAGE_READWRITE`.
        assert_eq!(unsafe { ((at + BLOCK) as *const u8).read_volatile() }, 0xA1);
        // SAFETY: block 1 offset 4 holds our written byte.
        assert_eq!(unsafe { ((at + BLOCK + 4) as *const u8).read_volatile() }, 0xCD);
        assert_eq!(pulls[1].load(Ordering::SeqCst), 1);
        // Dirty un-scanned view block 1 must refuse arming until `writes()` re-guards it clean.
        assert_eq!(arm_demand_blocks(&[first_block + 1]), 0, "dirty view block must refuse arm");

        // Block 2: `safecopy::copy` must transparently materialize `0xA2` (NOT read zeros!).
        let mut dst = [0u8; 16];
        // SAFETY: `dst` is 16 bytes; block 2 is our `PAGE_NOACCESS` view.
        let copied = unsafe { crate::safecopy::copy(dst.as_mut_ptr(), (at + 2 * BLOCK) as *const u8, 16) };
        assert!(copied, "safecopy::copy must trigger demand pull instead of failing");
        assert_eq!(dst[0], 0xA2);
        assert_eq!(pulls[2].load(Ordering::SeqCst), 1);

        // Block 3: `pull_demand_range`, then re-arm + `kernel_writing`, then re-arm + `disarm_demand_range`.
        pull_demand_range(at + 3 * BLOCK, BLOCK);
        assert_eq!(pulls[3].load(Ordering::SeqCst), 1);
        assert!(!has_demand_in(at + 3 * BLOCK, BLOCK));
        // SAFETY: block 3 was just materialized to `PAGE_READWRITE`.
        assert_eq!(unsafe { ((at + 3 * BLOCK) as *const u8).read_volatile() }, 0xA3);

        let _ = super::super::writes(at + 3 * BLOCK, at + 4 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 3]), 1);
        let kw = super::super::kernel_writing(at + 3 * BLOCK, BLOCK);
        assert_eq!(pulls[3].load(Ordering::SeqCst), 2);
        assert!(!has_demand_in(at + 3 * BLOCK, BLOCK));
        drop(kw);

        let _ = super::super::writes(at + 3 * BLOCK, at + 4 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 3]), 1);
        disarm_demand_range(at + 3 * BLOCK, BLOCK);
        assert_eq!(pulls[3].load(Ordering::SeqCst), 2, "disarm must not call pull");
        assert!(!has_demand_in(at + 3 * BLOCK, BLOCK));
        // SAFETY: block 3 was disarmed back to `PAGE_READWRITE`.
        assert_eq!(unsafe { ((at + 3 * BLOCK) as *const u8).read_volatile() }, 0xA3);

        // Block 4: concurrent dual-thread READ fault invokes `pull` exactly once.
        let addr4 = at + 4 * BLOCK;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            // SAFETY: block 4 is armed `PAGE_NOACCESS` and materialized on fault.
            unsafe { (addr4 as *const u8).read_volatile() }
        });
        barrier.wait();
        // SAFETY: as above.
        let v_main = unsafe { (addr4 as *const u8).read_volatile() };
        let v_peer = t1.join().expect("peer thread");
        assert_eq!(v_main, 0xA4);
        assert_eq!(v_peer, 0xA4);
        assert_eq!(pulls[4].load(Ordering::SeqCst), 1, "concurrent fault must pull exactly once");

        // Block 3 (physical view via `beside`): 500-iter concurrent arm/disarm vs READ + `safecopy`.
        let addr3 = at + 3 * BLOCK;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_r = stop.clone();
        let reader = std::thread::spawn(move || {
            let mut dst = [0u8; 16];
            let mut reads = 0usize;
            while !stop_r.load(Ordering::Acquire) || reads < 500 {
                // SAFETY: `addr3` stays mapped throughout; VEH handles `PAGE_NOACCESS`.
                let v = unsafe { (addr3 as *const u8).read_volatile() };
                assert_eq!(v, 0xA3, "concurrent read must see materialized byte");
                // SAFETY: `dst` is 16 bytes and `addr3` stays mapped.
                let ok = unsafe { crate::safecopy::copy(dst.as_mut_ptr(), addr3 as *const u8, 16) };
                assert!(ok, "concurrent safecopy must not fail during disarm/re-arm race");
                assert_eq!(dst[0], 0xA3);
                reads += 1;
            }
        });
        for _ in 0..500 {
            let _ = super::super::writes(addr3, addr3 + BLOCK, true);
            let _ = arm_demand_blocks(&[first_block + 3]);
            std::thread::yield_now();
            disarm_demand_range(addr3, BLOCK);
        }
        stop.store(true, Ordering::Release);
        reader.join().expect("reader thread");

        // `MEM_WRITE_WATCH` block (`beside == None`): 500-iter concurrent arm/disarm vs
        // READ + `safecopy` + WRITE stress test exercising both READ and WRITE re-arm races.
        // SAFETY: seed byte 0 with `0xB7` before starting the concurrent race.
        unsafe { (ww_at as *mut u8).write_volatile(0xB7) };
        let stop_ww = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_ww_r = stop_ww.clone();
        let ww_peer = std::thread::spawn(move || {
            let mut dst = [0u8; 16];
            let mut iters = 0usize;
            while !stop_ww_r.load(Ordering::Acquire) || iters < 500 {
                // SAFETY: `ww_at` stays committed throughout; VEH handles `PAGE_NOACCESS`.
                let v = unsafe { (ww_at as *const u8).read_volatile() };
                assert_eq!(v, 0xB7);
                // SAFETY: `dst` is 16 bytes and `ww_at` stays committed.
                let ok = unsafe { crate::safecopy::copy(dst.as_mut_ptr(), ww_at as *const u8, 16) };
                assert!(ok, "concurrent MEM_WRITE_WATCH safecopy must not fail");
                assert_eq!(dst[0], 0xB7);
                // SAFETY: offset 8 write exercises concurrent WRITE fault during arm/disarm ping-pong.
                unsafe { ((ww_at + 8) as *mut u8).write_volatile((iters & 0xFF) as u8) };
                iters += 1;
            }
        });
        for _ in 0..500 {
            let _ = arm_demand_blocks(&[ww_block]);
            std::thread::yield_now();
            disarm_demand_range(ww_at, BLOCK);
        }
        stop_ww.store(true, Ordering::Release);
        ww_peer.join().expect("ww peer thread");
        disarm_demand_range(ww_at, BLOCK);

        // `title_memory_pull_demand_sections` materializes armed view block 2 before remap.
        let _ = super::super::writes(at + 2 * BLOCK, at + 3 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 2]), 1);
        let pulls2_before = pulls[2].load(Ordering::SeqCst);
        title_memory_pull_demand_sections(&[(section as usize, (2 * BLOCK) as u64, BLOCK)]);
        assert_eq!(pulls[2].load(Ordering::SeqCst), pulls2_before + 1);
        assert!(!has_demand_in(at + 2 * BLOCK, BLOCK));

        // Sub-64 KiB `title_memory_written` on an armed block must materialize rather
        // than silently disarm; whole-64 KiB disarms without calling `pull`.
        let _ = super::super::writes(at + 2 * BLOCK, at + 3 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 2]), 1);
        let pulls2_sub0 = pulls[2].load(Ordering::SeqCst);
        super::super::title_memory_written(at + 2 * BLOCK, 4096, true);
        assert_eq!(pulls[2].load(Ordering::SeqCst), pulls2_sub0 + 1, "leading partial write must materialize");
        assert!(!has_demand_in(at + 2 * BLOCK, BLOCK));

        let _ = super::super::writes(at + 2 * BLOCK, at + 3 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 2]), 1);
        let pulls2_sub1 = pulls[2].load(Ordering::SeqCst);
        super::super::title_memory_written(at + 2 * BLOCK + 4096, 4096, true);
        assert_eq!(pulls[2].load(Ordering::SeqCst), pulls2_sub1 + 1, "interior partial write must materialize");
        assert!(!has_demand_in(at + 2 * BLOCK, BLOCK));

        let _ = super::super::writes(at + 2 * BLOCK, at + 3 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 2]), 1);
        let pulls2_full = pulls[2].load(Ordering::SeqCst);
        super::super::title_memory_written(at + 2 * BLOCK, BLOCK, true);
        assert_eq!(pulls[2].load(Ordering::SeqCst), pulls2_full, "whole-block write disarms without pull");
        assert!(!has_demand_in(at + 2 * BLOCK, BLOCK));

        // Multi-page view split check.
        // SAFETY: clobber byte 0 with a sentinel before re-guarding and re-arming block 0.
        unsafe { (at as *mut u8).write_volatile(0x00) };
        let _ = super::super::writes(at, at + BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block]), 1);
        assert!(!title_memory_has_demand_ranges(&[(at + 2 * BLOCK, BLOCK)]));
        assert!(title_memory_has_demand_ranges(&[(at, 3 * BLOCK)]));
        let pulls0_before_split = pulls[0].load(Ordering::SeqCst);
        title_memory_pull_demand_ranges(&[(at, 3 * BLOCK)]);
        assert_eq!(pulls[0].load(Ordering::SeqCst), pulls0_before_split + 1);
        // SAFETY: block 0 was materialized before view split and still shows `0xA0`.
        assert_eq!(unsafe { (at as *const u8).read_volatile() }, 0xA0);

        // Aliasing an ALREADY-ARMED block via `title_memory_view` must pull GPU bytes
        // before exposing the alias so both views observe `0xA0`, then refuse re-arming.
        // SAFETY: clobber byte 0 with a sentinel before re-guarding and re-arming block 0.
        unsafe { (at as *mut u8).write_volatile(0x00) };
        let _ = super::super::writes(at, at + BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block]), 1);
        let pulls0_before_alias = pulls[0].load(Ordering::SeqCst);
        // SAFETY: mapping an alias of page 0 at `alias_at`.
        let alias_view = unsafe {
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                alias_at as *const _,
                0,
                BLOCK,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        assert!(!alias_view.Value.is_null());
        crate::inplace::title_memory_view(alias_at, BLOCK, section as usize, 0);
        assert_eq!(
            pulls[0].load(Ordering::SeqCst),
            pulls0_before_alias + 1,
            "mapping an alias onto an armed block must materialize GPU bytes"
        );
        assert!(!has_demand_in(at, BLOCK));
        // SAFETY: block 0 was materialized to `PAGE_READWRITE` and shares physical backing with `alias_at`.
        assert_eq!(unsafe { (at as *const u8).read_volatile() }, 0xA0);
        // SAFETY: `alias_at` maps the same physical page 0.
        assert_eq!(unsafe { (alias_at as *const u8).read_volatile() }, 0xA0);
        assert_eq!(arm_demand_blocks(&[first_block]), 0, "aliased block must not arm");

        // Re-guard and re-arm unaliased block 1, then verify `title_memory_unmapping` disarms cleanly.
        let _ = super::super::writes(at + BLOCK, at + 2 * BLOCK, true);
        assert_eq!(arm_demand_blocks(&[first_block + 1]), 1);
        let pulls_before_unmap = pulls[1].load(Ordering::SeqCst);
        super::super::title_memory_unmapping(at, BLOCKS * BLOCK);
        assert!(!has_demand_in(at, BLOCKS * BLOCK));
        assert_eq!(pulls[1].load(Ordering::SeqCst), pulls_before_unmap);
        let stats = demand_stats();
        assert!(stats[1] >= 3 && stats[2] >= 1 && stats[3] >= 3 && stats[4] >= 2);

        // Clean up handler, views, section, and placeholders.
        clear_demand_handler();
        super::super::title_memory_unmapping(alias_at, BLOCK);
        // SAFETY: unmapping test views and freeing placeholders/section/write-watch block.
        unsafe {
            UnmapViewOfFile2(GetCurrentProcess(), mapped, MEM_PRESERVE_PLACEHOLDER);
            UnmapViewOfFile2(GetCurrentProcess(), alias_view, MEM_PRESERVE_PLACEHOLDER);
            super::super::title_memory_freed(at, BLOCKS * BLOCK);
            super::super::title_memory_freed(alias_at, BLOCK);
            super::super::title_memory_freed(ww_at, BLOCK);
            crate::inplace::title_memory_section_gone(section as usize);
            VirtualFree(at as *mut _, 0, MEM_RELEASE);
            VirtualFree(alias_at as *mut _, 0, MEM_RELEASE);
            VirtualFree(ww_at as *mut _, 0, MEM_RELEASE);
            CloseHandle(section);
        }
    }
}
