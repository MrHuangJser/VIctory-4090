//! Host buffer allocation (`shared_buffer`, `upload_buffer`, `uav_buffer`,
//! `fetch_buffer`), DXGI video-memory queries with 5 s budget-jump log
//! throttling, and local-UAV pool trimming extracted from `host.rs`.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::Interface;

use super::*;

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card).
    /// How long between sweeps made behind flights ([`late_free_present`]).
    /// Each settles everything in the air first, and that frame took 36 to
    /// 82 ms instead of ~31 on an RTX 5070 Ti: at every 1.5 s, the 0.7
    /// frames a second over 50 ms that made the prison stutter; without
    /// sweeps, none. So while memory is not pressed they come every
    /// `VICTORY_SWEEP_EVERY_MS` (15,000 by default; 1,500 as before), and
    /// every 1.5 s while it is: the PC's memory under the residency
    /// thresholds ([`crate::residency::pressured`]) or the card's use (less
    /// the texture pool's free part) at the line textures are made up to
    /// ([`crate::resource::room_line`]): textures are held back for room
    /// then, and the sweep is what lets idle ones go (at 97% of the budget
    /// instead, ~150,000 slots were held back a 5 s line for a minute of the
    /// cutscene). Looked at twice a second.
    pub(super) fn sweep_every_ms(&self) -> u64 {
        const URGENT_MS: u64 = 1_500;
        const SOFT_PRESSED_MS: u64 = 4_000;
        static EVERY: OnceLock<u64> = OnceLock::new();
        let every = *EVERY.get_or_init(|| {
            std::env::var("VICTORY_SWEEP_EVERY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(15_000)
        });
        if every <= URGENT_MS {
            return every;
        }
        static LOOKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        // 0 = calm (`every`), 1 = soft physical pressure (`SOFT_PRESSED_MS`), 2 = urgent VRAM/commit (`URGENT_MS`)
        static LEVEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
        let now = now_ms();
        if now >= LOOKED.load(Ordering::Relaxed) + 500 {
            LOOKED.store(now, Ordering::Relaxed);
            crate::residency::refresh();
            let card = !crate::resource::room(self.video_memory());
            let urgent = card || crate::residency::critical_commit();
            let soft = crate::residency::pressured();
            let next_level = if urgent { 2 } else if soft { 1 } else { 0 };
            if LEVEL.swap(next_level, Ordering::Relaxed) != next_level {
                let effective = match next_level {
                    2 => URGENT_MS,
                    1 => SOFT_PRESSED_MS.min(every),
                    _ => every,
                };
                tracing::info!(pressed = next_level > 0, urgent, every_ms = effective, "sweeps behind flights");
            }
        }
        match LEVEL.load(Ordering::Relaxed) {
            2 => URGENT_MS,
            1 => SOFT_PRESSED_MS.min(every),
            _ => every,
        }
    }
}

/// Sentinel timestamp indicating no DXGI budget change has been logged yet.
pub(super) const BUDGET_LOG_NEVER: u64 = u64::MAX;
/// Cooldown window (5 seconds) for `>= 256 MiB` DXGI VRAM budget jump logs.
pub(super) const BUDGET_LOG_COOLDOWN_MS: u64 = 5_000;

