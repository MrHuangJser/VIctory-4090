//! Host-memory admission for speculative texture work and reusable upload storage.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    // The free RAM the memory bench tells (`crate::host::FREE_RAM_SAID`).
    #[cfg(test)]
    if let Some(said) = crate::host::FREE_RAM_SAID
        .load(Ordering::Relaxed)
        .checked_sub(1)
    {
        status.ullAvailPhys = said;
    }
    ok.then_some(status)
}

/// What is left to commit, as the layer's decisions count it: what is left
/// under the system's commit limit now, plus what its pagefiles may still
/// grow by ([`commit_growth`]).
pub(crate) fn available_commit(status: &MEMORYSTATUSEX) -> u64 {
    status.ullAvailPageFile.saturating_add(commit_growth(status))
}

/// How much more the system's commit limit can grow: Windows grows a
/// system-managed pagefile (the default) when commit reaches the limit, up to
/// three times the RAM (at least 4 GB) and an eighth of its volume, and a
/// custom one up to its maximum. Counting only the limit of the moment, the
/// layer declared "host memory pressure" with 0.9 GB left to commit while 23
/// GB of RAM was free (RTX 5070 Ti PC, 61.6 GB RAM, a 7.9 GB system-managed
/// pagefile that Windows grew to 13 GB in the same run), and then held
/// texture uploads to 16 MB a frame (textures late) and swept
/// every 1.5 s (stutter). What a pagefile can still grow by is also held to
/// the free space of its volume, less 8 GB. Read from `HKLM\SYSTEM\
/// CurrentControlSet\Control\Session Manager\Memory Management\PagingFiles`;
/// the free space is looked at again every 5 s.
/// `VICTORY_COMMIT_GROWTH=0`: the limit of the moment alone, as before.
fn commit_growth(status: &MEMORYSTATUSEX) -> u64 {
    static OFF: OnceLock<bool> = OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("VICTORY_COMMIT_GROWTH").is_some_and(|v| v == "0")) {
        return 0;
    }
    static FILES: OnceLock<Vec<Pagefile>> = OnceLock::new();
    let files = FILES.get_or_init(|| {
        let files = pagefiles();
        let said: Vec<String> = files
            .iter()
            .map(|f| match f.max_mb {
                Some(mb) => format!("{} up to {mb} MB", f.root),
                None => format!("{} system-managed", f.root),
            })
            .collect();
        tracing::info!(
            pagefiles = ?said,
            commit_limit_mib = status.ullTotalPageFile >> 20,
            "pagefiles: commit can grow beyond the limit of the moment (VICTORY_COMMIT_GROWTH=0: not counted)"
        );
        files
    });
    if files.is_empty() {
        return 0;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static GROWTH: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Ordering::Relaxed);
    if now >= next && NEXT.compare_exchange(next, now.saturating_add(5000), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        // The pagefiles' size now: the commit limit less the RAM (near enough).
        let size_now = status.ullTotalPageFile.saturating_sub(status.ullTotalPhys);
        let mut most = 0u64;
        let mut room = 0u64;
        let mut roots: Vec<&str> = Vec::new();
        for file in files {
            let Some((total, free)) = volume_space(&file.root) else { continue };
            most += match file.max_mb {
                Some(mb) => mb * MIB,
                None => (3 * status.ullTotalPhys).max(4 * GIB).min(total / 8),
            };
            if !roots.contains(&file.root.as_str()) {
                roots.push(&file.root);
                room += free.saturating_sub(8 * GIB);
            }
        }
        GROWTH.store(most.saturating_sub(size_now).min(room), Ordering::Relaxed);
    }
    GROWTH.load(Ordering::Relaxed)
}

/// A pagefile of the system's: its volume (`C:\`) and its largest size in MB
/// (`None`: system-managed).
struct Pagefile {
    root: String,
    max_mb: Option<u64>,
}

/// The system's pagefiles, from the registry (empty if it cannot be read).
fn pagefiles() -> Vec<Pagefile> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management");
    let value = wide("PagingFiles");
    let mut bytes = 0u32;
    // SAFETY: a size query, then the read into a buffer of that size.
    let sized = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if sized != 0 || bytes == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: as above; the buffer holds `bytes` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if read != 0 {
        return Vec::new();
    }
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let len = (bytes as usize / 2).min(buffer.len());
    String::from_utf16_lossy(&buffer[..len]).split('\0').filter_map(|entry| parse_pagefile(entry, &system_drive)).collect()
}

