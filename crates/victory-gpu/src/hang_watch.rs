//! Zero-overhead runtime hang watchdog for silent deadlock triage.
//!
//! Tracks the current stage, entry timestamp, and OS thread id of the four
//! frame-critical lanes (`present`, `submit`, `send`, `relay`) using only
//! `Relaxed` atomic stores — zero mutexes, zero heap allocations, and zero
//! measurable FPS cost on the hot path.
//!
//! A single low-frequency background thread (`victory-hang-watch`, waking
//! every 5 s) checks whether `PRESENT_COUNT` has stopped advancing for
//! `>= 15 s` (and repeats every `15 s` while stalled). When a silent hang
//! occurs — including CPU deadlocks where GPU fences are idle and no 10 s
//! fence wait warning fires — it emits one `tracing::warn!` snapshot under
//! `target: "victory_gpu::hang_watch"` showing each lane's stage, time spent
//! in that stage, OS TID, device-removed status, queue depth, and lock-free
//! GPU fence progress.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

const POLL_INTERVAL_SECS: u64 = 5;
const STALL_WARN_MS: u64 = 15_000;

/// Cached Win32 thread id for the calling thread (zero syscall after first call).
fn current_tid() -> u32 {
    thread_local! {
        static TID: u32 = {
            // SAFETY: plain Win32 query returning the calling thread's OS ID.
            unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
        };
    }
    TID.with(|&id| id)
}

/// Lock-free single-lane progress tracker (stage + monotonic entry ms + OS TID).
pub(crate) struct LaneTracker {
    stage: AtomicU32,
    since_ms: AtomicU64,
    tid: AtomicU32,
}

impl LaneTracker {
    const fn new() -> Self {
        Self {
            stage: AtomicU32::new(0),
            since_ms: AtomicU64::new(0),
            tid: AtomicU32::new(0),
        }
    }

    #[inline]
    pub(crate) fn set(&self, stage: u32) {
        self.set_at(stage, crate::host::now_ms(), current_tid());
    }

    #[inline]
    pub(crate) fn set_at(&self, stage: u32, now_ms: u64, tid: u32) {
        self.stage.store(stage, Ordering::Relaxed);
        self.since_ms.store(now_ms, Ordering::Relaxed);
        self.tid.store(tid, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn snapshot(&self, now_ms: u64) -> (u32, u64, u32) {
        let stage = self.stage.load(Ordering::Relaxed);
        let since = self.since_ms.load(Ordering::Relaxed);
        let tid = self.tid.load(Ordering::Relaxed);
        let in_stage_ms = if since == 0 { 0 } else { now_ms.saturating_sub(since) };
        (stage, in_stage_ms, tid)
    }
}

/// Stages for the `present` / Streamline path.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentStage {
    Idle = 0,
    WaitBehindDrain = 1,
    WaitPresentLock = 2,
    StreamlinePre = 3,
    StreamlinePresent = 4,
    StreamlineGetState = 5,
    SwapchainPresent = 6,
    OverlayDraw = 7,
    Done = 8,
}

impl PresentStage {
    pub(crate) fn name(raw: u32) -> &'static str {
        match raw {
            0 => "Idle",
            1 => "WaitBehindDrain",
            2 => "WaitPresentLock",
            3 => "StreamlinePre",
            4 => "StreamlinePresent",
            5 => "StreamlineGetState",
            6 => "SwapchainPresent",
            7 => "OverlayDraw",
            8 => "Done",
            _ => "Unknown",
        }
    }
}

/// Stages for the `victory-submit` (`queue::behind`) worker.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubmitStage {
    Idle = 0,
    WaitQueue = 1,
    WaitSubmissionLock = 2,
    WaitFlights = 3,
    WriteWatch = 4,
    LateWait = 5,
    ListSteps = 6,
    CardSteps = 7,
    SendSplit = 8,
    HeapSync = 9,
}

impl SubmitStage {
    pub(crate) fn name(raw: u32) -> &'static str {
        match raw {
            0 => "Idle",
            1 => "WaitQueue",
            2 => "WaitSubmissionLock",
            3 => "WaitFlights",
            4 => "WriteWatch",
            5 => "LateWait",
            6 => "ListSteps",
            7 => "CardSteps",
            8 => "SendSplit",
            9 => "HeapSync",
            _ => "Unknown",
        }
    }
}

/// Stages for the `victory-send` (`VICTORY_SUBMIT_SPLIT`) worker.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendStage {
    Idle = 0,
    WaitWork = 1,
    RecordUploads = 2,
    WaitHeapRecords = 3,
    ExecuteLists = 4,
}

impl SendStage {
    pub(crate) fn name(raw: u32) -> &'static str {
        match raw {
            0 => "Idle",
            1 => "WaitWork",
            2 => "RecordUploads",
            3 => "WaitHeapRecords",
            4 => "ExecuteLists",
            _ => "Unknown",
        }
    }
}

/// Stages for the `victory-relay` worker.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayStage {
    Idle = 0,
    WaitFlightFence = 1,
    FetchBuild = 2,
    FetchWaitCopy = 3,
    FetchWaitDirect = 4,
    LandingMerge = 5,
    LandingLock = 6,
}

impl RelayStage {
    pub(crate) fn name(raw: u32) -> &'static str {
        match raw {
            0 => "Idle",
            1 => "WaitFlightFence",
            2 => "FetchBuild",
            3 => "FetchWaitCopy",
            4 => "FetchWaitDirect",
            5 => "LandingMerge",
            6 => "LandingLock",
            _ => "Unknown",
        }
    }
}

