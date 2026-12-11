//! The title's write-combined heap, committed on demand as it is allocated and
//! decommitted (`MEM_DECOMMIT`) as it is freed.
//!
//! Adapted from community `larp` (`larp-gpu/src/wcdemand.rs`):
//! - The title commits its entire write-combined heap upfront via
//!   `XMemVirtualAlloc(0, size, MEM_COMMIT | MEM_RESERVE | 2 MiB, 0x283, 0x2404)`
//!   (`2,199 MB` on Series X) and manages sub-allocations out-of-band through
//!   `xmem_extheap_alloc_vfn` / `xmem_extheap_free_vfn`.
//! - When both allocator vtable entries are verified and detoured before the
//!   title runs (`arm`), `XMemVirtualAlloc` reserves the heap with
//!   `MEM_RESERVE | MEM_WRITE_WATCH` (no upfront `MEM_COMMIT`), commits exact
//!   4 KiB page spans on `allocated`, and calls `VirtualFree(MEM_DECOMMIT)` on
//!   whole pages not shared by any live neighbour on `freeing` — BEFORE the
//!   title allocator hears of the free, so no concurrent allocation can observe
//!   an un-recommitted range.
//! - Any read OR write fault inside `[base, end)` outside a live allocation
//!   (e.g. a title read-after-free or our own `safecopy` reading a buffer just
//!   released) commits the faulting 4 KiB page and resumes execution cleanly
//!   (`fault`). Unlike our earlier page-fault-only experiment, this NEVER fails
//!   `safecopy` reads and NEVER generates per-page VAD-lock storms.
//!
//! `VICTORY_WC_DEMAND=0` disables demand-commit and keeps the title's upfront
//! `MEM_COMMIT`.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_DECOMMIT, VirtualAlloc, VirtualFree};

/// Host page granularity (4 KiB).
const PAGE: usize = 4096;

/// Exact console `XMemVirtualAlloc(kind, flags, protect)` signature of the
/// title's write-combined heap (memtype 2: `MEM_COMMIT | MEM_RESERVE | 2 MiB`,
/// `flags = 0x283`, `protect = 0x2404`). No other allocation of the title
/// passes this triple.
const WC_HEAP: (u32, u64, u32) = (0x2000_3000, 0x283, 0x2404);

/// Address of the title's WC heap allocator object (`0` until [`arm`]).
static ALLOCATOR: AtomicUsize = AtomicUsize::new(0);
/// Reserved heap `[base, end)` and host page protection (`0` until [`reserved`]).
static RANGE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static PROTECT: AtomicUsize = AtomicUsize::new(0);
/// Live allocations in the WC heap by base address -> byte length.
static LIVE: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

/// Counters:
/// - `[0]`: committed bytes across live allocations (shared edge pages counted per owner)
/// - `[1]`: peak of `[0]`
/// - `[2]`: pages committed by the out-of-allocation fault handler
/// - `[3]`: `VirtualAlloc(MEM_COMMIT)` failures
/// - `[4..8]`: per-interval commits, commit ns, decommits, decommit ns
static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const COMMITS: usize = 4;
const COMMIT_NS: usize = 5;
const DECOMMITS: usize = 6;
const DECOMMIT_NS: usize = 7;
/// Frame counter when [`figures`] last took the per-frame counts.
static FIGURES_FRAME: AtomicU64 = AtomicU64::new(0);

/// Whether WC-heap demand commit is enabled (`VICTORY_WC_DEMAND`, on by
/// default in production builds; `=0` disables).
pub fn enabled() -> bool {
    crate::prod_default!("VICTORY_WC_DEMAND")
}

/// Arms demand commit for the title's write-combined heap after both
/// `xmem_extheap_alloc_vfn` and `xmem_extheap_free_vfn` detours are in place.
/// Call before the title runs.
pub fn arm(allocator: usize) {
    if enabled() && allocator != 0 {
        ALLOCATOR.store(allocator, Relaxed);
    }
}

/// Whether an `XMemVirtualAlloc` call with the original console `(kind, flags,
/// protect)` is the write-combined heap and should be reserved without upfront
/// `MEM_COMMIT`.
pub fn on_demand(kind: u32, flags: u64, protect: u32) -> bool {
    ALLOCATOR.load(Relaxed) != 0 && (kind, flags, protect) == WC_HEAP
}