/// One `PagingFiles` entry: `<path> [<initial MB> <max MB>]`. No sizes, or a
/// maximum of 0: system-managed; `?:\pagefile.sys`: managed automatically,
/// on the system drive.
fn parse_pagefile(entry: &str, system_drive: &str) -> Option<Pagefile> {
    let mut parts = entry.split_whitespace();
    let path = parts.next()?;
    let drive = path.get(..2).filter(|d| d.ends_with(':'))?;
    let drive = if drive.starts_with('?') { system_drive.get(..2)? } else { drive };
    let sizes: Vec<u64> = parts.filter_map(|p| p.parse().ok()).collect();
    let max_mb = match sizes.as_slice() {
        [_, max] if *max > 0 => Some(*max),
        _ => None,
    };
    Some(Pagefile { root: format!(r"{}\", drive.to_ascii_uppercase()), max_mb })
}

/// A volume's size and its free space, in bytes.
fn volume_space(root: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: a path and three out-values of ours.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) } != 0;
    ok.then_some((total, free))
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(available_commit(&status), Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

/// Whether the shared GPU memory budget is under 10 GiB (7.2 GB on a
/// 16 GB PC) and card memory can be mapped by the CPU. Then windows and sends
/// default to card memory (`VICTORY_WINDOWS_BAR_MB=4096`, `VICTORY_SEND_BAR=1`).
pub(crate) fn shared_is_small() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| {
        let Some(host) = crate::host::host() else { return false };
        let small = host.video_memory().is_some_and(|[_, _, budget, _]| small_budget(budget)) && host.mapped_card_memory();
        if small {
            tracing::info!("small shared GPU memory budget: windows and sends go to card memory (VICTORY_WINDOWS_BAR_MB=0, VICTORY_SEND_BAR=0 to opt out)");
        }
        small
    })
}

fn small_budget(budget: u64) -> bool {
    budget != 0 && budget < 10 * GIB
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
}

/// PCs with under 24 GiB of RAM. Windows lets a card share at most half the
/// RAM, and the L0 caches of ours — the pools of upload and shared buffers,
/// the submission send spares, the buffers made ahead — add up past what is
/// left over for the game there: a 16 GB PC reached the 8 GiB shared cap in
/// ~95 s of world load and died on a host command list (`0x8007000E`,
/// issue #1520; the launcher's auto cap for them, 85a529b, was lost when the
/// script became a shim). Every default sized by this keeps its switch, and
/// an explicit switch decides as before. RAM that cannot be read is not
/// small: nothing is scaled then, as the launcher did before.
pub(crate) fn small_host_ram() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys < 24 * GIB))
}

/// The default of a switch whose size follows [`small_host_ram`]: the value
/// read decides when given, else the small host's value or the large one's.
pub(crate) fn scaled_default(found: Option<u64>, small: u64, large: u64) -> u64 {
    scaled_default_with(small_host_ram(), found, small, large)
}

/// [`scaled_default`] with the host size a parameter, so a test can replay it.
fn scaled_default_with(small_ram: bool, found: Option<u64>, small: u64, large: u64) -> u64 {
    found.unwrap_or(if small_ram { small } else { large })
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, available_commit(&status));
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    let was = pressured();
    let pressure = next_pressure(was, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                buffer_pc_span_mib = crate::shadow::pc_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

/// The PC's memory free now, in bytes (0 if Windows does not say).
pub(crate) fn physical_free() -> u64 {
    memory_status().map_or(0, |s| s.ullAvailPhys)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

/// How long host copies of placed textures whose title memory is no longer
/// mapped may stay cached, when the PC's own memory is tight: 5 s below a
/// quarter of RAM (at most 16 GiB left), 1 s below 8 GiB. `None`: enough
/// host memory, keep the card's 10-minute rule.
///
/// The card's rule ([`crate::host::vram_keep_below`]) only looks at VRAM;
/// on a 64 GB host with 14 GB left it kept 12.8 GB of host textures, 5.2 GB
/// of them for title memory that was unmapped. Only unmapped copies are
/// taken, so mapped, hot textures keep the full cache.
/// `VICTORY_HOST_TEXTURE_SWEEP=0` restores the card-only rule.
pub(crate) fn host_texture_idle_ms() -> Option<u64> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HOST_TEXTURE_SWEEP").is_none_or(|v| v != "0")) {
        return None;
    }
    host_texture_idle_for(headroom()?, total_physical())
}

