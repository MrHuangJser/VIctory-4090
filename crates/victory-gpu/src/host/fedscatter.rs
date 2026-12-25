//! Prelude scatter copies (`fedscatter`) from host `Shadow::buffer` ranges into
//! per-list `CardConstPool` slots (`prelude_card_snapshot`).
//!
//! Strictly `Shadow`-backed (zero `heapfeed`): each snapshot calls
//! `shadow.refresh(list, address, len)` at record time so `Shadow::buffer` is
//! up-to-date in VRAM before the prelude runs, then `fedscatter::record` copies
//! from `Shadow::buffer` into the 256B-aligned `CardConstPool` destination and
//! emits a scoped `D3D12_BUFFER_BARRIER` (`COPY -> ALL_SHADING`) per unique
//! destination slab.

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

/// One prelude scatter copy from a `Shadow::buffer` into a `CardConstPool` slab.
#[derive(Clone)]
pub(crate) struct ScatterJob {
    pub(crate) src: ID3D12Resource,
    pub(crate) src_offset: u64,
    pub(crate) dst: ID3D12Resource,
    pub(crate) dst_offset: u64,
    pub(crate) len: u32,
    pub(crate) padded: u32,
}

// SAFETY: D3D12 `ID3D12Resource` COM pointers are free-threaded.
unsafe impl Send for ScatterJob {}
// SAFETY: `record` only reads `&[ScatterJob]` on one worker at a time.
unsafe impl Sync for ScatterJob {}

/// Pure metadata representation of a scatter copy for coalescing unit tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct ScatterSpan {
    pub(crate) src_key: usize,
    pub(crate) src_offset: u64,
    pub(crate) dst_key: usize,
    pub(crate) dst_offset: u64,
    pub(crate) len: u32,
    pub(crate) padded: u32,
}

/// Coalesces contiguous unpadded scatter spans sharing the same `(src, dst)`
/// resources into fewer `CopyBufferRegion` calls.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn coalesce_spans(spans: &[ScatterSpan]) -> Vec<ScatterSpan> {
    let mut out: Vec<ScatterSpan> = Vec::with_capacity(spans.len());
    for &s in spans {
        if s.len == 0 {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.src_key == s.src_key
            && last.dst_key == s.dst_key
            && last.len == last.padded
            && s.len == s.padded
            && last.src_offset.checked_add(u64::from(last.len)) == Some(s.src_offset)
            && last.dst_offset.checked_add(u64::from(last.len)) == Some(s.dst_offset)
            && let Some(merged_len) = last.len.checked_add(s.len)
        {
            last.len = merged_len;
            last.padded = merged_len;
            continue;
        }
        out.push(s);
    }
    out
}

/// Coalesces adjacent unpadded [`ScatterJob`]s sharing the exact same source and
/// destination COM pointers.
fn coalesce_jobs(jobs: &[ScatterJob]) -> Vec<ScatterJob> {
    let mut out: Vec<ScatterJob> = Vec::with_capacity(jobs.len());
    for j in jobs {
        if j.len == 0 {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.src.as_raw() == j.src.as_raw()
            && last.dst.as_raw() == j.dst.as_raw()
            && last.len == last.padded
            && j.len == j.padded
            && last.src_offset.checked_add(u64::from(last.len)) == Some(j.src_offset)
            && last.dst_offset.checked_add(u64::from(last.len)) == Some(j.dst_offset)
            && let Some(merged_len) = last.len.checked_add(j.len)
        {
            last.len = merged_len;
            last.padded = merged_len;
            continue;
        }
        out.push(j.clone());
    }
    out
}

/// Records all prelude scatter copies into `list` and emits one scoped
/// `COPY -> ALL_SHADING / (CONSTANT_BUFFER | SHADER_RESOURCE)` barrier per
/// unique destination slab.
///
/// # Safety
/// `list` is open; every `src`/`dst` resource in `jobs` is live for the
/// prelude's execution and `jobs` ranges lie within their respective buffers.
pub(crate) unsafe fn record(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    jobs: &[ScatterJob],
    is_compute: bool,
) {
    if jobs.is_empty() {
        return;
    }
    let merged = coalesce_jobs(jobs);
    let mut unique_dsts: Vec<&ID3D12Resource> = Vec::new();
    for j in &merged {
        // SAFETY: caller guarantees open list and valid `Shadow::buffer` / pool ranges.
        unsafe {
            list.CopyBufferRegion(&j.dst, j.dst_offset, &j.src, j.src_offset, u64::from(j.len));
        }
        if j.padded > j.len {
            let tail = u64::from(j.padded - j.len);
            // SAFETY: tail `[dst_offset + len .. dst_offset + padded)` lies inside the allocated slab slot.
            unsafe {
                super::card_const::zero_tail(device, list, &j.dst, j.dst_offset + u64::from(j.len), tail);
            }
        }
        let raw = j.dst.as_raw();
        if !unique_dsts.iter().any(|d| d.as_raw() == raw) {
            unique_dsts.push(&j.dst);
        }
    }
    let list7: Option<ID3D12GraphicsCommandList7> = list.cast().ok();
    for dst in unique_dsts {
        crate::barriers::buffer_barrier(
            list,
            list7.as_ref(),
            dst,
            crate::barriers::SYNC_COPY,
            crate::barriers::SYNC_ALL_SHADING,
            crate::barriers::ACCESS_COPY_DEST,
            crate::barriers::ACCESS_CONSTANT_BUFFER | crate::barriers::ACCESS_SHADER_RESOURCE,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
            is_compute,
        );
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/fedscatter.rs"]
mod tests;
