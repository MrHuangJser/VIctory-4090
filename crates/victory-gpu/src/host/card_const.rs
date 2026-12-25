//! Per-list device-local constant/SRV staging pool (`CardConstPool`) for
//! promoted static table CBVs and SRVs whose console range is non-256B-aligned
//! or shorter than D3D12's 256B constant-buffer tail requirement.
//!
//! Backed strictly by host D3D12 `DEFAULT` buffers and `Shadow::buffer` copies
//! (zero `heapfeed`):
//! - In-list / cross-list GPU-written ranges copy directly inside the command
//!   list via `CopyBufferRegion` bracketed by scoped `D3D12_BUFFER_BARRIER`
//!   (`7e11294` / `17b0a51`).
//! - CPU-written / cross-frame ranges enqueue a [`super::fedscatter::ScatterJob`]
//!   after `shadow.refresh(...)` so the list's prelude copies from
//!   `Shadow::buffer` into the pool before the list executes.
//! - Any overlapping GPU write invalidates cached `(src_gpu, len)` entries via
//!   [`CardConstCache::invalidate_range`] (`v0.7.3`).

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

/// Initial slab capacity (256 KiB): holds 1,024 256B-aligned constant slots.
const INITIAL_SLAB_BYTES: u64 = 256 << 10;
/// Maximum automatic doubling slab size (4 MiB) unless a single ask is larger.
const MAX_SLAB_BYTES: u64 = 4 << 20;
/// Shared read-only zero buffer size for deterministic SRV tail zero-padding.
const ZERO_BUFFER_BYTES: u64 = 64 << 10;
/// Maximum cached entries per list before FIFO trimming keeps lookup O(1)-tiny.
const MAX_CACHE_ENTRIES: usize = 256;

/// One cached copy from a title/host range into a 256B-aligned pool slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardConstEntry {
    pub(crate) src_gpu: u64,
    pub(crate) src_len: u64,
    pub(crate) padded_len: u32,
    pub(crate) for_srv: bool,
    pub(crate) dst_gpu: u64,
}

/// Pure, GPU-free lookup and overlapping-write invalidation cache (`v0.7.3`).
#[derive(Default, Debug)]
pub(crate) struct CardConstCache {
    entries: Vec<CardConstEntry>,
}

impl CardConstCache {
    /// Looks up a previously staged 256B-aligned GPU VA for `(src_gpu, len, for_srv)`.
    pub(crate) fn lookup(&self, src_gpu: u64, len: u32, for_srv: bool) -> Option<u64> {
        let len_u64 = u64::from(len);
        self.entries
            .iter()
            .rev()
            .find(|e| e.src_gpu == src_gpu && e.src_len == len_u64 && e.for_srv == for_srv)
            .map(|e| e.dst_gpu)
    }

    /// Records a newly staged copy for `(src_gpu, len, padded_len, for_srv) -> dst_gpu`.
    pub(crate) fn insert(
        &mut self,
        src_gpu: u64,
        len: u32,
        padded_len: u32,
        for_srv: bool,
        dst_gpu: u64,
    ) {
        if self.entries.len() >= MAX_CACHE_ENTRIES {
            let drop_n = MAX_CACHE_ENTRIES / 4;
            self.entries.drain(..drop_n);
        }
        self.entries.push(CardConstEntry {
            src_gpu,
            src_len: u64::from(len),
            padded_len,
            for_srv,
            dst_gpu,
        });
    }