pub(crate) fn host_room_low() -> bool {
    host_texture_idle_ms().is_some()
}

fn total_physical() -> u64 {
    static TOTAL: OnceLock<u64> = OnceLock::new();
    *TOTAL.get_or_init(|| memory_status().map_or(0, |s| s.ullTotalPhys))
}

fn host_texture_idle_for(head: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let line = (total / 4).min(16 * GIB);
    if head < 8 * GIB {
        Some(1_000)
    } else if head < line {
        Some(5_000)
    } else {
        None
    }
}

/// True when OS commit headroom is critically low (< 1.5 GiB) or an allocation
/// just failed with `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < 1536 * MIB
}

/// True when physical RAM headroom is acutely tight (`< 1.5 GiB`, reading the
/// cached 1 Hz `HEADROOM` atomic with zero syscalls), even when Windows disk
/// pagefile growth keeps [`critical_commit`] false.
pub(crate) fn acute_physical_pressure() -> bool {
    headroom().is_some_and(|h| h < 1536 * MIB)
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

/// Midpoint between `D3D12_RESIDENCY_PRIORITY_NORMAL` (`0x7800_0000`) and
/// `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`).
const PRIORITY_ELEVATED: windows::Win32::Graphics::Direct3D12::D3D12_RESIDENCY_PRIORITY =
    windows::Win32::Graphics::Direct3D12::D3D12_RESIDENCY_PRIORITY(0x9000_0000_u32 as i32);

/// Four-tier WDDM video-memory residency priority (`ID3D12Device1::SetResidencyPriority`,
/// ported from community `larp` `6308c71`):
/// - [`Priority::Critical`] (`HIGH`, `0xA001_0000`): render targets, depth-stencil
///   textures & depth twins, DLSS/FG surfaces, HWRT acceleration structures, and
///   card-local work heaps.
/// - [`Priority::Elevated`] (`0x9000_0000`): committed UAV textures, card-local
///   UAV buffers, and CPU-visible VRAM (`GPU_UPLOAD`) buffers.
/// - *(Untouched WDDM default `NORMAL`, `0x7800_0000`)*: read-only streamed
///   textures, so WDDM trims cold streamed textures before hot frame targets.
/// - [`Priority::Low`] (`LOW`, `0x5000_0000`): system-memory upload, read-back,
///   and shared (`CUSTOM` L0) staging buffers/heaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    Critical,
    Elevated,
    Low,
}

impl Priority {
    #[inline]
    pub(crate) const fn raw(self) -> windows::Win32::Graphics::Direct3D12::D3D12_RESIDENCY_PRIORITY {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW,
        };
        match self {
            Self::Critical => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }

    #[inline]
    const fn bucket(self) -> usize {
        match self {
            Self::Critical => 0,
            Self::Elevated => 1,
            Self::Low => 2,
        }
    }
}

/// Applied residency priority calls by tier (`[Critical, Elevated, Low, errors]`).
static PRIORITY_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cleared once if the runtime reports `ID3D12Device1` / `SetResidencyPriority` unsupported.
static PRIORITY_SUPPORTED: AtomicBool = AtomicBool::new(true);

/// Whether WDDM tiered residency priority tagging is active
/// (`VICTORY_RESIDENCY_PRIORITY=0` disables for A/B testing; on by default).
#[inline]
pub(crate) fn priority_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_RESIDENCY_PRIORITY").is_none_or(|v| v != "0");
        tracing::info!(on, "residency: WDDM tiered residency priorities (VICTORY_RESIDENCY_PRIORITY)");
        on
    })
}

/// Classifies a committed texture's `D3D12_RESOURCE_FLAGS` bitmask into a
/// residency tier, or `None` to leave read-only/streamed textures at WDDM's
/// default `NORMAL` priority.
#[inline]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const fn for_texture_flags(flags: u32) -> Option<Priority> {
    for_texture_flags_and_format(flags, 0)
}