/// Atomic 5-second cooldown gate for `>= 256 MiB` DXGI budget jump logging.
///
/// Logs immediately on the first budget jump (`prev == BUDGET_LOG_NEVER`) and
/// whenever at least `cooldown_ms` have elapsed since the previous log,
/// returning `Some(suppressed_count)` with the number of jumps coalesced during
/// the cooldown window. Returns `None` while inside the cooldown window after
/// incrementing `suppressed`.
pub(super) fn budget_change_should_log(
    last_logged_ms: &std::sync::atomic::AtomicU64,
    suppressed: &std::sync::atomic::AtomicU64,
    now_ms: u64,
    cooldown_ms: u64,
) -> Option<u64> {
    loop {
        let prev = last_logged_ms.load(Ordering::Acquire);
        let allowed = prev == BUDGET_LOG_NEVER || now_ms.saturating_sub(prev) >= cooldown_ms;
        if !allowed {
            suppressed.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if last_logged_ms
            .compare_exchange_weak(prev, now_ms, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(suppressed.swap(0, Ordering::AcqRel));
        }
    }
}

/// Formats and logs already-queried DXGI local + shared video memory groups
/// without issuing another `QueryVideoMemoryInfo` kernel call.
pub(super) fn log_video_memory_groups(when: &str, own: [u64; 4], shared: [u64; 4]) {
    let note = if own[3] == 0 && shared[3] == 0 { " (the layer reserves none)" } else { "" };
    tracing::info!(
        "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved{}",
        when,
        own[0] >> 20,
        own[1] >> 20,
        own[2] >> 20,
        own[3] >> 20,
        shared[0] >> 20,
        shared[1] >> 20,
        shared[2] >> 20,
        shared[3] >> 20,
        note
    );
}

/// TTL for cached DXGI `QueryVideoMemoryInfo` snapshots on hot allocation paths.
const VRAM_CACHE_TTL_MS: u64 = 50;
static VRAM_CACHE_TS_MS: AtomicU64 = AtomicU64::new(0);
static VRAM_CACHE: Mutex<Option<[u64; 4]>> = Mutex::new(None);

/// Unified 3-tier VRAM pressure zone with absolute free-byte floors and `>=5%`
/// hysteresis so `8–24 GB` GPUs degrade gracefully without step-cliffs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VramZone {
    Green = 0,
    Yellow = 1,
    Red = 2,
}

static CURRENT_VRAM_ZONE: AtomicU8 = AtomicU8::new(VramZone::Green as u8);

#[inline]
fn decode_vram_zone(v: u8) -> VramZone {
    match v {
        1 => VramZone::Yellow,
        2 => VramZone::Red,
        _ => VramZone::Green,
    }
}

/// Pure hysteretic state-machine step for [`VramZone`].
///
/// Uses absolute free-byte floors (`1.25 / 1.75 GiB` for Yellow, `640 MiB / 1.0 GiB`
/// for Red) bounded by percentage caps so both 12–16 GB and 24+ GB cards share
/// one smooth, cliff-free pressure model.
pub(crate) fn vram_zone_step(prev: VramZone, budget: u64, used: u64) -> VramZone {
    if budget == 0 {
        return VramZone::Green;
    }
    let free = budget.saturating_sub(used);
    let y_enter = (budget / 10).max(1280 << 20).min(budget / 5);
    let y_exit = (budget * 15 / 100).max(1792 << 20).min(budget / 4);
    let r_enter = (budget / 20).max(640 << 20).min(budget / 10);
    let r_exit = (budget * 8 / 100).max(1024 << 20).min(budget * 14 / 100);
    match prev {
        VramZone::Green => {
            if free < r_enter {
                VramZone::Red
            } else if free < y_enter {
                VramZone::Yellow
            } else {
                VramZone::Green
            }
        }
        VramZone::Yellow => {
            if free < r_enter {
                VramZone::Red
            } else if free >= y_exit {
                VramZone::Green
            } else {
                VramZone::Yellow
            }
        }
        VramZone::Red => {
            if free >= y_exit {
                VramZone::Green
            } else if free >= r_exit {
                VramZone::Yellow
            } else {
                VramZone::Red
            }
        }
    }
}

/// Lock-free read of the current process-wide [`VramZone`].
#[inline]
pub(crate) fn current_vram_zone() -> VramZone {
    decode_vram_zone(CURRENT_VRAM_ZONE.load(Ordering::Relaxed))
}

/// Updates and returns the process-wide [`VramZone`] from a `[budget, used, ..]`
/// video-memory snapshot (or returns `Green` if unavailable).
pub(crate) fn vram_zone(memory: Option<[u64; 4]>) -> VramZone {
    let Some([budget, used, ..]) = memory else {
        return VramZone::Green;
    };
    let prev = current_vram_zone();
    let next = vram_zone_step(prev, budget, used);
    if next != prev {
        CURRENT_VRAM_ZONE.store(next as u8, Ordering::Relaxed);
        tracing::info!(
            from = ?prev,
            to = ?next,
            used_mb = used >> 20,
            budget_mb = budget >> 20,
            free_mb = budget.saturating_sub(used) >> 20,
            "vram pressure zone changed"
        );
    }
    next
}

