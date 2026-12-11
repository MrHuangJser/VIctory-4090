//! Unified D3D12 memory accounting by pool and placement (`Card` vs `Pc`).
//!
//! Every committed resource ([`committed`]) and standalone heap ([`heap`]) gets
//! a lightweight COM [`Tag`] attached via `ID3D12Object::SetPrivateDataInterface`.
//! When D3D12 destroys the underlying object (after GPU retirement completes),
//! COM releases the [`Tag`] and its `Release` decrements the pool's atomic byte
//! counter automatically — no release path needs to know about the account.
//!
//! Adapted from community `larp` (`hostmem.rs`) to `victory-gpu`:
//! - tracks all 12 named pools (`Streamed`, `Textures`, `Copies`, `FedHeap`,
//!   `Geometry`, `RayTracing`, `Bind`, `FrameGen`, `Sharpen`, `Upload`,
//!   `ReadBack`, `Diagnostics`) across `Place::Card` (VRAM) and `Place::Pc`
//!   (Shared / system RAM),
//! - subtracts `crate::pool::texture_room()` as free space inside streamed
//!   texture heaps,
//! - emits a 30-second (and immediate over-budget) summary line via [`second`],
//!   exposing the exact `untracked` gap (`DXGI usage - tracked card pools`).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Purpose of a host D3D12 allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Pool {
    /// Placed / streamed title textures (`pool.rs` texture blocks, `tiles.rs`,
    /// committed streamed textures).
    Streamed = 0,
    /// Title texture objects (render targets, depth buffers, depth twins,
    /// non-streamed committed textures).
    Textures,
    /// Host shadow copies of title memory (`shadow.rs`, `LOCAL_UAVS`, `SHARED`,
    /// `BAR_HEAPS`, mapped card buffers).
    Copies,
    /// Dedicated GPU-fed heap copies.
    #[allow(dead_code)]
    FedHeap,
    /// Streamed geometry piece buffers.
    #[allow(dead_code)]
    Geometry,
    /// Hardware ray tracing (`hwrt.rs`: BLAS/TLAS arenas, compaction, scratch).
    RayTracing,
    /// Binding / descriptor / indirect scratch tables.
    #[allow(dead_code)]
    Bind,
    /// Upscaler / frame generation textures (`streamline.rs`, FSR 3).
    FrameGen,
    /// Post-upscale sharpening / compose targets.
    #[allow(dead_code)]
    Sharpen,
    /// CPU-to-GPU upload and staging buffers/heaps.
    Upload,
    /// GPU-to-CPU readback buffers (`host.rs`, `hwrt.rs`).
    ReadBack,
    /// Diagnostics, timestamps, and capture buffers.
    #[allow(dead_code)]
    Diagnostics,
}

/// Every pool in [`Pool`] order.
pub(crate) const POOLS: [Pool; 12] = [
    Pool::Streamed,
    Pool::Textures,
    Pool::Copies,
    Pool::FedHeap,
    Pool::Geometry,
    Pool::RayTracing,
    Pool::Bind,
    Pool::FrameGen,
    Pool::Sharpen,
    Pool::Upload,
    Pool::ReadBack,
    Pool::Diagnostics,
];
const N: usize = POOLS.len();

impl Pool {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Pool::Streamed => "streamed textures",
            Pool::Textures => "texture objects",
            Pool::Copies => "title memory copies",
            Pool::FedHeap => "fed graphics heap",
            Pool::Geometry => "geometry pieces",
            Pool::RayTracing => "ray tracing",
            Pool::Bind => "bind scratch",
            Pool::FrameGen => "frame generation",
            Pool::Sharpen => "sharpening",
            Pool::Upload => "upload/staging",
            Pool::ReadBack => "readbacks",
            Pool::Diagnostics => "diagnostics",
        }
    }
}

/// Memory placement segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Place {
    /// Device-local VRAM (`DEFAULT`, `GPU_UPLOAD`, or `CUSTOM` L1).
    Card = 0,
    /// System / shared RAM (`UPLOAD`, `READBACK`, or `CUSTOM` L0).
    Pc = 1,
}