/// Classifies a committed texture's `D3D12_RESOURCE_FLAGS` and DXGI format into
/// a residency tier. Native Windows writable render targets and `R11G11B10_FLOAT`
/// (format 26) HDR scene-colour writable targets receive [`Priority::Critical`]
/// (`D3D12_RESIDENCY_PRIORITY_HIGH`).
#[inline]
pub(crate) const fn for_texture_flags_and_format(flags: u32, format: u32) -> Option<Priority> {
    const ALLOW_RENDER_TARGET: u32 = 1;
    const ALLOW_DEPTH_STENCIL: u32 = 2;
    const ALLOW_UNORDERED_ACCESS: u32 = 4;
    const FORMAT_R11G11B10_FLOAT: u32 = 26;
    if flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        Some(Priority::Critical)
    } else if flags & ALLOW_UNORDERED_ACCESS != 0 {
        if format == FORMAT_R11G11B10_FLOAT {
            Some(Priority::Critical)
        } else {
            Some(Priority::Elevated)
        }
    } else {
        None
    }
}

/// Sets the WDDM residency priority of a **committed** `ID3D12Resource`.
/// Never call on placed or reserved resources (call [`set_heap`] on their owning
/// `ID3D12Heap` instead).
pub(crate) fn set_resource(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    resource: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    priority: Priority,
) {
    use windows::Win32::Graphics::Direct3D12::ID3D12Pageable;
    use windows::core::Interface;
    if !priority_enabled() || !PRIORITY_SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

/// Sets the WDDM residency priority of an `ID3D12Heap` (covering all resources
/// placed inside it).
pub(crate) fn set_heap(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    heap: &windows::Win32::Graphics::Direct3D12::ID3D12Heap,
    priority: Priority,
) {
    use windows::Win32::Graphics::Direct3D12::ID3D12Pageable;
    use windows::core::Interface;
    if !priority_enabled() || !PRIORITY_SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = heap.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

/// Lowers a retired `ID3D12Heap`'s WDDM residency priority back to `NORMAL`
/// before handing it off for asynchronous release (`heap_release::defer_heap`).
pub(crate) fn lower_retired_heap(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    heap: &windows::Win32::Graphics::Direct3D12::ID3D12Heap,
) {
    use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESIDENCY_PRIORITY_NORMAL, ID3D12Device1, ID3D12Pageable,
    };
    use windows::core::Interface;
    if !priority_enabled() || !PRIORITY_SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        return;
    };
    let Ok(pageable) = heap.cast::<ID3D12Pageable>() else {
        return;
    };
    let objects = [Some(pageable)];
    let priorities = [D3D12_RESIDENCY_PRIORITY_NORMAL];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by a live heap.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    if let Err(e) = result
        && (e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE)
    {
        PRIORITY_SUPPORTED.store(false, Ordering::Relaxed);
    }
}

/// Asynchronous WDDM paging (`ID3D12Device3::EnqueueMakeResident`) with
/// per-queue GPU `Wait` gating on every production `ExecuteCommandLists` and
/// `PENDING == 0` zero-lock fast paths (`VICTORY_ASYNC_RESIDENT`, default on;
/// `=0` falls back to synchronous `host::resident_soon`).
///
/// Accepts both `ID3D12Heap` (pooled placed textures) and committed
/// `ID3D12Resource`s as `ID3D12Pageable`, retaining a strong COM reference
/// until the paging fence signals to prevent address ABA reuse.
struct PagingFence {
    fence: windows::Win32::Graphics::Direct3D12::ID3D12Fence,
    value: u64,
}

struct Pending {
    pageable: windows::Win32::Graphics::Direct3D12::ID3D12Pageable,
    fence: windows::Win32::Graphics::Direct3D12::ID3D12Fence,
    value: u64,
    waited: Vec<usize>,
}

struct Paging {
    free: Vec<PagingFence>,
    pending: Vec<Pending>,
}

static PAGING_DEVICE: OnceLock<Option<windows::Win32::Graphics::Direct3D12::ID3D12Device3>> =
    OnceLock::new();
