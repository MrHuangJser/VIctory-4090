//! Unified 1 Hz host RAM pressure coordinator (`ram::on_pressure_tick`).
//!
//! Coordinates reclamation order when host physical RAM or commit runs tight
//! so subsystems do not immediately refill what another just released:
//! 1. First trim clean NVIDIA `DXCache` file pages (`drivercache::trim_if_needed`)
//!    with zero recomputation cost.
//! 2. Only if physical RAM stays `< 2 GiB` after a `2 s` head-start (or drops
//!    into hard crisis `< 1 GiB` / `critical_commit`), signal spare pool /
//!    upload buffer trimming (`should_trim_spares() == true`).
//! 3. Clear back to `Normal` with hysteresis once `avail_phys >= 3 GiB` and
//!    `!critical_commit`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const GIB: u64 = 1 << 30;
const SOFT_LOW_BYTES: u64 = 2 * GIB;
const RECOVER_BYTES: u64 = 3 * GIB;
const HARD_CRITICAL_BYTES: u64 = GIB;
const HEAD_START_TICKS: u32 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RamPressureLevel {
    #[default]
    Normal,
    SoftLow,
    HardCritical,
}

#[derive(Default)]
struct RamState {
    level: RamPressureLevel,
    low_ticks: u32,
}

impl RamState {
    /// Advances the pressure state machine by one 1 Hz tick. Returns
    /// `(request_driver_trim, trim_spares)`.
    fn step(&mut self, avail_phys: Option<u64>, critical_commit: bool) -> (bool, bool) {
        let next = if critical_commit || avail_phys.is_some_and(|p| p < HARD_CRITICAL_BYTES) {
            RamPressureLevel::HardCritical
        } else if avail_phys.is_some_and(|p| p < SOFT_LOW_BYTES) {
            RamPressureLevel::SoftLow
        } else if self.level != RamPressureLevel::Normal && avail_phys.is_none_or(|p| p < RECOVER_BYTES) {
            // Hysteresis: stay in SoftLow until >= 3 GiB free physical RAM.
            RamPressureLevel::SoftLow
        } else {
            RamPressureLevel::Normal
        };

        self.level = next;
        match next {
            RamPressureLevel::Normal => {
                self.low_ticks = 0;
                (false, false)
            }
            RamPressureLevel::SoftLow => {
                self.low_ticks = self.low_ticks.saturating_add(1);
                (true, self.low_ticks > HEAD_START_TICKS)
            }
            RamPressureLevel::HardCritical => {
                self.low_ticks = self.low_ticks.saturating_add(1);
                (true, true)
            }
        }
    }
}

/// Snapshot of host physical RAM and commit headroom (`residency::memory_status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RamSample {
    pub(crate) avail_phys: u64,
    pub(crate) avail_commit: u64,
}

static STATE: Mutex<RamState> = Mutex::new(RamState { level: RamPressureLevel::Normal, low_ticks: 0 });
static LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);
static LAST_SAMPLE: Mutex<Option<(u64, RamSample)>> = Mutex::new(None);
static TRIM_SPARES: AtomicBool = AtomicBool::new(false);

/// Returns a recent (`<= 500 ms`) snapshot of free physical RAM and available
/// commit headroom, triggering `drivercache::trim_if_needed()` on refresh so
/// long loading screens without `Present()` still receive low-RAM protection.
pub(crate) fn sample() -> Option<RamSample> {
    let now = crate::host::coarse_ms();
    {
        let guard = LAST_SAMPLE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, sample)) = *guard
            && now.saturating_sub(at) < 500
        {
            return Some(sample);
        }
    }
    let status = crate::residency::memory_status()?;
    let fresh = RamSample {
        avail_phys: status.ullAvailPhys,
        avail_commit: crate::residency::available_commit(&status),
    };
    *LAST_SAMPLE.lock().unwrap_or_else(|e| e.into_inner()) = Some((now, fresh));
    crate::drivercache::trim_if_needed();
    Some(fresh)
}

/// 1 Hz pressure coordinator tick (called from `present` / periodic sweeps).
pub(crate) fn on_pressure_tick() {
    let now = crate::host::coarse_ms();
    let prev = LAST_TICK_MS.load(Ordering::Relaxed);
    if prev != 0 && now.saturating_sub(prev) < 1000 {
        return;
    }
    if LAST_TICK_MS.compare_exchange(prev, now.max(1), Ordering::AcqRel, Ordering::Relaxed).is_err() {
        return;
    }
    let avail_phys = sample()
        .map(|s| s.avail_phys)
        .or_else(crate::residency::headroom);
    let critical = crate::residency::critical_commit();
    let (want_driver_trim, trim_spares) = {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        s.step(avail_phys, critical)
    };
    TRIM_SPARES.store(trim_spares, Ordering::Release);
    if want_driver_trim {
        crate::drivercache::trim_if_needed();
    }
}

/// True when host RAM has remained tight past the driver-cache head start or
/// entered hard critical pressure, advising pools to shed idle spares.
pub(crate) fn should_trim_spares() -> bool {
    TRIM_SPARES.load(Ordering::Acquire)
}

#[cfg(test)]
#[path = "../tests/unit/ram.rs"]
mod tests;
