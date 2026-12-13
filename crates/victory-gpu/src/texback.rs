//! Textures shaders write that the title's own code then reads on the CPU,
//! and the persistently mapped pool of `D3D12_HEAP_TYPE_READBACK` buffers
//! shared with `VICTORY_READ_BACK`.
//!
//! On the console the CPU and the GPU share memory, so what a compute pass
//! stores into a texture is in title memory for the CPU to read. Here it stays
//! in the texture's host copy. The title's ocean is one: its wave passes write
//! a 256x256 height map (R32_FLOAT) and a displacement map (R32G32_FLOAT), and
//! its CPU code samples both, which is what boats float on; it read memory
//! nothing had written (run rw1, `VICTORY_READ_WATCH=1`: about 30 places in
//! the title read those two kinds), and boats sank.
//!
//! For textures of the kinds in `VICTORY_TEXTURE_BACK` (comma-separated
//! `<width>x<height>f<format>`; unset or `1`: the four water formats found by
//! the upstream trace; `0`: none), a list in which shaders write one copies it
//! into a read-back buffer of ours when it closes, and once the list has run
//! the texels are tiled into the texture's title memory in the console's
//! layout, as the console's GPU would have left them.
//!
//! shortcut: by kind, not by texture: textures of those kinds the title never
//! reads are copied back too (about a megabyte per such list). The copy shows
//! what the list's last write left; a title read in between sees the frame
//! before, as it would before the console's GPU has run.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::object::This;

/// Minimum bucket capacity for pooled read-back buffers.
const POOL_MIN: u64 = 4096;
/// Idle byte cap for pooled read-back buffers (64 MiB).
const POOL_CAP: u64 = 64 << 20;
/// Idle byte cap on systems with limited host RAM (32 MiB).
const POOL_CAP_LIMITED: u64 = 32 << 20;
/// Maximum retained capacity of a thread's tiling scratch buffer (4 MiB).
const TILED_CAP_MOST: usize = 4 << 20;

#[cfg(test)]
static TEST_POOL_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether read-back buffers are pooled and kept persistently mapped
/// (`VICTORY_READBACK_POOL`, on by default; `0` disables pooling for A/B
/// benchmarking).
pub(crate) fn readback_pool() -> bool {
    #[cfg(test)]
    match TEST_POOL_OVERRIDE.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_READBACK_POOL").is_none_or(|v| v != "0"))
}

struct RawReadBack {
    buffer: ID3D12Resource,
    data: *mut u8,
    capacity: u64,
}

// SAFETY: `ID3D12Resource` is free-threaded COM, and `data` is the persistent
// CPU mapping of its `D3D12_HEAP_TYPE_READBACK` memory (`WRITE_BACK` coherent
// on x86-64). Only one `ReadBack` owns a `RawReadBack` at a time, and CPU reads
// happen after the GPU submission writing into it has signalled its fence.
unsafe impl Send for RawReadBack {}
// SAFETY: Shared references to `ReadBack` expose read-only access after fence
// completion and the free-threaded `ID3D12Resource`.
unsafe impl Sync for RawReadBack {}

impl Drop for RawReadBack {
    fn drop(&mut self) {
        // SAFETY: mapped once when created in `take_read_back`, never unmapped while pooled.
        unsafe { self.buffer.Unmap(0, None) };
    }
}

/// Idle persistently mapped read-back buffers, bucketed by power-of-two
/// capacity and ordered oldest-first so watermark trims evict untouched buffers.
struct ReadBackPool {
    kept: Vec<RawReadBack>,
    bytes: u64,
    low: u64,
}

impl ReadBackPool {
    const fn new() -> Self {
        Self { kept: Vec::new(), bytes: 0, low: 0 }
    }

    fn take(&mut self, capacity: u64) -> Option<RawReadBack> {
        let at = self.kept.iter().rposition(|b| b.capacity == capacity)?;
        self.bytes -= capacity;
        self.low = self.low.min(self.bytes);
        Some(self.kept.remove(at))
    }

    fn give(&mut self, raw: RawReadBack, most: u64) -> Option<RawReadBack> {
        if self.bytes.saturating_add(raw.capacity) > most {
            return Some(raw);
        }
        self.bytes += raw.capacity;
        self.kept.push(raw);
        None
    }