/// Reserves `min(AvailableForReservation / 2, 60% of local Budget)` via
/// `IDXGIAdapter3::SetVideoMemoryReservation` (`VICTORY_VRAM_RESERVE`, default ON)
/// so WDDM VidMM protects the core working set against background desktop budget dips.
pub(super) fn reserve_video_memory(adapter: &IDXGIAdapter3) {
    if !crate::toggled!("VICTORY_VRAM_RESERVE") {
        return;
    }
    let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: plain DXGI local-segment query into stack struct.
    if let Err(e) = unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own) } {
        tracing::warn!(error = %e, "could not query local video memory for reservation");
        return;
    }
    let target = (own.AvailableForReservation / 2)
        .min(own.Budget.saturating_mul(60) / 100)
        .min(own.AvailableForReservation);
    if target == 0 {
        return;
    }
    // SAFETY: valid `IDXGIAdapter3`, node 0, `target <= own.AvailableForReservation`.
    match unsafe { adapter.SetVideoMemoryReservation(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, target) } {
        Ok(()) => tracing::info!(
            reserved_mb = target >> 20,
            avail_mb = own.AvailableForReservation >> 20,
            budget_mb = own.Budget >> 20,
            "reserved local video memory"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            target_mb = target >> 20,
            "SetVideoMemoryReservation refused (non-fatal)"
        ),
    }
}