/// Classifies a D3D12 heap's properties as [`Place::Card`] or [`Place::Pc`].
pub(crate) fn place_of(heap: &D3D12_HEAP_PROPERTIES) -> Place {
    match heap.Type {
        D3D12_HEAP_TYPE_DEFAULT | D3D12_HEAP_TYPE_GPU_UPLOAD => Place::Card,
        D3D12_HEAP_TYPE_CUSTOM if heap.MemoryPoolPreference == D3D12_MEMORY_POOL_L1 => Place::Card,
        _ => Place::Pc,
    }
}

/// Live bytes by `(Pool, Place)`.
static BYTES: [[AtomicU64; 2]; N] = [const { [const { AtomicU64::new(0) }; 2] }; N];
/// Objects whose `SetPrivateDataInterface` call failed (warned once).
static UNTAGGED: AtomicU64 = AtomicU64::new(0);

fn add(pool: Pool, place: Place, bytes: u64) {
    BYTES[pool as usize][place as usize].fetch_add(bytes, Ordering::Relaxed);
}

fn sub(pool: usize, place: usize, bytes: u64) {
    BYTES[pool][place].fetch_sub(bytes, Ordering::Relaxed);
}

/// Counts committed `resource` (created with `heap` properties) into `pool`
/// until D3D12 destroys it. Buffers are rounded up to 64 KiB (D3D12's minimum
/// committed allocation granularity); textures query `GetResourceAllocationInfo`.
pub(crate) fn committed(pool: Pool, heap: &D3D12_HEAP_PROPERTIES, resource: &ID3D12Resource) {
    // SAFETY: `resource` is a live D3D12 resource.
    let desc = unsafe { resource.GetDesc() };
    let bytes = if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        desc.Width.max(1).next_multiple_of(64 << 10)
    } else {
        let Some(host) = crate::host::host_made() else { return };
        // SAFETY: `host.device` is a live D3D12 device and `desc` is valid.
        let mut info = unsafe { host.device.GetResourceAllocationInfo(0, &[desc]) };
        if info.SizeInBytes == u64::MAX && desc.Alignment != 0 {
            let mut aligned0 = desc;
            aligned0.Alignment = 0;
            // SAFETY: `host.device` is a live D3D12 device and `aligned0` is valid.
            info = unsafe { host.device.GetResourceAllocationInfo(0, &[aligned0]) };
        }
        if info.SizeInBytes == u64::MAX {
            static ALLOC_INFO_FAILED: AtomicU64 = AtomicU64::new(0);
            if ALLOC_INFO_FAILED.fetch_add(1, Ordering::Relaxed) == 0 {
                tracing::warn!(
                    ?pool,
                    dim = desc.Dimension.0,
                    w = desc.Width,
                    h = desc.Height,
                    depth = desc.DepthOrArraySize,
                    mips = desc.MipLevels,
                    fmt = desc.Format.0,
                    align = desc.Alignment,
                    flags = desc.Flags.0,
                    "hostmem: GetResourceAllocationInfo returned u64::MAX (skipping tag)"
                );
            }
            return;
        }
        info.SizeInBytes
    };
    let object: &ID3D12Object = resource.into();
    tag(object, pool, place_of(heap), bytes);
}

/// Counts committed `resource` with an explicit byte size (useful when `device`
/// is not yet stored in `HOST` or when the caller already queried the size).
pub(crate) fn committed_sized(pool: Pool, heap: &D3D12_HEAP_PROPERTIES, resource: &ID3D12Resource, bytes: u64) {
    if bytes == 0 {
        return;
    }
    let object: &ID3D12Object = resource.into();
    tag(object, pool, place_of(heap), bytes);
}

/// Counts standalone `heap` into `pool` until D3D12 destroys it. Resources
/// placed inside `heap` are not tagged again, preventing double counting.
pub(crate) fn heap(pool: Pool, heap: &ID3D12Heap) {
    // SAFETY: `heap` is a live D3D12 heap.
    let desc = unsafe { heap.GetDesc() };
    if desc.SizeInBytes == 0 {
        return;
    }
    let object: &ID3D12Object = heap.into();
    tag(object, pool, place_of(&desc.Properties), desc.SizeInBytes);
}