static PAGING: std::sync::Mutex<Paging> = std::sync::Mutex::new(Paging {
    free: Vec::new(),
    pending: Vec::new(),
});

/// Number of entries currently in [`PAGING::pending`]. Zero lets [`gate`] and
/// [`settle_raw`] return without touching the mutex.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// `[enqueued_async, refused_fallback, cpu_settles, gpu_queue_waits]`.
static ASYNC_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// `[cpu_wait_us, gate_us, gate_busy_calls, peak_pending]`.
static TIMING: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const T_CPU_WAIT_US: usize = 0;
const T_GATE_US: usize = 1;
const T_GATE_BUSY: usize = 2;
const T_PEAK_PENDING: usize = 3;

/// Whether asynchronous WDDM paging (`ID3D12Device3::EnqueueMakeResident`) is
/// enabled (`VICTORY_ASYNC_RESIDENT=0` reverts to synchronous `host::resident_soon`).
#[inline]
pub(crate) fn async_enabled() -> bool {
    crate::toggled!("VICTORY_ASYNC_RESIDENT")
}

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

fn paging_device(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
) -> Option<&'static windows::Win32::Graphics::Direct3D12::ID3D12Device3> {
    use windows::Win32::Graphics::Direct3D12::ID3D12Device3;
    use windows::core::Interface;
    PAGING_DEVICE
        .get_or_init(|| {
            device
                .cast::<ID3D12Device3>()
                .map_err(|err| {
                    tracing::info!(
                        %err,
                        "residency: ID3D12Device3 unavailable; falling back to synchronous residency"
                    );
                })
                .ok()
        })
        .as_ref()
}

/// Makes `object` (an `ID3D12Heap` or committed `ID3D12Resource` created with
/// `D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT`) resident asynchronously via
/// `ID3D12Device3::EnqueueMakeResident`, or falls back synchronously to
/// [`crate::host::resident_soon`] when `VICTORY_ASYNC_RESIDENT=0`,
/// `ID3D12Device3` is unavailable, or `EnqueueMakeResident` refuses.
pub(crate) fn enqueue_or_sync(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    object: &impl windows::core::Interface,
    map_fallback: bool,
) -> windows::core::Result<()> {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_FENCE_FLAG_NONE, D3D12_RESIDENCY_FLAG_NONE, ID3D12Fence, ID3D12Pageable,
    };
    if !async_enabled() {
        return crate::host::resident_soon(device, object, map_fallback);
    }
    let Some(paging_dev) = paging_device(device) else {
        return crate::host::resident_soon(device, object, map_fallback);
    };
    let Ok(pageable) = object.cast::<ID3D12Pageable>() else {
        return crate::host::resident_soon(device, object, map_fallback);
    };
    // Keep fence creation and `EnqueueMakeResident` outside `PAGING` so queue
    // submission never blocks behind driver calls.
    let free = paging().free.pop();
    let mut f = match free {
        Some(f) => f,
        // SAFETY: plain fence creation on a live device.
        None => match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => PagingFence { fence, value: 0 },
            Err(_) => {
                ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return crate::host::resident_soon(device, object, map_fallback);
            }
        },
    };
    let value = f.value + 1;
    let objects = [Some(pageable.clone())];
    // SAFETY: `pageable` is a live `ID3D12Heap` or committed `ID3D12Resource`
    // owned by `device`, and `f.fence` is exclusively owned for this enqueue
    // until signaled at `value`.
    let asked = unsafe {
        paging_dev.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &objects, &f.fence, value)
    };
    let mut p = paging();
    if let Err(e) = asked {
        p.free.push(f);
        drop(p);
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(
                error = %e,
                "residency: EnqueueMakeResident refused; falling back to synchronous residency (said once)"
            );
        }
        return crate::host::resident_soon(device, object, map_fallback);
    }
    f.value = value;
    p.pending.push(Pending {
        pageable,
        fence: f.fence,
        value,
        waited: Vec::new(),
    });
    let len = p.pending.len() as u64;
    PENDING.store(len, Ordering::Release);
    TIMING[T_PEAK_PENDING].fetch_max(len, Ordering::Relaxed);
    ASYNC_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Removes completed paging entries, returning fences to `free` and collecting