#[inline]
pub(super) fn video_memory_group_array(m: &DXGI_QUERY_VIDEO_MEMORY_INFO) -> [u64; 4] {
    [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
}

impl Host {
    /// Cached DXGI local + shared video-memory snapshot (`50 ms` TTL) for hot
    /// allocation paths. Falls through to [`Self::video_memory_fresh`] on expiry.
    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        let now = now_ms();
        let ts = VRAM_CACHE_TS_MS.load(Ordering::Acquire);
        if ts != 0
            && now.saturating_sub(ts) < VRAM_CACHE_TTL_MS
            && let Some(cached) = *VRAM_CACHE.lock().unwrap_or_else(|e| e.into_inner())
        {
            return Some(cached);
        }
        self.video_memory_fresh()
    }

    /// Issues the two DXGI `QueryVideoMemoryInfo` kernel calls, updates the
    /// `50 ms` cache and unified [`VramZone`], and logs `>= 256 MiB` budget jumps.
    pub(crate) fn video_memory_fresh(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        // The card's budget moved by 256 MB or more since the last look:
        // logged immediately on the first jump, then throttled with a 5-second
        // atomic cooldown (coalescing intermediate jumps) and reusing the
        // `QueryVideoMemoryInfo` snapshots we just read to avoid duplicate
        // kernel calls.
        static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(BUDGET_LOG_NEVER);
        static SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now_vals = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now_vals[i], Ordering::Relaxed));
        let ts = now_ms();
        if last[0] != 0
            && last[0].abs_diff(own.Budget) >= (256u64 << 20)
            && let Some(suppressed) =
                budget_change_should_log(&LAST_LOG_MS, &SUPPRESSED, ts, BUDGET_LOG_COOLDOWN_MS)
        {
            if suppressed > 0 {
                tracing::info!(
                    suppressed,
                    "the system changed the budget of the card's memory from {} MB to {} MB (frame {}, {} earlier jumps suppressed in 5s cooldown); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
                    last[0] >> 20,
                    own.Budget >> 20,
                    crate::frame::current(),
                    suppressed,
                    last[1] >> 20,
                    last[2] >> 20
                );
            } else {
                tracing::info!(
                    "the system changed the budget of the card's memory from {} MB to {} MB (frame {}); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
                    last[0] >> 20,
                    own.Budget >> 20,
                    crate::frame::current(),
                    last[1] >> 20,
                    last[2] >> 20
                );
            }
            log_video_memory_groups(
                "right after that change",
                video_memory_group_array(&own),
                video_memory_group_array(&shared),
            );
        }
        // (`VICTORY_VRAM_BUDGET_MB`: no more than that is taken as the budget)
        let budget = vram_budget_cap().map_or(own.Budget, |cap| own.Budget.min(cap));
        let snap = [budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage];
        *VRAM_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);
        VRAM_CACHE_TS_MS.store(ts.max(1), Ordering::Release);
        let _ = vram_zone(Some(snap));
        Some(snap)
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        Some([video_memory_group_array(&own), video_memory_group_array(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        log_video_memory_groups(when, own, shared);
    }

    /// A buffer to fetch `total` bytes into: the usual size (16 MiB steps)
    /// while the PC has room, smaller ones when host memory pressure
    /// is on or the system turns it down, and one more try of the
    /// least after a moment (the card retires what it holds meanwhile).
    /// `None` only when not even the least fits: the caller skips the fetch
    /// (`crate::fetchmem::skipped`). The buffer, its mapping and its size.
    pub(super) fn fetch_buffer(&self, total: u64) -> Option<(ID3D12Resource, usize, u64)> {
        crate::fetchmem::buffer(
            total,
            crate::residency::pressured(),
            |size| self.shared_buffer(size),
            || std::thread::sleep(std::time::Duration::from_millis(5)),
        )
        .map(|((buffer, data), size)| (buffer, data as usize, size))
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // (one made ahead, if it is of that size and one is in store: `crate::ahead`)
        if size == crate::ahead::SIZE
            && let Some(made) = crate::ahead::shared()
        {
            return Some(made);
        }
        self.shared_buffer_now(size)
    }

    /// [`Host::shared_buffer`], made now.
    pub(crate) fn shared_buffer_now(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // (cut from a block, if it is small enough: `crate::pool::cpu_buffer`)
        if let Some(cut) = crate::pool::cpu_buffer(&self.device, crate::pool::CpuBuffer::Shared, size) {
            return Some(cut);
        }
        self.shared_buffer_own(size)
    }

    /// [`Host::shared_buffer_now`] as an allocation of its own.
    pub(crate) fn shared_buffer_own(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    buffer_not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    buffer_resident(&self.device, b)?;
                    buffer_mapped(&self.device)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a shared buffer".into());
        }
        match made {
            Ok(()) => {
                let b = buffer?;
                crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, &b);
                Some((b, data.cast()))
            }
            Err(e) => {
                #[cfg(feature = "diagnostics")]
                wbi::probe_detail(&self.device, "create_shared_err", || format!("size={size} err={e}"));
                tracing::warn!(error = %e, size, "no shared buffer");
                None
            }
        }
    }

    /// Whether buffers can lie in the card's memory and be mapped by the CPU
    /// (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, and a system and driver
    /// that offer it); logged once.
    pub(crate) fn mapped_card_memory(&self) -> bool {
        static THERE: OnceLock<bool> = OnceLock::new();
        *THERE.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS16,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.GPUUploadHeapSupported.as_bool();
            tracing::info!(supported, "card memory the CPU maps");
            supported
        })
    }

    /// A buffer in the card's own memory that the CPU maps, shaders read and
    /// (with `written`) may write. The CPU should only write it: a read of the
    /// mapping crosses the bus a few bytes at a time.
    pub(crate) fn mapped_card_buffer(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
        if !self.mapped_card_memory() {
            return None;
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    buffer_not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    buffer_resident(&self.device, b)?;
                    buffer_mapped(&self.device)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a mapped card buffer".into());
        }
        match made {
            Ok(()) => {
                let b = buffer?;
                crate::residency::set_resource(&self.device, &b, crate::residency::Priority::Elevated);
                crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, &b);
                Some((b, data.cast()))
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// Like [`Self::mapped_card_buffer`], using `D3D12_HEAP_FLAG_NONE` directly
    /// without `CREATE_NOT_RESIDENT` + `MakeResident` + Copy-queue `mapped()`
    /// round-trips — for pooled `VICTORY_SEND_BAR=1` submission send buffers
    /// that are immediately populated and consumed on the Direct queue.
    pub(crate) fn mapped_card_buffer_local(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
        if !self.mapped_card_memory() {
            return None;
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and persistent mapping of a GPU_UPLOAD buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a mapped card buffer (local)".into());
        }
        match made {
            Ok(()) => {
                let b = buffer?;
                crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, &b);
                Some((b, data.cast()))
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no local buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// A `D3D12_HEAP_TYPE_GPU_UPLOAD` buffer heap in CPU-visible VRAM for
    /// suballocating loose window buffers via [`Self::placed_mapped_card_buffer`],
    /// avoiding per-window `CreateCommittedResource` WDDM stalls on `victory-list`
    /// workers.
    pub(crate) fn mapped_card_heap(&self, size: u64) -> Option<ID3D12Heap> {
        if !self.mapped_card_memory() {
            return None;
        }
        let align = u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: size.max(align).next_multiple_of(align),
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
                ..Default::default()
            },
            Alignment: align,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | buffer_not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain heap creation in CPU-visible VRAM (`D3D12_HEAP_TYPE_GPU_UPLOAD`).
        let made = unsafe {
            self.device.CreateHeap(&desc, &mut heap).and_then(|()| {
                let h = heap.as_ref().ok_or_else(windows::core::Error::empty)?;
                buffer_resident(&self.device, h)?;
                buffer_mapped(&self.device)
            })
        };
        match made {
            Ok(()) => {
                if let Some(h) = &heap {
                    crate::residency::set_heap(&self.device, h, crate::residency::Priority::Critical);
                    crate::hostmem::heap(crate::hostmem::Pool::Copies, h);
                }
                heap
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no GPU_UPLOAD heap in card memory");
                None
            }
        }
    }

    /// Places a persistently mapped buffer at `offset` (64 KiB aligned) inside
    /// an already-resident `D3D12_HEAP_TYPE_GPU_UPLOAD` heap from
    /// [`Self::mapped_card_heap`].
    pub(crate) fn placed_mapped_card_buffer(
        &self,
        heap: &ID3D12Heap,
        offset: u64,
        size: u64,
        written: bool,
    ) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: `heap` is a live resident `GPU_UPLOAD` buffer heap, `offset` is
        // 64 KiB aligned, `[offset, offset + size)` fits in `heap`, and the
        // persistent mapping stays valid while `buffer` and `heap` live.
        let made = unsafe {
            self.device
                .CreatePlacedResource(
                    heap,
                    offset,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a placed mapped card buffer".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, offset, size, "no placed buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// Non-blocking check whether the main direct-queue fence has reached `value`.
    pub(crate) fn fence_reached(&self, value: u64) -> bool {
        if value == 0 {
            return true;
        }
        // SAFETY: `self.fence` lives as long as `Host`.
        let completed = unsafe { self.fence.GetCompletedValue() };
        completed != u64::MAX && completed >= value
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state.
    pub(crate) fn uav_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        // (one made ahead, if title buffers already want card copies and one is in store)
        if size == crate::ahead::SIZE
            && let Some(made) = crate::ahead::card_if_ready()
        {
            return Some(made);
        }
        self.uav_buffer_now(size)
    }

    /// [`Host::uav_buffer`], made now.
    pub(crate) fn uav_buffer_now(&self, size: u64) -> Option<ID3D12Resource> {
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "an unordered access buffer".into());
        }
        let made = made.and_then(|()| match &buffer {
            Some(b) if wait_resident_buffers() => resident_soon(&self.device, b, true),
            _ => buffer_mapped(&self.device),
        });
        match made {
            Ok(()) => {
                if let Some(b) = &buffer {
                    crate::residency::set_resource(&self.device, b, crate::residency::Priority::Elevated);
                    crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, b);
                }
                buffer
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no unordered-access buffer");
                None
            }
        }
    }

    /// Device-local unordered-access buffer for scratch/hash use that does NOT
    /// need CPU-zeroed semantics and skips [`buffer_mapped`] copy-queue stalls.
    /// Sub-allocates from [`crate::pool::local_uav_buffer`] for buffers `<= 4 MiB`
    /// so small scratch/hash allocations pack densely into 16 MiB default heaps.
    pub(crate) fn uav_buffer_local(&self, size: u64) -> Option<ID3D12Resource> {
        if let Some(placed) = crate::pool::local_uav_buffer(&self.device, size) {
            return Some(placed);
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                buffer_not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "a local unordered access buffer".into());
        }
        let made = made.and_then(|()| match &buffer {
            Some(b) if wait_resident_buffers() => resident_soon(&self.device, b, true),
            _ => Ok(()),
        });
        match made {
            Ok(()) => {
                if let Some(b) = &buffer {
                    crate::residency::set_resource(&self.device, b, crate::residency::Priority::Elevated);
                    crate::hostmem::committed(crate::hostmem::Pool::Copies, &heap, b);
                }
                buffer
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no local unordered-access buffer");
                None
            }
        }
    }

    /// Whether the D3D12 runtime and driver support Enhanced Barriers
    /// (`VICTORY_ENHANCED_BARRIERS=0` disables for A/B testing).
    pub(crate) fn enhanced_barriers(&self) -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            if std::env::var_os("VICTORY_ENHANCED_BARRIERS").is_some_and(|v| v == "0") {
                return false;
            }
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: a feature structure of its size.
            let known = unsafe {
                self.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS12,
                    (&raw mut o).cast(),
                    size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
                )
            };
            let ok = known.is_ok() && o.EnhancedBarriersSupported.as_bool();
            tracing::info!(enhanced_barriers = ok, "D3D12 enhanced barriers");
            ok
        })
    }
}

