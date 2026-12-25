//! Asynchronous D3D12 heap and resource teardown (`victory-heap-release`).
//!
//! Dropping large `ID3D12Heap` / `ID3D12Resource` objects synchronously on
//! translator or streaming threads can stall WDDM for tens of milliseconds.
//! This module defers teardown to a single `THREAD_PRIORITY_BELOW_NORMAL`
//! background reaper thread with a strict `256 MiB` pending budget, and
//! bypasses deferral immediately (dropping synchronously off-lock) whenever
//! VRAM pressure leaves `VramZone::Green` or OS commit is critical.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};

use windows::Win32::Graphics::Direct3D12::{ID3D12Heap, ID3D12Resource};

/// Maximum total bytes queued for asynchronous teardown (`256 MiB`).
const MAX_DEFERRED_BYTES: u64 = 256 << 20;
const REAPER_QUEUE: usize = 8;

static PENDING_RELEASE: AtomicU64 = AtomicU64::new(0);

struct DeferredBytes<'a> {
    pending: &'a AtomicU64,
    bytes: u64,
}

impl Drop for DeferredBytes<'_> {
    fn drop(&mut self) {
        self.pending.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

fn reserve_release<'a>(
    pending: &'a AtomicU64,
    bytes: u64,
    vram_green: bool,
    critical_commit: bool,
) -> Option<DeferredBytes<'a>> {
    if !vram_green || critical_commit || bytes == 0 {
        return None;
    }
    pending
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|&total| total <= MAX_DEFERRED_BYTES)
        })
        .ok()?;
    Some(DeferredBytes { pending, bytes })
}

#[allow(dead_code)]
enum ReleaseItem {
    Heap(ID3D12Heap),
    Resource(ID3D12Resource),
}

// SAFETY: D3D12 COM objects (`ID3D12Heap` / `ID3D12Resource`) are free-threaded
// and safe to release (`IUnknown::Release`) on any thread.
unsafe impl Send for ReleaseItem {}

struct ReleaseJob {
    _item: ReleaseItem,
    _reservation: DeferredBytes<'static>,
}

fn reaper() -> Option<&'static mpsc::SyncSender<ReleaseJob>> {
    if cfg!(test) {
        return None;
    }
    static REAPER: OnceLock<Option<mpsc::SyncSender<ReleaseJob>>> = OnceLock::new();
    REAPER
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<ReleaseJob>(REAPER_QUEUE);
            std::thread::Builder::new()
                .name("victory-heap-release".into())
                .spawn(move || {
                    #[cfg(windows)]
                    // SAFETY: lowers only this background reaper thread's priority so
                    // WDDM teardown never preempts title or list-translator threads.
                    unsafe {
                        use windows_sys::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                        };
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    for job in rx {
                        drop(job);
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

fn defer_item(item: ReleaseItem, bytes: u64) {
    let vram_green = crate::host::current_vram_zone() == crate::host::VramZone::Green;
    let critical = crate::residency::critical_commit();
    if let Some(reservation) = reserve_release(&PENDING_RELEASE, bytes, vram_green, critical)
        && let Some(tx) = reaper()
    {
        let job = ReleaseJob { _item: item, _reservation: reservation };
        // If the bounded queue is full or disconnected, `job` drops right here
        // off-lock, releasing both the COM object and its byte reservation.
        let _ = tx.try_send(job);
        return;
    }
    drop(item);
}

/// Defers releasing a retired `ID3D12Heap` onto `victory-heap-release` when
/// VRAM is `Green`, commit is healthy, and pending bytes stay `<= 256 MiB`;
/// otherwise drops `heap` synchronously off-lock.
pub(crate) fn defer_heap(heap: ID3D12Heap, bytes: u64) {
    defer_item(ReleaseItem::Heap(heap), bytes);
}

/// Defers releasing a retired `ID3D12Resource` onto `victory-heap-release`
/// under the same budget and pressure guardrails as [`defer_heap`].
#[allow(dead_code)]
pub(crate) fn defer_resource(res: ID3D12Resource, bytes: u64) {
    defer_item(ReleaseItem::Resource(res), bytes);
}

#[cfg(test)]
#[path = "../tests/unit/heap_release.rs"]
mod tests;