/// retired `ID3D12Pageable` COM handles to be dropped outside the paging lock.
fn prune(
    p: &mut Paging,
    retired: &mut Vec<windows::Win32::Graphics::Direct3D12::ID3D12Pageable>,
) {
    let mut i = 0;
    while i < p.pending.len() {
        // SAFETY: plain fence query (`u64::MAX` once the device is removed).
        if unsafe { p.pending[i].fence.GetCompletedValue() } >= p.pending[i].value {
            let done = p.pending.swap_remove(i);
            retired.push(done.pageable);
            p.free.push(PagingFence {
                fence: done.fence,
                value: done.value,
            });
        } else {
            i += 1;
        }
    }
    PENDING.store(p.pending.len() as u64, Ordering::Release);
}

/// Deduplicates per-queue waits while leaving failed waits retryable and
/// recording `(fence, value)` for synchronous CPU fallback outside the lock.
fn wait_once<F: Clone, E>(
    waited: &mut Vec<usize>,
    key: usize,
    fence: &F,
    value: u64,
    fallback: &mut Vec<(F, u64)>,
    submit: impl FnOnce() -> Result<(), E>,
) -> Result<bool, E> {
    if waited.contains(&key) {
        return Ok(false);
    }
    if let Err(error) = submit() {
        fallback.push((fence.clone(), value));
        return Err(error);
    }
    waited.push(key);
    Ok(true)
}

fn gate(queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue) {
    use windows::core::Interface;
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let started = std::time::Instant::now();
    TIMING[T_GATE_BUSY].fetch_add(1, Ordering::Relaxed);
    let mut retired = Vec::new();
    let key = queue.as_raw() as usize;
    let mut fallback = Vec::new();
    {
        let mut p = paging();
        prune(&mut p, &mut retired);
        for e in &mut p.pending {
            let submit = || {
                // SAFETY: live queue and paging fence owned by the same device.
                unsafe { queue.Wait(&e.fence, e.value) }
            };
            match wait_once(&mut e.waited, key, &e.fence, e.value, &mut fallback, submit) {
                Ok(true) => {
                    ASYNC_COUNTS[3].fetch_add(1, Ordering::Relaxed);
                }
                Ok(false) => {}
                Err(err) => {
                    static SAID: AtomicBool = AtomicBool::new(false);
                    if !SAID.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            error = %err,
                            "residency: queue.Wait failed for pending residency fence; using CPU wait fallback (said once)"
                        );
                    }
                }
            }
        }
    }
    drop(retired);
    for (fence, value) in fallback {
        wait_for(&fence, value);
    }
    TIMING[T_GATE_US].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Submits `lists` on `queue` after inserting per-queue GPU `Wait`s for any
/// pending asynchronous residency fences.
///
/// # Safety
/// Every element of `lists` must be a closed command list valid for `queue`,
/// and all resources referenced by `lists` must remain alive until GPU
/// completion.
pub(crate) unsafe fn execute_command_lists(
    queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
    lists: &[Option<windows::Win32::Graphics::Direct3D12::ID3D12CommandList>],
) {
    gate(queue);
    // SAFETY: caller upholds `ExecuteCommandLists` preconditions.
    unsafe { queue.ExecuteCommandLists(lists) };
}

/// Synchronously settles any pending asynchronous residency fence matching raw
/// `ID3D12Pageable` pointer `pageable_raw` before publishing a descriptor view
/// into a live shader-visible heap or marking a background upload ready.
///
/// Fast path when `pageable_raw == 0` or `PENDING == 0`: one atomic `Acquire`
/// load, zero mutex traffic.
pub(crate) fn settle_raw(pageable_raw: usize) {
    use windows::core::Interface;
    if pageable_raw == 0 || PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut retired = Vec::new();
    let wait = {
        let mut p = paging();
        prune(&mut p, &mut retired);
        p.pending
            .iter()
            .find(|e| e.pageable.as_raw() as usize == pageable_raw)
            .map(|e| (e.fence.clone(), e.value))
    };
    drop(retired);
    if let Some((fence, value)) = wait {
        ASYNC_COUNTS[2].fetch_add(1, Ordering::Relaxed);
        wait_for(&fence, value);
    }
}