    fn trim_window(&mut self) -> Vec<RawReadBack> {
        let mut out = Vec::new();
        let mut left = self.low;
        while let Some(at) = self.kept.iter().position(|b| b.capacity <= left) {
            let raw = self.kept.remove(at);
            left -= raw.capacity;
            self.bytes -= raw.capacity;
            out.push(raw);
        }
        self.low = self.bytes;
        out
    }

    fn clear(&mut self) -> Vec<RawReadBack> {
        self.bytes = 0;
        self.low = 0;
        std::mem::take(&mut self.kept)
    }
}

static READBACK_POOL: Mutex<ReadBackPool> = Mutex::new(ReadBackPool::new());
static POOL_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_MADE: AtomicU64 = AtomicU64::new(0);

fn bucket_capacity(size: u64) -> Option<u64> {
    size.max(POOL_MIN).checked_next_power_of_two()
}

/// Idle byte cap when host RAM is pressured (keeps active ocean readbacks pooled).
const POOL_CAP_PRESSURED: u64 = 8 << 20;

fn pool_cap(pooled: bool, pressured: bool, limited_ram: bool) -> u64 {
    if !pooled {
        0
    } else if pressured {
        if crate::residency::critical_commit() {
            0
        } else {
            POOL_CAP_PRESSURED
        }
    } else if limited_ram {
        POOL_CAP_LIMITED
    } else {
        POOL_CAP
    }
}

/// A persistently mapped `D3D12_HEAP_TYPE_READBACK` buffer.
///
/// Recycled straight to [`READBACK_POOL`] in `HostList::reset()` once the
/// submission's fence has completed; if dropped directly (such as on an
/// aborted or unreset list), retired through `crate::host::retire` so an
/// in-flight GPU copy can never race with subsequent pool reuse or release.
pub(crate) struct ReadBack(Option<RawReadBack>);

struct RetiredReadBack(Option<RawReadBack>);

impl Drop for RetiredReadBack {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            give_read_back(raw);
        }
    }
}

impl ReadBack {
    pub(crate) fn resource(&self) -> &ID3D12Resource {
        &self.0.as_ref().expect("live ReadBack").buffer
    }

    pub(crate) fn data(&self) -> *const u8 {
        self.0.as_ref().expect("live ReadBack").data.cast_const()
    }

    pub(crate) fn capacity(&self) -> u64 {
        self.0.as_ref().expect("live ReadBack").capacity
    }

    /// Returns this buffer directly to the pool. Call ONLY after every GPU
    /// command list that recorded a copy into it has finished executing (or if
    /// no command list naming it was ever submitted).
    pub(crate) fn recycle(mut self) {
        if let Some(raw) = self.0.take() {
            give_read_back(raw);
        }
    }
}

impl Drop for ReadBack {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            crate::host::retire(RetiredReadBack(Some(raw)));
        }
    }
}

pub(crate) fn take_read_back(host: &crate::host::Host, size: u64) -> Option<ReadBack> {
    let pooled = readback_pool();
    let capacity = if pooled { bucket_capacity(size)? } else { size.max(1) };
    if pooled
        && !crate::residency::critical_commit()
        && let Some(raw) = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).take(capacity)
    {
        POOL_HITS.fetch_add(1, Ordering::Relaxed);
        return Some(ReadBack(Some(raw)));
    }
    let buffer = host.read_back_buffer(capacity)?;
    let mut data = std::ptr::null_mut();
    // SAFETY: a fresh `D3D12_HEAP_TYPE_READBACK` buffer of `capacity` bytes,
    // mapped once for its lifetime.
    if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_err() || data.is_null() {
        tracing::warn!(capacity, "a read-back buffer could not be mapped");
        return None;
    }
    POOL_MADE.fetch_add(1, Ordering::Relaxed);
    Some(ReadBack(Some(RawReadBack { buffer, data: data.cast(), capacity })))
}