    /// Invalidates every cached entry whose source range `[src_gpu, src_gpu + src_len)`
    /// overlaps `[gpu, gpu + len)` (`v0.7.3` overlapping-write invalidation).
    pub(crate) fn invalidate_range(&mut self, gpu: u64, len: u64) -> usize {
        if len == 0 || self.entries.is_empty() {
            return 0;
        }
        let write_end = gpu.saturating_add(len);
        let before = self.entries.len();
        self.entries.retain(|e| {
            let entry_end = e.src_gpu.saturating_add(e.src_len.max(1));
            !(e.src_gpu < write_end && gpu < entry_end)
        });
        before - self.entries.len()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

struct Slab {
    buffer: ID3D12Resource,
    gpu: u64,
    size: u64,
    used: u64,
}

// SAFETY: D3D12 `ID3D12Resource` COM pointers are free-threaded.
unsafe impl Send for Slab {}

/// Per-`HostList` device-local bump allocator + overlapping-write invalidation cache.
#[derive(Default)]
pub(crate) struct CardConstPool {
    slabs: Vec<Slab>,
    cache: CardConstCache,
}

impl CardConstPool {
    /// Looks up a cached staged GPU VA.
    pub(crate) fn lookup(&self, src_gpu: u64, len: u32, for_srv: bool) -> Option<u64> {
        self.cache.lookup(src_gpu, len, for_srv)
    }

    /// Inserts a staged GPU VA into the cache.
    pub(crate) fn insert(
        &mut self,
        src_gpu: u64,
        len: u32,
        padded_len: u32,
        for_srv: bool,
        dst_gpu: u64,
    ) {
        self.cache.insert(src_gpu, len, padded_len, for_srv, dst_gpu);
    }

    /// Invalidates all cached entries overlapping `[gpu, gpu + len)`.
    pub(crate) fn invalidate_range(&mut self, gpu: u64, len: u64) {
        let _ = self.cache.invalidate_range(gpu, len);
    }

    /// Allocates a 256B-aligned region of `padded` bytes from the pool,
    /// returning `(buffer, offset, dst_gpu)`.
    pub(crate) fn alloc(
        &mut self,
        device: &ID3D12Device,
        padded: u32,
    ) -> Option<(ID3D12Resource, u64, u64)> {
        let need = u64::from(padded.max(256)).next_multiple_of(256);
        for slab in &mut self.slabs {
            let offset = slab.used.next_multiple_of(256);
            if offset.checked_add(need).is_some_and(|end| end <= slab.size) {
                slab.used = offset + need;
                return Some((slab.buffer.clone(), offset, slab.gpu + offset));
            }
        }
        let next_cap = self
            .slabs
            .last()
            .map_or(INITIAL_SLAB_BYTES, |s| (s.size * 2).min(MAX_SLAB_BYTES))
            .max(need.next_multiple_of(64 << 10));
        let buffer = create_default_buffer(device, next_cap)?;
        // SAFETY: live committed D3D12 buffer resource.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        if gpu == 0 {
            return None;
        }
        let out = (buffer.clone(), 0u64, gpu);
        self.slabs.push(Slab {
            buffer,
            gpu,
            size: next_cap,
            used: need,
        });
        Some(out)
    }

    /// Resets per-recording offsets and cache on `HostList::reset`. Keeps at
    /// most one slab warm to avoid per-frame allocations while releasing any
    /// burst overflow slabs.
    pub(crate) fn reset(&mut self) {
        self.cache.clear();
        if self.slabs.len() > 1 {
            // Keep the largest slab (usually the last one) and drop smaller ones.
            if let Some(best) = self
                .slabs
                .iter()
                .enumerate()
                .max_by_key(|(_, s)| s.size)
                .map(|(i, _)| i)
            {
                let kept = self.slabs.swap_remove(best);
                self.slabs.clear();
                self.slabs.push(kept);
            }
        }
        for slab in &mut self.slabs {
            slab.used = 0;
        }
    }
}

fn create_default_buffer(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
    let props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain committed `DEFAULT` buffer creation in `COMMON` state.
    unsafe {
        device
            .CreateCommittedResource(
                &props,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut res,
            )
            .ok()?;
    }
    res
}

struct ZeroBuf {
    device_raw: usize,
    buffer: ID3D12Resource,
}

// SAFETY: D3D12 `ID3D12Resource` COM pointers are free-threaded.
unsafe impl Send for ZeroBuf {}

/// Returns a per-device read-only zeroed `DEFAULT` buffer (`64 KiB`) used to
/// zero-fill SRV/CBV tail padding beyond `len` without CPU involvement.
pub(crate) fn zero_buffer(device: &ID3D12Device) -> Option<ID3D12Resource> {
    static ZERO: OnceLock<Mutex<Option<ZeroBuf>>> = OnceLock::new();
    let dev_raw = device.as_raw() as usize;
    let mut guard = ZERO
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(z) = guard.as_ref()
        && z.device_raw == dev_raw
    {
        return Some(z.buffer.clone());
    }
    let buffer = create_default_buffer(device, ZERO_BUFFER_BYTES)?;
    *guard = Some(ZeroBuf {
        device_raw: dev_raw,
        buffer: buffer.clone(),
    });
    Some(buffer)
}

/// Copies `tail_bytes` of zeroes into `(dst, dst_offset)` using [`zero_buffer`].
///
/// # Safety
/// `list` is open, `dst` is live and valid in `COPY_DEST` (or `COMMON` promoting
/// to `COPY_DEST`), and `dst_offset + tail_bytes` is within `dst`.
pub(crate) unsafe fn zero_tail(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    dst: &ID3D12Resource,
    mut dst_offset: u64,
    mut tail_bytes: u64,
) {
    if tail_bytes == 0 {
        return;
    }
    let Some(zbuf) = zero_buffer(device) else {
        return;
    };
    while tail_bytes > 0 {
        let chunk = tail_bytes.min(ZERO_BUFFER_BYTES);
        // SAFETY: caller guarantees open list and valid ranges; `zbuf` is static
        // and stays live in `COMMON` (promotes to `COPY_SOURCE`).
        unsafe {
            list.CopyBufferRegion(dst, dst_offset, &zbuf, 0, chunk);
        }
        dst_offset += chunk;
        tail_bytes -= chunk;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/host/card_const.rs"]
mod tests;
