//! Trims cold NVIDIA `DXCache` / `NV_Cache` file-mapped views from the Windows
//! process working set via `VirtualUnlock` (`VICTORY_DRIVER_CACHE_TRIM`, default
//! on; `=0` disables).
//!
//! NVIDIA's D3D12 driver maps gigabytes of compiled shader cache files into the
//! process address space. On 32 GB hosts, those clean file pages can push
//! `GlobalMemoryStatusEx.ullAvailPhys` below 1.5 GiB even while available commit
//! exceeds 60 GiB, starving texture streaming admission. Unlocking those clean
//! file views in 64 MiB slices on an `IDLE`-priority background thread returns
//! gigabytes of physical RAM to Windows without touching committed heap memory,
//! without holding the working-set lock via `K32QueryWorkingSetEx`, and without
//! any fatal timeout abort.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const PIECE: usize = 64 << 20;
const MIN_VIEW_BYTES: usize = 1 << 20;
const LOW_RAM_RETRIM_BYTES: u64 = 2 << 30;
const PRESSURE_RETRIM_COOLDOWN_MS: u64 = 60_000;

static LOADING_ACTIVE: AtomicBool = AtomicBool::new(false);
static PENDING: AtomicBool = AtomicBool::new(false);
static LAST_TRIM_MS: AtomicU64 = AtomicU64::new(0);
static LAST_TRIMMED_BYTES: AtomicU64 = AtomicU64::new(0);
static WORKER: OnceLock<Option<std::thread::Thread>> = OnceLock::new();

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::toggled!("VICTORY_DRIVER_CACHE_TRIM"))
}

/// Pure eligibility predicate for whether a mapped file path belongs to
/// NVIDIA's shader cache (`DXCache` / `NV_Cache` / `GLCache`) and should be
/// trimmed when cold.
fn is_nvidia_cache_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    (lower.contains("\\nvidia\\") || lower.contains("\\nvidia corporation\\"))
        && (lower.contains("\\dxcache\\") || lower.contains("\\nv_cache\\") || lower.contains("\\glcache\\"))
}

/// Pure cooldown/threshold gate for requesting a pressure-driven working-set
/// trim: requires `avail_phys < 2 GiB`, not currently bulk-loading, and at
/// least `60 s` since the last trim.
fn should_request_pressure_trim(
    loading: bool,
    avail_phys: Option<u64>,
    now_ms: u64,
    last_ms: &AtomicU64,
) -> bool {
    if loading {
        return false;
    }
    let Some(phys) = avail_phys else {
        return false;
    };
    if phys >= LOW_RAM_RETRIM_BYTES {
        return false;
    }
    let stamp = now_ms.max(1);
    loop {
        let prev = last_ms.load(Ordering::Acquire);
        if prev != 0 && now_ms.saturating_sub(prev) < PRESSURE_RETRIM_COOLDOWN_MS {
            return false;
        }
        if last_ms
            .compare_exchange_weak(prev, stamp, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return true;
        }
    }
}

fn ensure_worker() -> Option<&'static std::thread::Thread> {
    if !enabled() || cfg!(test) {
        return None;
    }
    WORKER
        .get_or_init(|| {
            std::thread::Builder::new()
                .name("victory-drivercache".into())
                .spawn(worker_loop)
                .ok()
                .map(|handle| handle.thread().clone())
        })
        .as_ref()
}

/// Signals whether bulk pipeline loading is active (`pipeline/make/loading.rs`).
/// While loading is active, the trimmer may run at `NORMAL` priority; the
/// moment loading ends (first gameplay frame), priority immediately drops back
/// to `THREAD_PRIORITY_IDLE` and a one-shot post-load trim is scheduled.
pub(crate) fn note_loading_active(active: bool) {
    let was = LOADING_ACTIVE.swap(active, Ordering::AcqRel);
    if was && !active && enabled() {
        PENDING.store(true, Ordering::Release);
        if let Some(w) = ensure_worker() {
            w.unpark();
        }
    }
}