fn give_read_back(raw: RawReadBack) {
    let prof = crate::watch::prof_refresh();
    let t0 = prof.then(std::time::Instant::now);
    let most = pool_cap(
        readback_pool(),
        crate::residency::pressured(),
        crate::residency::limited_host_ram(),
    );
    let mut freed = Vec::new();
    if let Some(rejected) = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).give(raw, most) {
        freed.push(rejected);
    }
    if crate::host::allocator_trim().is_some() {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000 && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            freed.extend(READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).trim_window());
        }
    }
    if prof && !freed.is_empty() {
        TEXBACK_PROF[11].fetch_add(freed.len() as u64, Ordering::Relaxed);
    }
    // Dropped outside the pool lock (`D3DKMTDestroyAllocation2`).
    drop(freed);
    if let Some(t) = t0 {
        TEXBACK_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

/// Frees idle read-back buffers only under critical commit or on `< 24 GiB`
/// hosts; on `>= 24 GiB` hosts the tiny (~1 MiB) hot pool stays warm so
/// steady-state sweeps do not force per-second `CreateCommittedResource` calls.
pub(crate) fn trim_read_backs() {
    if !crate::residency::critical_commit() && !crate::residency::small_host_ram() {
        return;
    }
    let freed = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(freed);
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_KINDS: std::cell::Cell<Option<&'static [(u64, u32, u32)]>> =
        const { std::cell::Cell::new(None) };
}

/// The kinds copied back: (width, height, format).
fn kinds() -> &'static [(u64, u32, u32)] {
    #[cfg(test)]
    if let Some(kinds) = TEST_KINDS.get() {
        return kinds;
    }
    static KINDS: OnceLock<Vec<(u64, u32, u32)>> = OnceLock::new();
    KINDS.get_or_init(|| {
        const DEFAULT: &str = "256x256f41,256x256f16,64x64f16,128x128f36";
        let list = match std::env::var("VICTORY_TEXTURE_BACK").as_deref() {
            Ok("1") | Err(_) => DEFAULT.to_owned(),
            Ok(spec) => spec.to_owned(),
        };
        let kinds: Vec<(u64, u32, u32)> = list
            .split(',')
            .filter_map(|k| {
                let (size, format) = k.trim().split_once('f')?;
                let (w, h) = size.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?, format.parse().ok()?))
            })
            .collect();
        if !kinds.is_empty() {
            tracing::info!(?kinds, "textures of these kinds that shaders write are copied back into title memory (VICTORY_TEXTURE_BACK)");
        }
        kinds
    })
}

/// Whether title texture `resource` is of a kind copied back on UAV writes.
pub(crate) fn wanted(resource: This) -> bool {
    let kinds = kinds();
    !kinds.is_empty()
        && crate::resource::texture_kind(resource).is_some_and(|k| kinds.contains(&k))
}

/// Whether title texture `resource` is a linear 2D render target copied back
/// into title memory after render-target draws or clears (disabled when
/// `VICTORY_TEXTURE_BACK=0`).
pub(crate) fn wanted_linear(resource: This) -> bool {
    !kinds().is_empty() && crate::resource::is_linear_render_target(resource)
}

/// Lightweight `VICTORY_PROF_REFRESH=1` breakdown of [`land`] / [`give_read_back`]:
/// 0: p1_read_ns, 1: p2_tile_ns, 2: p3_lock_ns, 3: p3_write_ns, 4: p4_notify_ns,
/// 5: recycle_ns, 6: calls, 7: fully_covered, 8: whole_beside, 9: chunk_beside,
/// 10: direct_chunks, 11: recycle_freed.
static TEXBACK_PROF: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

pub(crate) fn prof_take() -> [u64; 12] {
    std::array::from_fn(|i| TEXBACK_PROF[i].swap(0, Ordering::Relaxed))
}

/// An outstanding write to a specific allocation. Mapping and resource
/// changes invalidate only the writes that could touch the replaced memory.
///
/// `landing` serializes an in-flight [`land`] copy against [`released`] and
/// [`replaced`] on this exact texture without ever holding the global
/// [`TICKETS`] registry lock across I/O or `xmem::PHYSICAL`.
struct Ticket {
    owner: usize,
    at: usize,
    end: usize,
    valid: AtomicBool,
    landing: std::sync::Mutex<()>,
}

/// Inline metadata alongside `Weak<Ticket>` so [`invalidate`] scans under a
/// shared read lock with zero `Weak::upgrade` atomic traffic and never acquires
/// `TICKETS.write()` on the 99.999% of `xmem` remaps that do not overlap any
/// live read-back target.
struct TicketEntry {
    owner: usize,
    at: usize,
    end: usize,
    weak: Weak<Ticket>,
}

static TICKETS: std::sync::RwLock<Vec<TicketEntry>> = std::sync::RwLock::new(Vec::new());
static TRACKING: AtomicBool = AtomicBool::new(false);