/// Records the write-combined heap reservation `[base, base + len)` and the
/// host protection `protect` used to commit its pages, and installs the
/// fallback VEH handler.
pub fn reserved(base: usize, len: usize, protect: u32) {
    if base == 0 || len == 0 {
        return;
    }
    PROTECT.store(protect as usize, Relaxed);
    RANGE[1].store(base.saturating_add(len), Relaxed);
    RANGE[0].store(base, Relaxed);
    install();
    tracing::info!(
        base = format_args!("{base:#x}"),
        len_mb = len >> 20,
        "wcdemand: write-combined heap reserved on demand (commits on alloc, MEM_DECOMMIT on free)"
    );
}

#[inline]
fn in_range(at: usize) -> bool {
    let base = RANGE[0].load(Relaxed);
    base != 0 && base <= at && at < RANGE[1].load(Relaxed)
}

/// Whether `[start, end)` lies entirely inside the active demand-committed WC
/// reservation. Used by `watch::promote_cold_ww` to promote whole-64 KiB
/// `MEM_RESERVE` runs directly into `COLD_WW_PROTECTED` with zero `VirtualProtect`.
#[inline]
pub(crate) fn is_wc_range(start: usize, end: usize) -> bool {
    let base = RANGE[0].load(Relaxed);
    base != 0 && start >= base && end <= RANGE[1].load(Relaxed)
}

fn live() -> std::sync::MutexGuard<'static, BTreeMap<usize, usize>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pure range computation for [`freeing`]: given an allocation `[at, at + len)`
/// being removed and its nearest surviving neighbours (`below` = end of
/// predecessor, `above` = start of successor), returns the page-aligned
/// `[from, to)` span of whole 4 KiB pages exclusively owned by `[at, at + len)`
/// that may be safely passed to `VirtualFree(..., MEM_DECOMMIT)`.
fn exclusive_decommit_span(at: usize, len: usize, below: usize, above: usize) -> (usize, usize) {
    let from = (at & !(PAGE - 1)).max(below.next_multiple_of(PAGE));
    let to = (at + len).next_multiple_of(PAGE).min(above & !(PAGE - 1));
    (from, to)
}

/// Called right after `xmem_extheap_alloc_vfn(allocator, size, align)` returns
/// `at`: commits `[page_lo, page_hi)` before the title writes or reads it.
pub fn allocated(allocator: usize, at: usize, len: usize) {
    if at == 0 || allocator != ALLOCATOR.load(Relaxed) || !in_range(at) {
        return;
    }
    let len = len.max(1);
    let (from, to) = (at & !(PAGE - 1), (at + len).next_multiple_of(PAGE));
    let mut live = live();
    live.insert(at, len);
    crate::watch::open_cold_ww_range(from / crate::watch::PAGE, to.div_ceil(crate::watch::PAGE), true);
    let started = std::time::Instant::now();
    // SAFETY: pages inside the WC heap's reservation; committing an already-
    // committed edge page is a no-op and preserves its bytes and write-watch state.
    let done = unsafe { VirtualAlloc(from as *const _, to - from, MEM_COMMIT, PROTECT.load(Relaxed) as u32) };
    COUNTS[COMMIT_NS].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    COUNTS[COMMITS].fetch_add(1, Relaxed);
    if done.is_null() {
        let error = std::io::Error::last_os_error();
        COUNTS[3].fetch_add(1, Relaxed);
        tracing::error!(
            at = format_args!("{at:#x}"),
            len,
            %error,
            "wcdemand: failed to commit allocation pages in write-combined heap"
        );
        return;
    }
    let now = COUNTS[0].fetch_add((to - from) as u64, Relaxed) + (to - from) as u64;
    COUNTS[1].fetch_max(now, Relaxed);
}