/// Attaches a COM [`Tag`] to `object` so `bytes` stays charged to `(pool, place)`
/// until D3D12 releases its final reference to `object`.
fn tag(object: &ID3D12Object, pool: Pool, place: Place, bytes: u64) {
    let raw = Box::into_raw(Box::new(Tag {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        pool,
        place,
        bytes,
    }));
    // SAFETY: `Tag` is `#[repr(C)]` with a valid `IUnknown` vtable pointer as
    // its first field and initial refcount 1; `IUnknown::from_raw` adopts that
    // single ownership reference.
    let unknown = unsafe { IUnknown::from_raw(raw.cast()) };
    // Increment before `SetPrivateDataInterface` so an immediate drop on error
    // always subtracts from a non-underflowing balance.
    add(pool, place, bytes);
    // SAFETY: `object` and `unknown` are valid COM pointers; D3D12 calls
    // `AddRef` on success and `Release` when `object` is destroyed.
    if let Err(e) = unsafe { object.SetPrivateDataInterface(&KEY, &unknown) }
        && UNTAGGED.fetch_add(1, Ordering::Relaxed) == 0
    {
        tracing::warn!(
            error = %e,
            pool = pool.name(),
            bytes,
            "hostmem: object rejected private-data tag (said once)"
        );
    }
}