/// Low-frequency pressure hook (called from `present` / `ram::on_pressure_tick`):
/// schedules a non-blocking `VirtualUnlock` sweep when physical RAM drops below
/// `2 GiB` (rate-limited to once per `60 s`).
pub(crate) fn trim_if_needed() {
    if !enabled() {
        return;
    }
    let loading = LOADING_ACTIVE.load(Ordering::Acquire);
    let phys = crate::residency::headroom();
    let now_ms = crate::host::coarse_ms();
    if should_request_pressure_trim(loading, phys, now_ms, &LAST_TRIM_MS) {
        PENDING.store(true, Ordering::Release);
        if let Some(w) = ensure_worker() {
            w.unpark();
        }
    }
}

#[cfg(windows)]
fn set_worker_priority(loading: bool) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_IDLE, THREAD_PRIORITY_NORMAL,
    };
    let prio = if loading { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_IDLE };
    // SAFETY: sets only the current background trimmer thread's priority.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), prio);
    }
}

#[cfg(not(windows))]
fn set_worker_priority(_loading: bool) {}

fn worker_loop() {
    set_worker_priority(false);
    loop {
        while !PENDING.swap(false, Ordering::AcqRel) {
            set_worker_priority(false);
            std::thread::park_timeout(Duration::from_secs(10));
        }
        let started = Instant::now();
        set_worker_priority(LOADING_ACTIVE.load(Ordering::Acquire));
        let unlocked = trim_pass();
        set_worker_priority(false);
        if unlocked > 0 {
            LAST_TRIMMED_BYTES.store(unlocked, Ordering::Relaxed);
            tracing::info!(
                trimmed_mb = unlocked >> 20,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "driver shader cache: trimmed cold NVIDIA cache mappings from working set"
            );
        }
    }
}

#[cfg(windows)]
fn trim_pass() -> u64 {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery, VirtualUnlock,
    };
    use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the process lifetime.
    let proc = unsafe { GetCurrentProcess() };
    let mut addr: usize = 0;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let mut name_buf = [0u16; 512];
    let mut total_unlocked = 0u64;

    loop {
        // SAFETY: `mbi` is a valid writable `MEMORY_BASIC_INFORMATION`.
        let ret = unsafe { VirtualQuery(addr as *const _, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) };
        if ret == 0 {
            break;
        }
        let region_base = mbi.BaseAddress as usize;
        let region_size = mbi.RegionSize;
        if region_size == 0 {
            break;
        }
        if mbi.State == MEM_COMMIT && mbi.Type == MEM_MAPPED && region_size >= MIN_VIEW_BYTES {
            // SAFETY: `name_buf` is a writable UTF-16 buffer of length `name_buf.len()`.
            let n = unsafe {
                K32GetMappedFileNameW(proc, region_base as *const _, name_buf.as_mut_ptr(), name_buf.len() as u32)
            } as usize;
            if n > 0 && n <= name_buf.len() {
                let path = OsString::from_wide(&name_buf[..n]).to_string_lossy().into_owned();
                if is_nvidia_cache_path(&path) {
                    let mut off = 0usize;
                    while off < region_size {
                        set_worker_priority(LOADING_ACTIVE.load(Ordering::Acquire));
                        let chunk = (region_size - off).min(PIECE);
                        // SAFETY: `VirtualUnlock` on an unlocked clean mapped view is a
                        // documented Windows hint to remove pages from the working set;
                        // it never unmaps or invalidates the virtual address range.
                        unsafe {
                            let _ = VirtualUnlock((region_base + off) as *const _, chunk);
                        }
                        off += chunk;
                        total_unlocked += chunk as u64;
                    }
                }
            }
        }
        let Some(next) = region_base.checked_add(region_size) else {
            break;
        };
        if next <= addr {
            break;
        }
        addr = next;
    }
    total_unlocked
}

#[cfg(not(windows))]
fn trim_pass() -> u64 {
    0
}

#[cfg(test)]
#[path = "../tests/unit/drivercache.rs"]
mod tests;
