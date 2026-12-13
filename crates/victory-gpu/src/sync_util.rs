//! Shared synchronisation helpers reused across `victory-gpu` modules.
//!
//! Centralises poison-recovering mutex/rwlock acquisition (replacing hundreds
//! of ad-hoc `.lock().unwrap_or_else(|e| e.into_inner())` call sites) and
//! provides a small RAII [`FenceWaiter`] around a D3D12 fence + Win32 event
//! handle so GPU synchronisation paths do not duplicate event lifecycle code.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
};
use windows::Win32::System::Threading::CreateEventW;

/// Locks `mutex`, recovering the inner guard if a previous holder panicked.
#[inline]
pub(crate) fn lock_recover<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Acquires a shared read guard on `lock`, recovering from poison.
#[inline]
#[allow(dead_code)]
pub(crate) fn read_recover<T: ?Sized>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

/// Acquires an exclusive write guard on `lock`, recovering from poison.
#[inline]
#[allow(dead_code)]
pub(crate) fn write_recover<T: ?Sized>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

/// Reusable D3D12 fence paired with a Win32 auto-reset event for blocking waits.
#[allow(dead_code)]
pub(crate) struct FenceWaiter {
    fence: ID3D12Fence,
    event: HANDLE,
    next: u64,
}

// SAFETY: `ID3D12Fence` is free-threaded and `HANDLE` is a Win32 kernel event
// handle owned exclusively by this `FenceWaiter`.
unsafe impl Send for FenceWaiter {}

#[allow(dead_code)]
impl FenceWaiter {
    /// Creates a fence initialised to `0` and an auto-reset Win32 event.
    pub(crate) fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        // SAFETY: plain fence + auto-reset unnamed event creation.
        unsafe {
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Self { fence, event, next: 0 })
        }
    }

    /// Signals `queue` with a fresh monotonically increasing fence value and
    /// blocks until the GPU reaches it.
    pub(crate) fn signal_and_wait(&mut self, queue: &ID3D12CommandQueue) -> windows::core::Result<u64> {
        self.next = self.next.wrapping_add(1);
        let value = self.next;
        // SAFETY: live queue, fence, and owned Win32 event handle.
        unsafe {
            queue.Signal(&self.fence, value)?;
            crate::host::wait_fence_checked(
                crate::host::host().map(|h| &h.device),
                &self.fence,
                value,
                self.event,
                "fence_waiter",
            )
            .map_err(|_| {
                windows::core::Error::from_hresult(windows::core::HRESULT(0x887A_0005u32 as i32))
            })?;
        }
        Ok(value)
    }

    /// Returns the underlying D3D12 fence.
    #[inline]
    pub(crate) fn fence(&self) -> &ID3D12Fence {
        &self.fence
    }
}

impl Drop for FenceWaiter {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            // SAFETY: owned Win32 event handle created by `CreateEventW`.
            let _ = unsafe { CloseHandle(self.event) };
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/sync_util.rs"]
mod tests;