fn track(owner: usize, at: usize, end: usize) -> Arc<Ticket> {
    let ticket = Arc::new(Ticket {
        owner,
        at,
        end,
        valid: AtomicBool::new(true),
        landing: std::sync::Mutex::new(()),
    });
    let mut tickets = TICKETS.write().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|e| e.weak.strong_count() != 0);
    tickets.push(TicketEntry { owner, at, end, weak: Arc::downgrade(&ticket) });
    TRACKING.store(true, Ordering::Relaxed);
    ticket
}

/// Invalidates matching live read-back tickets while keeping [`TICKETS`] a
/// strict leaf lock (out-degree 0: never upgraded to write, never held across
/// `ticket.landing` or `xmem::PHYSICAL`, breaking both the 2-thread AB-BA and
/// 3-thread `RwLock` writer-waiting cycles with `xmem::PHYSICAL`).
///
/// When `wait_landing` is true ([`released`] / [`replaced`], neither of which
/// holds `xmem::PHYSICAL` or `RANGES.write`), waits for any in-flight [`land`]
/// on the matched tickets AFTER dropping `TICKETS.read()`. When `wait_landing`
/// is false ([`remapped`], called under `RANGES.write` + `xmem::PHYSICAL`),
/// `RANGES.write` already excludes overlapping [`land`] calls so no per-ticket
/// wait is needed.
fn invalidate(matches: impl Fn(usize, usize, usize) -> bool, wait_landing: bool) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    let mut to_wait: Vec<Arc<Ticket>> = Vec::new();
    {
        let tickets = TICKETS.read().unwrap_or_else(|e| e.into_inner());
        for e in tickets.iter() {
            if matches(e.owner, e.at, e.end)
                && let Some(ticket) = e.weak.upgrade()
            {
                ticket.valid.store(false, Ordering::Release);
                if wait_landing {
                    to_wait.push(ticket);
                }
            }
        }
    }
    for ticket in to_wait {
        drop(ticket.landing.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

pub(crate) fn released(owner: usize) {
    invalidate(|t_owner, _, _| t_owner == owner, true);
}

pub(crate) fn replaced(at: usize) {
    invalidate(|_, t_at, _| t_at == at, true);
}

pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    invalidate(|_, t_at, t_end| at < t_end && t_at < end, false);
}

pub(crate) struct Target {
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Target {
    pub(crate) fn new(resource: This) -> Option<Self> {
        // Keep the host copy independently of the title's resource lifetime.
        let copy = crate::resource::host_copy(resource)?;
        let (layout, at, size) = crate::resource::title_texture(resource)?;
        let end = at.checked_add(size).filter(|&end| at != 0 && end > at)?;
        // Scope the mapping read lock to this texture's exact `[at, at + size)`
        // range rather than `rangelock::ALL`: unrelated world-streaming remaps
        // otherwise stalled ocean compute dispatches (`c=347`) for 10–30 ms per
        // UAV texture (`60–156 ms` per command list).
        let _mapping = crate::watch::title_memory_reading_of(at, size);
        let ticket = track(resource as usize, at, end);
        Some(Self { copy, layout, ticket })
    }

    pub(crate) fn owner(&self) -> usize { self.ticket.owner }

    /// Whether the ticket is still valid: the texture's memory has not been
    /// reused or remapped since it was registered. A stale target is
    /// re-registered so the read-back tracks the memory the texture is in
    /// now, not where it was when it was last written.
    pub(crate) fn fresh(&self) -> bool { self.ticket.valid.load(Ordering::Acquire) }
}

type FootprintKey = (u64, u32, u16, u16, i32);

struct Footprints {
    subresources: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
    mips: u32,
    total: u64,
}

fn footprints_cache() -> &'static RwLock<HashMap<FootprintKey, Arc<Footprints>>> {
    static CACHE: OnceLock<RwLock<HashMap<FootprintKey, Arc<Footprints>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn footprints_of(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Option<Arc<Footprints>> {
    let key: FootprintKey = (desc.Width, desc.Height, desc.DepthOrArraySize, desc.MipLevels, desc.Format.0);
    if let Some(found) = footprints_cache().read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(found.clone());
    }
    let mips = u32::from(desc.MipLevels.max(1));
    let count = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips
    } else {
        mips * u32::from(desc.DepthOrArraySize.max(1))
    };
    let n = count as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: out arrays of `n` entries.
    unsafe {
        device.GetCopyableFootprints(
            desc,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    // The last footprint's advertised extent can omit row-end padding.
    // The tiler reads a pitched slice, so the mapped buffer must include it.
    let mut subresources = Vec::with_capacity(n);
    for (footprint, row_count) in footprints.into_iter().zip(rows) {
        let format = footprint.Footprint;
        let pitched = u64::from(format.RowPitch)
            .checked_mul(u64::from(row_count))?
            .checked_mul(u64::from(format.Depth))?;
        total = total.max(footprint.Offset.checked_add(pitched)?);
        subresources.push((footprint, row_count));
    }
    let built = Arc::new(Footprints { subresources, mips, total });
    let mut cache = footprints_cache().write().unwrap_or_else(|e| e.into_inner());
    Some(cache.entry(key).or_insert_with(|| built).clone())
}

/// Whether `layout` with `mips` / `subresources` tiles every single byte of
/// `[0, size)` with zero uncovered subresources, mip-tail gaps, or alignment
/// padding slack — letting [`land`] skip the 512 KiB title-RAM pre-read.
fn fully_covered(layout: &victory_formats::texture::Layout, mips: u32, subresources: usize, size: usize) -> bool {
    let d = &layout.desc;
    if d.dimension == victory_formats::texture::Dimension::Tex3d
        || !layout.addressable()
        || size == 0
        || layout.size != size as u64
        || mips != layout.mips.len() as u32
        || subresources != layout.mips.len().saturating_mul(layout.slices as usize)
    {
        return false;
    }
    let elem = u64::from(d.element_bytes);
    let mut covered = 0u64;
    for m in &layout.mips {
        if m.pitch != m.width || m.rows != m.height || m.tail.is_some() {
            return false;
        }
        let Some(sub) = u64::from(m.width)
            .checked_mul(u64::from(m.height))
            .and_then(|v| v.checked_mul(u64::from(m.depth)))
            .and_then(|v| v.checked_mul(elem))
        else {
            return false;
        };
        covered = covered.saturating_add(sub);
    }
    covered.checked_mul(u64::from(layout.slices)) == Some(size as u64)
}

/// The readback resources and the allocation the pixels belong to.
pub(crate) struct Back {
    buffer: ReadBack,
    footprints: Arc<Footprints>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
    fully_covered: bool,
}

impl Back {
    pub(crate) fn range(&self) -> (usize, usize) {
        (self.ticket.at, self.ticket.end)
    }

    pub(crate) fn recycle(self) {
        self.buffer.recycle();
    }

    #[cfg(test)]
    pub(crate) fn test_range(at: usize, end: usize) -> Self {
        use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
        let tex = Texture::new(&TextureDesc {
            dimension: Dimension::Tex2d,
            width: 1,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 41,
            samples: 1,
            swizzle: Swizzle::LINEAR,
        })
        .expect("1x1 test layout");
        Self {
            buffer: ReadBack(None),
            footprints: Arc::new(Footprints { subresources: Vec::new(), mips: 1, total: 0 }),
            layout: tex.planes.into_iter().next().expect("single plane").layout,
            ticket: track(0, at, end),
            fully_covered: false,
        }
    }
}

fn record_texture(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
) -> Option<Back> {
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { texture.GetDesc() };
    let footprints = footprints_of(&host.device, &desc)?;
    let buffer = host.read_back(footprints.total)?;
    let raw_dst = buffer.resource();
    for (i, (footprint, _)) in footprints.subresources.iter().enumerate() {
        let mut fp = *footprint;
        // D3D12 forbids TYPELESS formats in a placed-footprint destination.
        fp.Footprint.Format = match fp.Footprint.Format.0 {
            53 => windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(57), // R16_TYPELESS -> R16_UINT
            39 => windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(42), // R32_TYPELESS -> R32_UINT
            60 => windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(62), // R8_TYPELESS -> R8_UINT
            _ => fp.Footprint.Format,
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(raw_dst) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        // SAFETY: an open list; the texture is in the copy-source state.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    let size = ticket.end.saturating_sub(ticket.at);
    let covered = fully_covered(&layout, footprints.mips, footprints.subresources.len(), size);
    Some(Back { buffer, footprints, layout, ticket, fully_covered: covered })
}

/// Records a host copy from a texture already in COPY_SOURCE.
pub(crate) fn record(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    if !target.ticket.valid.load(Ordering::Acquire) {
        return None;
    }
    let host = crate::host::host()?;
    record_texture(host, list, &target.copy.texture, target.layout, target.ticket)
}

std::thread_local! {
    static TILED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_tiled_scratch<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    TILED.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            if scratch.len() < size {
                scratch.resize(size, 0);
            }
            let out = f(&mut scratch[..size]);
            if scratch.capacity() > TILED_CAP_MOST {
                *scratch = Vec::new();
            }
            out
        } else {
            let mut fallback = vec![0u8; size];
            f(&mut fallback)
        }
    })
}

/// Returns the half-open 4 KiB page range `[first, last)` covering `[at, at + size)`.
#[inline]
fn page_range(at: usize, size: usize) -> (usize, usize) {
    const PAGE: usize = 4096;
    if size == 0 {
        return (0, 0);
    }
    let first = at / PAGE;
    let last = at.saturating_add(size).div_ceil(PAGE);
    (first, last)
}

/// Notifies `watch::landed_beside` of a direct `inplace::beside` write covering
/// `[at, at + size)`, using a stack buffer for textures up to 512 KiB (covering
/// standard ocean texture readbacks without heap allocation).
fn notify_landed_beside(at: usize, size: usize) {
    let (first, last) = page_range(at, size);
    let count = last.saturating_sub(first);
    if count == 0 {
        return;
    }
    let spans = [(at, size)];
    if count <= 128 {
        let mut stack = [0usize; 128];
        for (i, slot) in stack[..count].iter_mut().enumerate() {
            *slot = first + i;
        }
        let _ = crate::watch::landed_beside(&stack[..count], &spans);
    } else {
        let pages: Vec<usize> = (first..last).collect();
        let _ = crate::watch::landed_beside(&pages, &spans);
    }
}

/// Coalesces an adjacent `(at, len)` span into `spans`.
#[inline]
fn push_coalesced_span(spans: &mut Vec<(usize, usize)>, at: usize, len: usize) {
    if len == 0 {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.0.saturating_add(last.1) == at
    {
        last.1 += len;
        return;
    }
    spans.push((at, len));
}

/// Reads `[at, at + dst.len())` into `dst` preferring direct whole-section
/// `inplace::beside` copies (falling back per 64 KiB block when a texture spans
/// non-contiguous physical pages, and finally to `host::read_into`).
/// Caller must hold `watch::title_memory_reading_of(at, dst.len())`.
fn read_via_beside_or_mapped(at: usize, dst: &mut [u8]) -> bool {
    const K64: usize = 64 << 10;
    let size = dst.len();
    if size == 0 {
        return true;
    }
    if let Some(beside_addr) = crate::inplace::beside(at, size) {
        // SAFETY: `[beside_addr, beside_addr + size)` is a committed section view
        // valid while the caller holds `title_memory_reading_of(at, size)`.
        unsafe { std::ptr::copy_nonoverlapping(beside_addr as *const u8, dst.as_mut_ptr(), size) };
        return true;
    }
    let mut off = 0usize;
    while off < size {
        let cur = at + off;
        let step = (K64 - (cur % K64)).min(size - off);
        if let Some(beside_addr) = crate::inplace::beside(cur, step) {
            // SAFETY: `[beside_addr, beside_addr + step)` is a committed section view
            // valid while the caller holds `title_memory_reading_of(at, size)`.
            unsafe {
                std::ptr::copy_nonoverlapping(beside_addr as *const u8, dst.as_mut_ptr().add(off), step);
            }
        } else if !crate::host::read_into(cur as *const u8, &mut dst[off..off + step]) {
            return false;
        }
        off += step;
    }
    true
}

/// Writes `src` into title memory `[at, at + src.len())` preferring direct
/// `inplace::beside` copies (both whole-range and per-64 KiB physical block so
/// fragmented 256/512 KiB ocean textures never fall back to `VirtualProtect` +
/// `copy_mapped` + `descriptor::host::remapped`), recording written spans for
/// post-lock watch notification.
/// Caller must hold `watch::title_memory_reading_of(at, src.len())` and `back.ticket.landing`.
fn write_via_beside_or_mapped(at: usize, src: &[u8], prof: bool) -> (Vec<(usize, usize)>, Vec<(usize, usize)>) {
    const K64: usize = 64 << 10;
    let size = src.len();
    let mut beside_spans = Vec::new();
    let mut direct_spans = Vec::new();
    if size == 0 {
        return (beside_spans, direct_spans);
    }
    if let Some(beside_addr) = crate::inplace::beside(at, size) {
        // SAFETY: `[beside_addr, beside_addr + size)` is a committed writable
        // whole-section view valid while `_mapping` is held; `src` is disjoint.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), beside_addr as *mut u8, size) };
        beside_spans.push((at, size));
        if prof {
            TEXBACK_PROF[8].fetch_add(1, Ordering::Relaxed);
        }
        return (beside_spans, direct_spans);
    }
    let mut off = 0usize;
    let mut chunk_beside = 0u64;
    let mut chunk_direct = 0u64;
    while off < size {
        let cur = at + off;
        let step = (K64 - (cur % K64)).min(size - off);
        if let Some(beside_addr) = crate::inplace::beside(cur, step) {
            // SAFETY: `[beside_addr, beside_addr + step)` is a committed writable
            // whole-section view valid while `_mapping` is held; `src` is disjoint.
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(off), beside_addr as *mut u8, step);
            }
            push_coalesced_span(&mut beside_spans, cur, step);
            chunk_beside += 1;
        } else {
            crate::host::copy_mapped(cur as *mut u8, src.as_ptr().wrapping_add(off), step, true);
            push_coalesced_span(&mut direct_spans, cur, step);
            chunk_direct += 1;
        }
        off += step;
    }
    if prof {
        if chunk_beside > 0 {
            TEXBACK_PROF[9].fetch_add(chunk_beside, Ordering::Relaxed);
        }
        if chunk_direct > 0 {
            TEXBACK_PROF[10].fetch_add(chunk_direct, Ordering::Relaxed);
        }
    }
    (beside_spans, direct_spans)
}

/// Once the list has run, tile its texels back into the same title allocation.
pub(crate) fn land(back: &Back) {
    static COPIED: AtomicU64 = AtomicU64::new(0);
    static STALE: AtomicU64 = AtomicU64::new(0);
    let note_stale = || {
        let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
        if skipped.is_power_of_two() {
            tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
        }
    };
    if !back.ticket.valid.load(Ordering::Acquire) {
        note_stale();
        return;
    }
    let prof = crate::watch::prof_refresh();
    if prof {
        TEXBACK_PROF[6].fetch_add(1, Ordering::Relaxed);
        if back.fully_covered {
            TEXBACK_PROF[7].fetch_add(1, Ordering::Relaxed);
        }
    }
    let (at, end) = back.range();
    let size = end - at;
    let data = back.buffer.data();
    let capacity = back.buffer.capacity() as usize;
    let outcome = with_tiled_scratch(size, |tiled| -> Option<(Vec<(usize, usize)>, Vec<(usize, usize)>)> {
        // Phase 1: snapshot title bytes only when subresources do not bijectively
        // overwrite every byte of `[at, end)`. Full-coverage readbacks skip the
        // locks and title-RAM read entirely.
        if !back.fully_covered {
            let t1 = prof.then(std::time::Instant::now);
            let _mapping = crate::watch::title_memory_reading_of(at, size);
            let _landing = back.ticket.landing.lock().unwrap_or_else(|e| e.into_inner());
            if !back.ticket.valid.load(Ordering::Acquire) {
                note_stale();
                return None;
            }
            if !read_via_beside_or_mapped(at, tiled) {
                return None;
            }
            if let Some(t) = t1 {
                TEXBACK_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        // Phase 2: tile from the persistently-mapped readback buffer outside all locks.
        let t2 = prof.then(std::time::Instant::now);
        for (i, (footprint, rows)) in back.footprints.subresources.iter().enumerate() {
            let mips = back.footprints.mips;
            let (mip, slice) = (i as u32 % mips, i as u32 / mips);
            let f = footprint.Footprint;
            let pitch = f.RowPitch as usize;
            let len = pitch * (*rows as usize) * (f.Depth as usize);
            let offset = footprint.Offset as usize;
            if offset.saturating_add(len) > capacity {
                return None;
            }
            // SAFETY: persistently mapped `D3D12_HEAP_TYPE_READBACK` buffer of
            // `capacity` bytes, written by the GPU list whose fence has completed.
            let linear = unsafe { std::slice::from_raw_parts(data.add(offset), len) };
            if let Err(e) = back.layout.tile(tiled, mip, slice, linear, pitch, pitch * (*rows as usize)) {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| tracing::warn!(?e, mip, slice, "a texture copied back could not be tiled"));
                return None;
            }
        }
        if let Some(t) = t2 {
            TEXBACK_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        // Phase 3: re-verify ticket validity under both locks and prefer direct
        // `inplace::beside` copies (whole-range or per-64 KiB physical block so
        // non-contiguous physical pages never fall back to `VirtualProtect` +
        // `descriptor::host::remapped`).
        let t3_lock = prof.then(std::time::Instant::now);
        let _mapping = crate::watch::title_memory_reading_of(at, size);
        let _landing = back.ticket.landing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = t3_lock {
            TEXBACK_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if !back.ticket.valid.load(Ordering::Acquire) {
            note_stale();
            return None;
        }
        let t3_wr = prof.then(std::time::Instant::now);
        let res = write_via_beside_or_mapped(at, tiled, prof);
        if let Some(t) = t3_wr {
            TEXBACK_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        Some(res)
    });
    let Some((beside_spans, direct_spans)) = outcome else {
        return;
    };
    let t4 = prof.then(std::time::Instant::now);
    for (dst, len) in beside_spans {
        notify_landed_beside(dst, len);
    }
    for (dst, len) in direct_spans {
        crate::watch::landed_direct_range(dst, len);
    }
    if let Some(t) = t4 {
        TEXBACK_PROF[4].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if copied == 1 || copied.is_multiple_of(128) {
        tracing::info!(copied, bytes = size, "texture readback landed");
    }
}

/// Lands a batch of texture readbacks in chronological order before the title
/// is told of their completion: non-overlapping targets run in parallel on the
/// landing pool, and earlier full-texture readbacks superseded by a later valid
/// readback of the exact same texture allocation are skipped.
pub(crate) fn land_batch(backs: &[Back]) {
    if backs.is_empty() {
        return;
    }
    if backs.len() == 1 {
        land(&backs[0]);
        return;
    }
    let mut groups: Vec<(usize, usize, Vec<&Back>)> = Vec::with_capacity(backs.len());
    for back in backs {
        let (at, end) = back.range();
        let mut target: Option<usize> = None;
        let mut i = 0;
        while i < groups.len() {
            if groups[i].0 < end && at < groups[i].1 {
                if let Some(first) = target {
                    let (ga, ge, mut items) = groups.remove(i);
                    groups[first].0 = groups[first].0.min(ga);
                    groups[first].1 = groups[first].1.max(ge);
                    groups[first].2.append(&mut items);
                    continue;
                } else {
                    groups[i].0 = groups[i].0.min(at);
                    groups[i].1 = groups[i].1.max(end);
                    target = Some(i);
                }
            }
            i += 1;
        }
        match target {
            Some(idx) => groups[idx].2.push(back),
            None => groups.push((at, end, vec![back])),
        }
    }
    let work: Vec<Vec<&Back>> = groups
        .into_iter()
        .map(|(_, _, mut items)| {
            if items.len() > 1 {
                let mut seen: Vec<(usize, usize, usize)> = Vec::new();
                let mut keep = vec![true; items.len()];
                for (i, back) in items.iter().enumerate().rev() {
                    let key = (back.ticket.owner, back.ticket.at, back.ticket.end);
                    if seen.contains(&key) {
                        keep[i] = false;
                    } else if back.ticket.valid.load(Ordering::Acquire) {
                        seen.push(key);
                    }
                }
                let mut idx = 0;
                items.retain(|_| {
                    let k = keep[idx];
                    idx += 1;
                    k
                });
            }
            items
        })
        .filter(|items| !items.is_empty())
        .collect();
    if work.len() <= 1 || !crate::land::on() {
        for group in &work {
            for &back in group {
                land(back);
            }
        }
        return;
    }
    crate::land::each(work.len(), &|g| {
        for &back in &work[g] {
            land(back);
        }
    });
}


#[cfg(test)]
#[path = "../tests/unit/texback.rs"]
mod tests;