fn wait_for(fence: &windows::Win32::Graphics::Direct3D12::ID3D12Fence, value: u64) {
    let started = std::time::Instant::now();
    // SAFETY: null event waits synchronously until `fence` reaches `value`; on
    // error, fall back to yielding poll until completion or device removal
    // (`GetCompletedValue() == u64::MAX`).
    unsafe {
        if fence
            .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
            .is_err()
        {
            while fence.GetCompletedValue() < value {
                std::thread::yield_now();
            }
        }
    }
    TIMING[T_CPU_WAIT_US].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// `[enqueued_async, refused_fallback, cpu_settles, gpu_queue_waits]`.
#[allow(dead_code)]
pub(crate) fn async_counts() -> [u64; 4] {
    ASYNC_COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

/// `[cpu_wait_us, gate_us, gate_busy_calls, peak_pending]`.
#[allow(dead_code)]
pub(crate) fn timing_counts() -> [u64; 4] {
    TIMING.each_ref().map(|c| c.load(Ordering::Relaxed))
}

/// Evicts one or more committed `ID3D12Resource`s from local VRAM while
/// preserving 100% of their GPU pixel contents in WDDM backing store.
/// Callers MUST ensure zero in-flight command lists and zero descriptor slots
/// reference these resources (`Arc::strong_count == 1 && references == 1`) and
/// pair every successful `evict_resources` with `make_resident_resources` before
/// any subsequent GPU use.
pub(crate) fn evict_resources(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    resources: &[&windows::Win32::Graphics::Direct3D12::ID3D12Resource],
) -> bool {
    use windows::Win32::Graphics::Direct3D12::ID3D12Pageable;
    use windows::core::Interface;
    if resources.is_empty() {
        return false;
    }
    let pageables: Vec<Option<ID3D12Pageable>> = resources
        .iter()
        .filter_map(|r| r.cast::<ID3D12Pageable>().ok().map(Some))
        .collect();
    if pageables.len() != resources.len() {
        return false;
    }
    // SAFETY: every resource is a live committed `ID3D12Pageable` with zero
    // in-flight GPU references; D3D12 decrements residency count `1 -> 0`.
    unsafe { device.Evict(&pageables) }.is_ok()
}

/// Restores previously evicted committed `ID3D12Resource`s back into local VRAM
/// (`MakeResident` + `host::mapped` fence) before a command list uses them.
pub(crate) fn make_resident_resources(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    resources: &[&windows::Win32::Graphics::Direct3D12::ID3D12Resource],
) -> bool {
    use windows::Win32::Graphics::Direct3D12::ID3D12Pageable;
    use windows::core::Interface;
    if resources.is_empty() {
        return true;
    }
    let pageables: Vec<Option<ID3D12Pageable>> = resources
        .iter()
        .filter_map(|r| r.cast::<ID3D12Pageable>().ok().map(Some))
        .collect();
    if pageables.len() != resources.len() {
        return false;
    }
    // SAFETY: every resource is a live committed `ID3D12Pageable` previously
    // evicted with `evict_resources`; D3D12 restores residency count `0 -> 1`.
    if unsafe { device.MakeResident(&pageables) }.is_err() {
        return false;
    }
    let _ = crate::host::mapped(device);
    true
}

fn set_pageable(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    pageable: &windows::Win32::Graphics::Direct3D12::ID3D12Pageable,
    priority: Priority,
) {
    use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
    use windows::Win32::Graphics::Direct3D12::ID3D12Device1;
    use windows::core::Interface;
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        if PRIORITY_SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device1 unavailable; leaving default residency priorities");
        }
        return;
    };
    let objects = [Some(pageable.clone())];
    let priorities = [priority.raw()];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            PRIORITY_COUNTS[priority.bucket()].fetch_add(1, Ordering::Relaxed);
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if PRIORITY_SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
        }
        Err(e) => {
            PRIORITY_COUNTS[3].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn priority_counts() -> [u64; 4] {
    [
        PRIORITY_COUNTS[0].load(Ordering::Relaxed),
        PRIORITY_COUNTS[1].load(Ordering::Relaxed),
        PRIORITY_COUNTS[2].load(Ordering::Relaxed),
        PRIORITY_COUNTS[3].load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
#[path = "../tests/unit/residency.rs"]
mod tests;