/// Minimal `IUnknown` COM object attached as D3D12 private data.
#[repr(C)]
struct Tag {
    methods: &'static Methods,
    refs: AtomicU32,
    pool: Pool,
    place: Place,
    bytes: u64,
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods {
    query: Tag::query,
    add_ref: Tag::add_ref,
    release: Tag::release,
};

/// Private-data GUID identifying a `victory-gpu` [`Tag`].
const KEY: GUID = GUID::from_u128(0x6c4a_9f21_8d3e_47b5_a2c1_490e_73b8_f512);

impl Tag {
    unsafe extern "system" fn query(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: `this` is a live `Tag`; `out` is non-null and writable.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Tag::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` points to a live `Tag`.
        unsafe { &*this.cast::<Tag>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: `this` points to a live `Tag`.
        let left = unsafe { &*this.cast::<Tag>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: last COM reference; `this` was allocated via `Box::into_raw` in `tag`.
            let tag = unsafe { Box::from_raw(this.cast::<Tag>()) };
            sub(tag.pool as usize, tag.place as usize, tag.bytes);
        }
        left
    }
}

/// Snapshot of tracked D3D12 allocations across all pools.
pub(crate) struct Account {
    pub(crate) pools: [[u64; 2]; N],
    /// Free bytes currently sitting inside streamed texture pool blocks.
    pub(crate) streamed_free: u64,
}

impl Account {
    /// Total tracked bytes at `place` across all pools.
    pub(crate) fn total(&self, place: Place) -> u64 {
        self.pools.iter().map(|p| p[place as usize]).sum()
    }

    /// Non-zero pools at `place`, sorted largest-first.
    pub(crate) fn largest(&self, place: Place) -> Vec<(Pool, u64)> {
        let mut out: Vec<(Pool, u64)> = POOLS
            .iter()
            .map(|&p| (p, self.pools[p as usize][place as usize]))
            .filter(|&(_, b)| b > 0)
            .collect();
        out.sort_by_key(|&(_, b)| std::cmp::Reverse(b));
        out
    }
}

/// Lock-free snapshot of the current memory account.
pub(crate) fn now() -> Account {
    let mut pools = [[0u64; 2]; N];
    for (dst, src) in pools.iter_mut().zip(&BYTES) {
        *dst = [src[0].load(Ordering::Relaxed), src[1].load(Ordering::Relaxed)];
    }
    let streamed_free = crate::pool::texture_room();
    Account { pools, streamed_free }
}

const REPORT_EVERY: Duration = Duration::from_secs(30);
static START: OnceLock<Instant> = OnceLock::new();
static LAST_WRITTEN_MS: AtomicU64 = AtomicU64::new(0);
static WAS_OVER: AtomicBool = AtomicBool::new(false);

/// Periodic summary hook called from the 5-second telemetry loop in `host.rs`.
/// Emits a full pool breakdown every 30 s, and immediately whenever effective
/// VRAM usage first crosses DXGI's local budget.
pub(crate) fn second() {
    let start = *START.get_or_init(Instant::now);
    let now_ms = start.elapsed().as_millis() as u64;
    let groups = crate::host::host_made().and_then(|h| h.video_memory_groups());
    let over = groups.is_some_and(|[own, _]| own[1] > own[0]);
    let passed = over && !WAS_OVER.swap(over, Ordering::Relaxed);
    if !over {
        WAS_OVER.store(false, Ordering::Relaxed);
    }
    let last = LAST_WRITTEN_MS.load(Ordering::Relaxed);
    if !passed && last != 0 && now_ms < last.saturating_add(REPORT_EVERY.as_millis() as u64) {
        return;
    }
    LAST_WRITTEN_MS.store(now_ms.max(1), Ordering::Relaxed);
    log_line(groups, passed);
}

/// Current bytes parked in `host::uav_pool::UAV_SPARE` (`Wave 21 Track E`).
static UAV_SPARE_BYTES: AtomicU64 = AtomicU64::new(0);

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn set_uav_spare_bytes(bytes: u64) {
    UAV_SPARE_BYTES.store(bytes, Ordering::Relaxed);
}

fn log_line(groups: Option<[[u64; 4]; 2]>, passed: bool) {
    let mb = |b: u64| b >> 20;
    let a = now();
    let fmt_pools = |place: Place| {
        let items = a.largest(place);
        if items.is_empty() {
            return "none".to_owned();
        }
        items
            .iter()
            .map(|&(p, b)| format!("{} {} MB", p.name(), mb(b)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let card_tracked = a.total(Place::Card);
    let pc_tracked = a.total(Place::Pc);
    let system = groups.map_or_else(
        || "DXGI: unavailable".to_owned(),
        |[own, shared]| {
            let untracked_mb = (own[1] as i64 - card_tracked as i64) / (1 << 20);
            format!(
                "DXGI card {}/{} MB (untracked {} MB), shared {}/{} MB",
                mb(own[1]),
                mb(own[0]),
                untracked_mb,
                mb(shared[1]),
                mb(shared[0]),
            )
        },
    );
    let wc_note = match crate::wcdemand::figures() {
        Some(([live, peak, outside, failed], [c_f, c_ms, d_f, d_ms])) => format!(
            "; wc_demand {} MB (peak {} MB, outside {}p, fail {}, +{:.1}/f {:.2}ms, -{:.1}/f {:.2}ms)",
            mb(live),
            mb(peak),
            outside,
            failed,
            c_f,
            c_ms,
            d_f,
            d_ms,
        ),
        None => String::new(),
    };
    let [card_b, win_map, bar_heaps, win_card, arena_card] = crate::shadow::copies_card_breakdown();
    let local_uavs = crate::pool::local_uavs_bytes();
    let uav_spare = UAV_SPARE_BYTES.load(Ordering::Relaxed);
    tracing::info!(
        "hostmem{}: card {} MB (streamed free {} MB) [{}]; pc {} MB [{}]; {}{}; copies_split(card={} win_map={} bar_heaps={} win_card={} arena={} local_uav={} uav_spare={} MB)",
        if passed { " (OVER BUDGET)" } else { "" },
        mb(card_tracked),
        mb(a.streamed_free),
        fmt_pools(Place::Card),
        mb(pc_tracked),
        fmt_pools(Place::Pc),
        system,
        wc_note,
        mb(card_b),
        mb(win_map),
        mb(bar_heaps),
        mb(win_card),
        mb(arena_card),
        mb(local_uavs),
        mb(uav_spare),
    );
}

#[cfg(test)]
#[path = "../tests/unit/hostmem.rs"]
mod tests;