/// Called right before `xmem_extheap_free_vfn(allocator, at)`: decommits every
/// whole 4 KiB page of the allocation not shared with a live neighbour.
pub fn freeing(allocator: usize, at: usize) {
    if at == 0 || allocator != ALLOCATOR.load(Relaxed) || !in_range(at) {
        return;
    }
    let mut live = live();
    let Some(len) = live.remove(&at) else {
        return;
    };
    let below = live.range(..at).next_back().map_or(0, |(&a, &n)| a + n);
    let above = live.range(at..).next().map_or(usize::MAX, |(&a, _)| a);
    let (from, to) = exclusive_decommit_span(at, len, below, above);
    COUNTS[0].fetch_sub(((at + len).next_multiple_of(PAGE) - (at & !(PAGE - 1))) as u64, Relaxed);
    if from < to {
        crate::watch::open_cold_ww_range(from / crate::watch::PAGE, to.div_ceil(crate::watch::PAGE), true);
        let started = std::time::Instant::now();
        // SAFETY: whole pages within our WC reservation that no live allocation
        // covers; the title allocator has not released `[at, at + len)` yet so
        // no concurrent allocation can receive these pages before `VirtualFree` finishes.
        unsafe { VirtualFree(from as *mut _, to - from, MEM_DECOMMIT) };
        COUNTS[DECOMMIT_NS].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
        COUNTS[DECOMMITS].fetch_add(1, Relaxed);
    }
}

/// Handles a read (`what == 0`) or write (`what == 1`) access violation at `at`
/// inside the WC heap reservation by committing its 4 KiB page and returning
/// `true` so execution resumes cleanly.
///
/// Called both from our own vectored exception handler and directly from
/// `watch::on_write` BEFORE `safecopy::failing_exit` so VEH registration order
/// can never cause a `safecopy` read of a just-freed WC buffer to abort.
pub(crate) fn fault(what: usize, at: usize, code: usize) -> bool {
    if what > 1 || !in_range(at) {
        return false;
    }
    if what == 1 && crate::watch::handle_cold_ww_fault(at) {
        return true;
    }
    if what == 0 {
        let block = at / crate::watch::PAGE;
        crate::watch::open_cold_ww_range(block, block + 1, true);
    }
    let page = at & !(PAGE - 1);
    // SAFETY: a page inside the WC heap reservation. No lock is taken: if a
    // concurrent `freeing` decommits the same page simultaneously, the access
    // simply faults once more and commits again cleanly.
    if unsafe { VirtualAlloc(page as *const _, PAGE, MEM_COMMIT, PROTECT.load(Relaxed) as u32) }.is_null() {
        return false;
    }
    if COUNTS[2].fetch_add(1, Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            code = format_args!("{code:#x}"),
            write = what == 1,
            "wcdemand: access outside a live WC allocation; committed its 4 KiB page"
        );
    }
    true
}

/// Telemetry snapshot for [`crate::hostmem`]:
/// `([live_committed_bytes, peak_bytes, outside_fault_pages, failed_commits], [commits_per_f, commit_ms_per_f, decommits_per_f, decommit_ms_per_f])`.
/// `None` when demand-commit is not active.
pub(crate) fn figures() -> Option<([u64; 4], [f64; 4])> {
    if RANGE[0].load(Relaxed) == 0 {
        return None;
    }
    let now = crate::frames_begun();
    let frames = now.saturating_sub(FIGURES_FRAME.swap(now, Relaxed)).max(1) as f64;
    let per_frame = [COMMITS, COMMIT_NS, DECOMMITS, DECOMMIT_NS].map(|i| {
        let n = COUNTS[i].swap(0, Relaxed) as f64 / frames;
        if i == COMMIT_NS || i == DECOMMIT_NS { n / 1e6 } else { n }
    });
    Some((std::array::from_fn(|i| COUNTS[i].load(Relaxed)), per_frame))
}

/// Installs the fallback vectored exception handler once so out-of-allocation
/// accesses work even before `watch::on_write` is installed.
fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn outside(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the OS passes the live exception record during VEH dispatch.
        let r = unsafe { &*(*info).ExceptionRecord };
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && fault(r.ExceptionInformation[0], r.ExceptionInformation[1], r.ExceptionAddress as usize)
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        EXCEPTION_CONTINUE_SEARCH
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: `outside` only inspects the exception record and commits pages in
    // our WC reservation.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(outside));
    });
}

#[cfg(test)]
#[path = "../tests/unit/wcdemand.rs"]
mod tests;