static PRESENT: LaneTracker = LaneTracker::new();
static SUBMIT: LaneTracker = LaneTracker::new();
static SEND: LaneTracker = LaneTracker::new();
static RELAY: LaneTracker = LaneTracker::new();

static PRESENT_COUNT: AtomicU64 = AtomicU64::new(0);
static FLIGHTS_IN_AIR: AtomicUsize = AtomicUsize::new(0);
static DIRECT_FENCE_SENT: AtomicU64 = AtomicU64::new(0);
static RELAY_FETCH_SENT: AtomicU64 = AtomicU64::new(0);
static RELAY_FETCH_DONE: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn set_present(stage: PresentStage) {
    PRESENT.set(stage as u32);
}

#[inline]
pub(crate) fn set_submit(stage: SubmitStage) {
    SUBMIT.set(stage as u32);
}

#[inline]
pub(crate) fn set_send(stage: SendStage) {
    SEND.set(stage as u32);
}

#[inline]
pub(crate) fn set_relay(stage: RelayStage) {
    RELAY.set(stage as u32);
}

#[inline]
pub(crate) fn note_present() {
    PRESENT_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn set_flights_in_air(n: usize) {
    FLIGHTS_IN_AIR.store(n, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_direct_fence_sent(v: u64) {
    DIRECT_FENCE_SENT.fetch_max(v, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_relay_fetch_sent(v: u64) {
    RELAY_FETCH_SENT.fetch_max(v, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_relay_fetch_done(v: u64) {
    RELAY_FETCH_DONE.fetch_max(v, Ordering::Relaxed);
}

/// Pure state machine for the 15 s stall detector, separated for unit testing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WatchdogState {
    last_present: u64,
    last_change_ms: u64,
    last_warn_ms: u64,
}

impl WatchdogState {
    /// Advances the watchdog by one poll at `now_ms` with observed
    /// `present_count`. Returns `Some(stalled_ms)` when a stall warning should
    /// be emitted (`present_count > 0`, unchanged for `>= STALL_WARN_MS`, and
    /// at least `STALL_WARN_MS` since the previous warning).
    pub(crate) fn poll(&mut self, now_ms: u64, present_count: u64) -> Option<u64> {
        if present_count == 0 {
            self.last_present = 0;
            self.last_change_ms = now_ms;
            self.last_warn_ms = 0;
            return None;
        }
        if present_count != self.last_present {
            self.last_present = present_count;
            self.last_change_ms = now_ms;
            self.last_warn_ms = 0;
            return None;
        }
        let stalled_ms = now_ms.saturating_sub(self.last_change_ms);
        if stalled_ms < STALL_WARN_MS {
            return None;
        }
        if self.last_warn_ms != 0 && now_ms.saturating_sub(self.last_warn_ms) < STALL_WARN_MS {
            return None;
        }
        self.last_warn_ms = now_ms;
        Some(stalled_ms)
    }
}

fn recording_active() -> bool {
    std::env::var("VICTORY_RECORD")
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty() && trimmed != "0"
        })
}

/// Starts the single background `victory-hang-watch` thread once.
/// Skipped when `VICTORY_RECORD` is active.
pub(crate) fn ensure_started() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if recording_active() {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("victory-hang-watch".into())
            .spawn(watchdog_loop);
    });
}

fn watchdog_loop() {
    let mut state = WatchdogState::default();
    loop {
        std::thread::sleep(Duration::from_secs(POLL_INTERVAL_SECS));
        let now = crate::host::now_ms();
        let presents = PRESENT_COUNT.load(Ordering::Relaxed);
        let Some(stalled_ms) = state.poll(now, presents) else {
            continue;
        };
        emit_stall_report(now, stalled_ms, presents);
    }
}

fn emit_stall_report(now_ms: u64, stalled_ms: u64, present_count: u64) {
    let (p_stage, p_ms, p_tid) = PRESENT.snapshot(now_ms);
    let (s_stage, s_ms, s_tid) = SUBMIT.snapshot(now_ms);
    let (e_stage, e_ms, e_tid) = SEND.snapshot(now_ms);
    let (r_stage, r_ms, r_tid) = RELAY.snapshot(now_ms);
    let behind_len = crate::queue::queued();
    let flights_in_air = FLIGHTS_IN_AIR.load(Ordering::Relaxed);
    let direct_sent = DIRECT_FENCE_SENT.load(Ordering::Relaxed);
    let relay_sent = RELAY_FETCH_SENT.load(Ordering::Relaxed);
    let relay_done = RELAY_FETCH_DONE.load(Ordering::Relaxed);
    let (removed_hr, direct_done, compute_done, compute_sent) = crate::host::hang_watch_gpu_snapshot();

    tracing::warn!(
        target: "victory_gpu::hang_watch",
        stalled_s = stalled_ms / 1000,
        present_count,
        device_removed = format_args!("{:#010x}", removed_hr as u32),
        behind_len,
        flights_in_air,
        direct_fence = format_args!("{direct_done}/{direct_sent}"),
        compute_fence = format_args!("{compute_done}/{compute_sent}"),
        relay_fetch = format_args!("{relay_done}/{relay_sent}"),
        present = format_args!("{} ({}ms, tid={})", PresentStage::name(p_stage), p_ms, p_tid),
        submit = format_args!("{} ({}ms, tid={})", SubmitStage::name(s_stage), s_ms, s_tid),
        send = format_args!("{} ({}ms, tid={})", SendStage::name(e_stage), e_ms, e_tid),
        relay = format_args!("{} ({}ms, tid={})", RelayStage::name(r_stage), r_ms, r_tid),
        "no present completed for >=15s (possible deadlock or hang)"
    );
}

#[cfg(test)]
#[path = "../tests/unit/hang_watch.rs"]
mod tests;
