//! Opt-in D3D12 GPU debug markers (`VICTORY_GPU_MARKERS=1`) for external
//! profilers (NVIDIA Nsight Systems `--trace=dx12,dx12-annotations`, NVIDIA
//! Nsight Graphics, and Microsoft PIX for Windows).
//!
//! Disabled by default (`OnceLock<bool>`) so regular gameplay pays a single
//! predicted relaxed branch and zero D3D12 driver overhead. When enabled, labels
//! are formatted into a fixed stack buffer (no heap allocation on hot paths)
//! and emitted through standard `ID3D12GraphicsCommandList::BeginEvent` /
//! `EndEvent` and `ID3D12CommandQueue::BeginEvent` / `EndEvent` using the
//! standard `WINPIX_EVENT_ANSI_VERSION` (`1`) metadata tag recognised natively
//! by PIX, Nsight Systems, and Nsight Graphics without any external runtime DLL.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{ID3D12CommandQueue, ID3D12GraphicsCommandList};

/// Standard `WINPIX_EVENT_ANSI_VERSION` metadata identifier (`pix3_win.h`):
/// NUL-terminated ASCII/UTF-8 string payload with no extra runtime DLL needed.
const PIX_EVENT_ANSI_VERSION: u32 = 1;

/// Maximum stack-encoded event payload size (including the trailing NUL byte).
const MAX_LABEL_BYTES: usize = 128;

/// Returns whether D3D12 GPU debug markers are active (`VICTORY_GPU_MARKERS=1`).
#[inline]
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_MARKERS").is_some_and(|v| v == "1"))
}

/// Encodes `label` into a NUL-terminated ASCII/UTF-8 byte slice on the stack,
/// truncating cleanly on UTF-8 character boundaries and sanitising interior
/// NUL bytes so external profiler parsers never see a truncated or invalid blob.
#[inline]
fn encode_ansi_label<'a>(label: &str, buf: &'a mut [u8; MAX_LABEL_BYTES]) -> &'a [u8] {
    let max_body = MAX_LABEL_BYTES - 1;
    let bytes = label.as_bytes();
    let mut len = bytes.len().min(max_body);
    // Avoid splitting a multi-byte UTF-8 sequence when truncating.
    while len > 0 && !label.is_char_boundary(len) {
        len -= 1;
    }
    for (dst, &src) in buf[..len].iter_mut().zip(&bytes[..len]) {
        *dst = if src == 0 { b' ' } else { src };
    }
    buf[len] = 0;
    &buf[..=len]
}

/// Begins a D3D12 command-list event region when `VICTORY_GPU_MARKERS=1`.
/// Returns `true` iff `BeginEvent` was emitted and must be paired with [`end_list`].
#[inline]
pub(crate) fn begin_list(list: &ID3D12GraphicsCommandList, label: &str) -> bool {
    if !enabled() {
        return false;
    }
    let mut buf = [0u8; MAX_LABEL_BYTES];
    let payload = encode_ansi_label(label, &mut buf);
    // SAFETY: `list` is an open host command list and `payload` is a valid
    // NUL-terminated ANSI/UTF-8 buffer for `WINPIX_EVENT_ANSI_VERSION`.
    unsafe {
        list.BeginEvent(PIX_EVENT_ANSI_VERSION, Some(payload.as_ptr().cast()), payload.len() as u32);
    }
    true
}

/// Ends a D3D12 command-list event region opened by [`begin_list`].
#[inline]
pub(crate) fn end_list(list: &ID3D12GraphicsCommandList, active: bool) {
    if !active {
        return;
    }
    // SAFETY: paired with a prior `BeginEvent` on the same open host command list.
    unsafe {
        list.EndEvent();
    }
}

/// RAII scope guard for a D3D12 command-list debug marker region.
pub(crate) struct ListScope<'a> {
    list: &'a ID3D12GraphicsCommandList,
    active: bool,
}

impl<'a> ListScope<'a> {
    #[inline]
    pub(crate) fn new(list: &'a ID3D12GraphicsCommandList, label: &str) -> Self {
        let active = begin_list(list, label);
        Self { list, active }
    }
}

impl Drop for ListScope<'_> {
    #[inline]
    fn drop(&mut self) {
        end_list(self.list, self.active);
    }
}

/// Opens a scoped D3D12 command-list debug marker when `VICTORY_GPU_MARKERS=1`.
#[inline]
pub(crate) fn scoped_list<'a>(list: &'a ID3D12GraphicsCommandList, label: &str) -> ListScope<'a> {
    ListScope::new(list, label)
}

/// Begins a D3D12 command-queue event region when `VICTORY_GPU_MARKERS=1`.
#[inline]
pub(crate) fn begin_queue(queue: &ID3D12CommandQueue, label: &str) -> bool {
    if !enabled() {
        return false;
    }
    let mut buf = [0u8; MAX_LABEL_BYTES];
    let payload = encode_ansi_label(label, &mut buf);
    // SAFETY: `queue` is our live host direct queue and `payload` is a valid
    // NUL-terminated ANSI/UTF-8 buffer for `WINPIX_EVENT_ANSI_VERSION`.
    unsafe {
        queue.BeginEvent(PIX_EVENT_ANSI_VERSION, Some(payload.as_ptr().cast()), payload.len() as u32);
    }
    true
}

/// Ends a D3D12 command-queue event region opened by [`begin_queue`].
#[inline]
pub(crate) fn end_queue(queue: &ID3D12CommandQueue, active: bool) {
    if !active {
        return;
    }
    // SAFETY: paired with a prior `BeginEvent` on the same host queue.
    unsafe {
        queue.EndEvent();
    }
}

/// RAII scope guard for a D3D12 command-queue debug marker region.
pub(crate) struct QueueScope<'a> {
    queue: &'a ID3D12CommandQueue,
    active: bool,
}

impl<'a> QueueScope<'a> {
    #[inline]
    pub(crate) fn new(queue: &'a ID3D12CommandQueue, label: &str) -> Self {
        let active = begin_queue(queue, label);
        Self { queue, active }
    }
}

impl Drop for QueueScope<'_> {
    #[inline]
    fn drop(&mut self) {
        end_queue(self.queue, self.active);
    }
}

/// Opens a scoped D3D12 command-queue debug marker when `VICTORY_GPU_MARKERS=1`.
#[inline]
pub(crate) fn scoped_queue<'a>(queue: &'a ID3D12CommandQueue, label: &str) -> QueueScope<'a> {
    QueueScope::new(queue, label)
}

#[cfg(test)]
#[path = "../../tests/unit/host/markers.rs"]
mod tests;