/// Trims cached spare local scratch UAV buffers (`UAV_SPARE`) down to `cap`
/// bytes so `pool::LOCAL_UAVS` can reclaim whole 16 MiB default heaps under
/// memory pressure.
pub(crate) fn trim_spare_local_uavs_to(cap: u64) {
    uav_pool::trim_uav_spare_to(cap);
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (diagnostics, with
/// `VICTORY_D3D12_DRED`).
pub(super) fn last_notes(runs: &[&HostList]) -> String {
    #[cfg(feature = "diagnostics")]
    {
        let mut text = String::new();
        for (i, r) in runs.iter().enumerate() {
            let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
            for (n, _) in notes.iter().rev().take(6).rev() {
                text.push_str(&format!("; list {i} of {}, of its {}: {n}", runs.len(), notes.len()));
            }
        }
        text
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
        String::new()
    }
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads (diagnostics).
#[cfg(feature = "diagnostics")]
pub(super) fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`: diagnostics builds with
/// device-removed data on).
/// For a list that stopped at command `done`: what the indirect executions
/// there ran, from the one before it to the next barrier (four at most), and
/// what the heap slots their user data names hold now.
#[cfg(feature = "diagnostics")]
pub(super) fn indirects_around(history: &[D3D12_AUTO_BREADCRUMB_OP], done: usize, all: &indirects::Shared) -> String {
    let indirect = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT;
    let all = all.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut shown = 0;
    let mesh = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_DISPATCHMESH;
    for (at, op) in history.iter().enumerate().skip(done.saturating_sub(1)) {
        if shown == 4 || (at > done && *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER) {
            break;
        }
        if !indirect(op) && !mesh(op) {
            continue;
        }
        shown += 1;
        let direct = mesh(op);
        let nth = if direct { indirects::before(history, at, mesh) } else { indirects::before(history, at, indirect) };
        let Some((what, words)) = all.nth(nth, direct) else {
            continue;
        };
        text.push_str(&format!("; command {at} ran {what}"));
        for (word, slot, what) in crate::descriptor::host::describe_slots(words) {
            text.push_str(&format!(", word {word} slot {slot}: {what}"));
        }
    }
    text
}

pub(super) fn in_flight(history: &[D3D12_AUTO_BREADCRUMB_OP], markers: &[(u32, String)], done: usize) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done].iter().rposition(barrier).map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th (run 41).
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

struct DefragCounter {
    gpu: ID3D12Resource,
    upload: ID3D12Resource,
    readback: ID3D12Resource,
    va: u64,
    /// The zeroing copy has been recorded on some list.
    armed: bool,
}

static DEFRAG_COUNTER: Mutex<Option<DefragCounter>> = Mutex::new(None);

fn defrag_buffer(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a 16-byte buffer. The caller keeps it.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 16,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            },
            state,
            None,
            &mut made,
        )?;
    }
    made.ok_or_else(windows::core::Error::empty)
}

/// 人脸重定位会合计数的 GPU 缓冲区；第一次绑定前先在当前列表里清零。
/// The face-relocation counter buffer. The first list to bind it copies zeros
/// in before the dispatch, on that same list.
pub(crate) fn bind_defrag_counter(list: &ID3D12GraphicsCommandList) -> Option<u64> {
    let host = host()?;
    let mut slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let gpu = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .ok()?;
        let upload = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )
        .ok()?;
        let readback = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .ok()?;
        // SAFETY: the upload mapping covers the 16 bytes just created.
        unsafe {
            let mut data = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut data)).ok()?;
            std::ptr::write_bytes(data, 0, 16);
            upload.Unmap(0, None);
        }
        let va = unsafe { gpu.GetGPUVirtualAddress() };
        *slot = Some(DefragCounter { gpu, upload, readback, va, armed: false });
    }
    let counter = slot.as_mut()?;
    if !counter.armed {
        // SAFETY: the list is open and records this before the dispatch that adds.
        unsafe {
            list.CopyBufferRegion(&counter.gpu, 0, &counter.upload, 0, 16);
            crate::barstat::rb(list, &[transition(
                &counter.gpu,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
        counter.armed = true;
    }
    Some(counter.va)
}

/// Reads the face-relocation counters after the queue has finished what it
/// already submitted, and logs them with the host's dispatch counts.
pub fn log_defrag_counters() {
    let (dispatches, groups, indirect) = crate::draw::defrag_counts();
    let sites = victory_shader::emit::defrag_meet_sites();
    let (lds_reads, lds_writes) = victory_shader::emit::defrag_lds_sites();
    let Some(host) = host() else {
        tracing::info!(
            dispatches,
            groups,
            indirect,
            sites,
            lds_reads,
            lds_writes,
            "CS_DefragHeap_ComputeRelocations counters, no device to read the waits"
        );
        return;
    };
    let read = host.read_defrag_counters();
    let (meetings, polls, atomics) = read.unwrap_or((0, 0, 0));
    let per_group = if groups == 0 { 0.0 } else { meetings as f64 / groups as f64 };
    let per_meet = if meetings == 0 { 0.0 } else { polls as f64 / meetings as f64 };
    tracing::info!(
        dispatches,
        groups,
        indirect,
        sites,
        lds_reads,
        lds_writes,
        meetings,
        wait_iterations = polls,
        wait_atomics = atomics,
        meetings_per_group = format!("{per_group:.2}"),
        iterations_per_meeting = format!("{per_meet:.2}"),
        "CS_DefragHeap_ComputeRelocations counters"
    );
}

impl Host {
    fn read_defrag_counters(&self) -> Option<(u64, u64, u64)> {
        let slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        let counter = slot.as_ref()?;
        if !counter.armed {
            return Some((0, 0, 0));
        }
        // SAFETY: objects this process owns. The fence waits for the copy.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .ok()?;
            let list: ID3D12GraphicsCommandList = self
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .ok()?;
            crate::barstat::rb(&list, &[transition(
                &counter.gpu,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&counter.readback, 0, &counter.gpu, 0, 16);
            list.Close().ok()?;
            crate::residency::execute_command_lists(&self.queue, &[Some(list.cast().ok()?)]);
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            self.queue.Signal(&fence, 1).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            let waited = wait_fence_checked(Some(&self.device), &fence, 1, event, "defrag_counter_readback");
            let _ = windows::Win32::Foundation::CloseHandle(event);
            waited.ok()?;
            let mut data = std::ptr::null_mut();
            counter.readback.Map(0, None, Some(&mut data)).ok()?;
            let words = std::slice::from_raw_parts(data as *const u32, 4);
            let out = (u64::from(words[0]), u64::from(words[1]), u64::from(words[2]));
            counter.readback.Unmap(0, None);
            Some(out)
        }
    }
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Every translated shader indexes the descriptor heaps directly (Shader
/// Model 6.6). Windows 10's own Direct3D 12 refuses those root signature
/// flags ("Unsupported bit-flag set (root signature flags c00)"): no pipeline
/// could be made, and the title failed a few seconds later with nothing said
/// of why (RTX 2080 Ti and RTX 2070 reports, Windows 10, 2026-11-27). Said
/// plainly here, and the process ends.
pub(super) fn require_direct_heaps(device: &ID3D12Device) {
    let mut model = D3D12_FEATURE_DATA_SHADER_MODEL { HighestShaderModel: D3D_SHADER_MODEL_6_6 };
    // SAFETY: the feature query writes the structure of the given size.
    let asked = unsafe {
        device.CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, (&raw mut model).cast(), size_of_val(&model) as u32)
    };
    let model_ok = asked.is_ok() && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
    let root_ok = root_with_direct_heaps(device);
    if model_ok && root_ok {
        return;
    }
    let text = format!(
        "Error: this PC's Direct3D 12 cannot run the translated shaders: they need Shader Model 6.6 with directly indexed descriptor heaps (highest shader model here {:#x}; such a root signature was {}). Windows 10's built-in Direct3D 12 does not have it, Windows 11 does; a current graphics driver is needed too.",
        model.HighestShaderModel.0,
        if root_ok { "made" } else { "refused" }
    );
    tracing::error!("{text}");
    println!("{text}");
    std::process::exit(3);
}

fn root_with_direct_heaps(device: &ID3D12Device) -> bool {
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                ..Default::default()
            },
        },
    };
    // SAFETY: the description lives through the calls; the blob is read in
    // full before it is released.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        if D3D12SerializeVersionedRootSignature(&desc, &mut blob, None).is_err() {
            return false;
        }
        let Some(blob) = blob else { return false };
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature::<ID3D12RootSignature>(0, bytes).is_ok()
    }
}

/// A window of the given client size, owned by its own message thread.
pub(super) fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

/// Optional callback invoked when the player presses `F6` to hot-reload
/// hidden engine graphics settings (`settings.ini`).
static GFX_RELOAD_HOOK: OnceLock<fn()> = OnceLock::new();

/// Registers the `F6` graphics settings reload callback (called once at startup).
pub fn on_gfx_reload(f: fn()) {
    let _ = GFX_RELOAD_HOOK.set(f);
}

/// Invokes the registered `F6` graphics settings reload callback, if any.
pub fn trigger_gfx_reload() {
    super::live_config::force_reload();
    if let Some(f) = GFX_RELOAD_HOOK.get() {
        f();
    }
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    const WM_KEYDOWN: u32 = 0x0100;
    const VK_F3: usize = 0x72;
    if message == WM_KEYDOWN && (lparam.0 & (1 << 30)) == 0 {
        if wparam.0 == VK_F3 {
            let visible = hud::toggle_visible();
            tracing::info!(visible, "HUD visibility toggled via F3");
            return LRESULT(0);
        }
        if wparam.0 == crate::hotkeys::host().0 as usize {
            trigger_gfx_reload();
            return LRESULT(0);
        }
    }
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        // `VICTORY_WINDOW_OFFSCREEN=1` (background test runs): off every
        // screen, no taskbar button, never activated, as the title's window
        // (`victory_hle`'s lifecycle module).
        let off = std::env::var_os("VICTORY_WINDOW_OFFSCREEN").is_some_and(|v| v == "1");
        let (ex, at) = if off {
            (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, -32000)
        } else {
            (WINDOW_EX_STYLE(0), CW_USEDEFAULT)
        };
        CreateWindowExW(
            ex,
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            at,
            at,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}
