//! What the card's time goes to, by kind of list, in every run.
//!
//! The card's clock (`crate::host`) says how long the card had work of
//! ours, not which work. The timing run (`VICTORY_GPU_TIMING`) names every
//! title command but sends each list on its own, which changes the frame,
//! and it never timed the lists the layer adds for itself: the one that
//! brings copies in the card's memory up to date and hashes their pieces
//! again, and the one that compares pieces after a submission's lists.
//! Run 187's table left 64 ms a frame of card time unexplained beside
//! them (40 ms by the count outside timing runs); with draw windows off
//! the card is the frame's limit (run 225: 85 to 98 % busy), so that sum
//! decides what is worth changing.
//!
//! Here each recorded list or span gets a begin and an end timestamp pair
//! resolved into a per-queue read-back buffer (`DIRECT` and `COMPUTE` have
//! separate query heaps, read-back buffers, frequencies, and GPU-to-QPC
//! calibrations). Submission uses a two-phase protocol:
//! [`prepare_submit`] detaches recording ownership **before**
//! `ExecuteCommandLists` and `Signal`, and [`PendingSubmit::commit`]
//! publishes retirement only after `Signal` succeeds. Each slot carries a
//! `recording_pinned` flag and per-execution `inflight_execs` reference count:
//! a slot is NEVER returned to `SLOT_FREE` until both its recording generation
//! has ended ([`cancel_list`] on reset, pool return, or drop) AND every
//! independent fence (internal or external) executing that recording has
//! completed. Unended or queue-mismatched executed spans stay quarantined
//! until their executing GPU fence completes.
//!
//! Cross-queue overlap and wall union retain QPC-calibrated intervals across
//! polls and aggregate only up to the common completion watermark
//! `min(direct_done_ns, compute_done_ns)` (never mixing raw ticks with
//! QPC-relative timelines), marking uncalibrated dual-queue clocks or
//! overflow flushes as unavailable (`None`) rather than fabricating values.
//!
//! On by default in every build, diagnostics or not; `VICTORY_CARD_METER=0`
//! turns it off. `VICTORY_CARD_METER_PIPELINES=1` expands per-queue pool
//! capacity from 32,768 to 262,144 pairs (falling back to 32,768 on
//! allocation failure) and enables bind-to-next-bind pipeline timing plus
//! separate named GPU spans (never double-counted into pipeline or list totals).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU32, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Mutex, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

/// Which host command queue a timestamp query pool and fence belong to.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueueKind {
    Direct = 0,
    Compute = 1,
}

impl QueueKind {
    #[inline]
    fn from_list(list: &ID3D12GraphicsCommandList) -> Self {
        // SAFETY: `list` is a live D3D12 command list.
        if unsafe { list.GetType() } == D3D12_COMMAND_LIST_TYPE_COMPUTE {
            QueueKind::Compute
        } else {
            QueueKind::Direct
        }
    }
}

/// What a timed list or span is.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Ours: changed bytes go up to copies in the card's memory and their
    /// pieces are hashed again (`Host::card_before`).
    Sync = 0,
    /// Ours: the compare of the pieces a submission's shaders may have
    /// written, and the fetch of the flagged ones inside the flight.
    Check = 1,
    /// Every other host list: the title's own, our present copies.
    Lists = 2,
    /// Inside one of those: from where a pipeline is bound to where the
    /// next one is, or the list ends ([`begin_named`]).
    Pipeline = 3,
    /// Guest compute command lists running on the host `COMPUTE` queue
    /// (`VICTORY_ASYNC_COMPUTE=1`).
    ComputeLists = 4,
    /// Explicit named GPU span (`NamedSpanGuard`), reported separately from
    /// bind-to-next-bind `Pipeline` totals and never double-counted.
    NamedSpan = 5,
}

impl Kind {
    fn from_u8(v: u8) -> Kind {
        match v {
            0 => Kind::Sync,
            1 => Kind::Check,
            2 => Kind::Lists,
            3 => Kind::Pipeline,
            4 => Kind::ComputeLists,
            _ => Kind::NamedSpan,
        }
    }
}

/// Since the last frame-rate line: microseconds and lists of ours that bring
/// the card's copies up to date (sync), of ours that compare (check), of
/// every other host list (direct), of async compute lists, plus overlap/wall
/// union microseconds across direct and compute queues.
static TOTALS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
/// Set when dual-queue timeline data is uncalibrated or suffered a cap
/// overflow flush, so `line()` honestly reports `n/a` and returns `None`.
static WALL_UNRELIABLE: AtomicBool = AtomicBool::new(false);
/// Set whenever dual-queue calibrated timeline data drained in this reporting
/// period (even if no brand-new compute list retired during the exact same
/// 1-second slice as the watermark drain).
static WALL_DUAL_DRAINED: AtomicBool = AtomicBool::new(false);
/// Set whenever spans entered `CrossQueueTimeline` while waiting for the common
/// completion watermark (`drained_any == false`), preventing `line()` from
/// falling back to `lists_ms + sync_ms + check_ms` and double-counting those
/// same Direct spans once the watermark later drains (`P1-03`).
static WALL_DUAL_PENDING: AtomicBool = AtomicBool::new(false);

/// Never-reset cumulative microseconds spent on the GPU inside our transfer/sync
/// lists (`Kind::Sync` + `Kind::Check`) for the 2 Hz HUD.
static HUD_XFER_CARD_US: AtomicU64 = AtomicU64::new(0);

/// Returns cumulative GPU microseconds spent in host transfer (`Sync` + `Check`) lists.
pub(crate) fn hud_xfer_card_us() -> u64 {
    HUD_XFER_CARD_US.load(Relaxed)
}

/// Diagnostic retirement counters across all queues:
/// `[0]` dropped spans (slot pool exhausted),
/// `[1]` abandoned spans (unsubmitted cancel, unended, queue-mismatched, or failed `Signal`).
/// `unresolved_backlog` is derived directly from `SlotPoolCore::unresolved_backlog`
/// across both pools so duplicate counters can never drift or underflow.
static METER_HEALTH: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
const H_DROPPED: usize = 0;
const H_ABANDONED: usize = 1;

/// `clear_uav_host` counts when `pipelines()` is enabled:
/// `[0]` attempted, `[1]` skipped, `[2]` executed.
static CLEAR_UAV_COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[inline]
pub(crate) fn note_clear_uav_attempted() {
    if pipelines() {
        CLEAR_UAV_COUNTS[0].fetch_add(1, Relaxed);
    }
}

#[inline]
pub(crate) fn note_clear_uav_skipped() {
    if pipelines() {
        CLEAR_UAV_COUNTS[1].fetch_add(1, Relaxed);
    }
}

#[inline]
pub(crate) fn note_clear_uav_executed() {
    if pipelines() {
        CLEAR_UAV_COUNTS[2].fetch_add(1, Relaxed);
    }
}

fn unresolved_backlog_now() -> u64 {
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return 0;
    };
    res.direct.core.unresolved_backlog.load(Relaxed)
        + res
            .compute
            .as_ref()
            .map_or(0, |cp| cp.core.unresolved_backlog.load(Relaxed))
}

/// Returns `(dropped_spans, abandoned_spans, unresolved_backlog)`.
#[allow(dead_code)]
pub(crate) fn health_counts() -> (u64, u64, u64) {
    (
        METER_HEALTH[H_DROPPED].load(Relaxed),
        METER_HEALTH[H_ABANDONED].load(Relaxed),
        unresolved_backlog_now(),
    )
}

/// Default pair capacity per queue when `pipelines()` is off.
const BASE_PAIRS: u32 = 32_768;
/// Expanded pair capacity per queue when `pipelines()` is on (automatically
/// falls back to [`BASE_PAIRS`] if D3D12 allocation fails).
const PIPELINES_PAIRS: u32 = 262_144;
/// Maximum linear-probe attempts when claiming a free slot in a pool.
const ALLOC_PROBE_LIMIT: u32 = 64;

/// Single-source capacity derivation for a queue's query heap, readback buffer,
/// slot ring, and `seen` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PoolCapacity {
    pairs: u32,
    query_count: u32,
    readback_bytes: u64,
}

impl PoolCapacity {
    const fn from_pairs(pairs: u32) -> Self {
        Self {
            pairs,
            query_count: pairs * 2,
            readback_bytes: (pairs as u64) * 16,
        }
    }

    const fn desired(pipelines_enabled: bool) -> Self {
        Self::from_pairs(if pipelines_enabled { PIPELINES_PAIRS } else { BASE_PAIRS })
    }

    const fn fallback() -> Self {
        Self::from_pairs(BASE_PAIRS)
    }
}

/// Bit 31 of `Span(u32)` identifies the `COMPUTE` queue pool (`0` = `DIRECT`).
const SPAN_COMPUTE_BIT: u32 = 0x8000_0000;
const SPAN_INDEX_MASK: u32 = 0x7FFF_FFFF;

/// A pair being recorded: encodes `(QueueKind, pair_index)` together with the
/// monotonic allocation `generation: u64` (`0` for `Span::NONE`) so stale
/// `end()` calls after cancellation/reallocation can never mutate a reused
/// slot's state or `name_id` (`P0-01`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    raw: u32,
    generation: u64,
}

impl Span {
    pub(crate) const NONE: Span = Span {
        raw: u32::MAX,
        generation: 0,
    };

    #[inline]
    fn encode(queue: QueueKind, pair: u32, generation: u64) -> Self {
        debug_assert!(pair < SPAN_INDEX_MASK);
        let bit = match queue {
            QueueKind::Direct => 0,
            QueueKind::Compute => SPAN_COMPUTE_BIT,
        };
        Span {
            raw: bit | (pair & SPAN_INDEX_MASK),
            generation,
        }
    }

    #[inline]
    fn decode_raw(raw: u32) -> Option<(QueueKind, u32)> {
        if raw == u32::MAX {
            return None;
        }
        let queue = if (raw & SPAN_COMPUTE_BIT) != 0 {
            QueueKind::Compute
        } else {
            QueueKind::Direct
        };
        Some((queue, raw & SPAN_INDEX_MASK))
    }

    #[inline]
    fn decode(self) -> Option<(QueueKind, u32, u64)> {
        let (queue, pair) = Self::decode_raw(self.raw)?;
        Some((queue, pair, self.generation))
    }

    #[inline]
    pub(crate) fn is_none(self) -> bool {
        self.raw == u32::MAX
    }

    /// Raw queue+index token (for internal `ListTracker` keying).
    #[inline]
    pub(crate) fn raw(self) -> u32 {
        self.raw
    }
}

/// Slot lifecycle states for recording-pinned two-phase GPU fence retirement.
const SLOT_FREE: u8 = 0;
const SLOT_RECORDING: u8 = 1;
const SLOT_ENDED: u8 = 2;
const SLOT_PREPARED: u8 = 3;
const SLOT_SUBMITTED: u8 = 4;
/// Permanently quarantined slot (e.g. `ExecuteCommandLists` ran but `Signal`
/// failed so no GPU completion fence proves the GPU stopped writing this slot).
const SLOT_QUARANTINED: u8 = 5;
/// All executions submitted so far have retired, but the owning command list's
/// recording generation has NOT ended yet (`recording_pinned == true`), so the
/// slot stays pinned against reallocation in case the list is resubmitted
/// (`P0-01`). Once `end_recording` clears `recording_pinned`, `SLOT_PINNED`
/// transitions to `SLOT_FREE`.
const SLOT_PINNED: u8 = 6;
/// Transient state while `retire_pair_slice` reads the readback timestamps
/// outside the per-slot shard lock (`P0-01`: prevents concurrent `alloc` or
/// `unpin_executed` from reusing the slot before `read_pair` finishes).
const SLOT_RETIRING: u8 = 7;

const SLOT_LOCK_SHARDS: usize = 64;

struct Slot {
    state: AtomicU8,
    kind: AtomicU8,
    /// True while the owning command list recording generation is still alive
    /// (until `cancel_list` / reset / pool-return / drop ends the generation).
    recording_pinned: AtomicBool,
    /// Whether this slot's GPU readback timestamps are valid to accumulate
    /// (`false` for unended or queue-mismatched spans quarantined until fence).
    valid: AtomicBool,
    /// Whether this slot is currently counted in `SlotPoolCore::unresolved_backlog`.
    counted_in_backlog: AtomicBool,
    /// Number of in-flight executions (across ANY independent internal or
    /// external fences) currently referencing this slot (`P1-01c`: each
    /// execution retires against its own fence without cross-fence `fetch_max`).
    inflight_execs: AtomicU32,
    /// Interned name ID (`u32::MAX` = none).
    name_id: AtomicU32,
    /// Monotonic allocation generation stamped on every `alloc()` and validated
    /// on every subsequent mutation (`prepare_pair`, `retire_pair_slice`,
    /// `cancel_unsubmitted`, `unpin_executed`, etc.) under `slot_locks` to
    /// eliminate ABA races (`P0-01`).
    generation: AtomicU64,
}

impl Slot {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(SLOT_FREE),
            kind: AtomicU8::new(0),
            recording_pinned: AtomicBool::new(false),
            valid: AtomicBool::new(false),
            counted_in_backlog: AtomicBool::new(false),
            inflight_execs: AtomicU32::new(0),
            name_id: AtomicU32::new(u32::MAX),
            generation: AtomicU64::new(0),
        }
    }
}

/// One submitted batch on a queue's own fence: `(pair, slot_gen)` entries in
/// this pool plus any foreign-queue mismatched `(queue, pair, slot_gen)`
/// entries quarantined until this queue's fence completes.
struct SubmittedBatch {
    fence_value: u64,
    pairs: Vec<(u32, u64)>,
    foreign_quarantine: Vec<(QueueKind, u32, u64)>,
}

/// One probe-only submission bound to an external caller `ID3D12Fence`
/// (`Host::execute_unwaited`, `P1-01c`).
struct ExternalSubmittedBatch {
    fence: ID3D12Fence,
    fence_value: u64,
    pairs: Vec<(u32, u64)>,
    foreign_quarantine: Vec<(QueueKind, u32, u64)>,
}

/// Generation-checked slot-pool + recording-pinned two-phase fence-retirement
/// state machine (shared by production `QueuePool` and deterministic unit tests).
struct SlotPoolCore {
    cap: PoolCapacity,
    slots: Box<[Slot]>,
    slot_locks: [Mutex<()>; SLOT_LOCK_SHARDS],
    next_slot_gen: AtomicU64,
    cursor: AtomicU32,
    submitted: Mutex<VecDeque<SubmittedBatch>>,
    dropped: AtomicU64,
    abandoned: AtomicU64,
    unresolved_backlog: AtomicU64,
}

impl SlotPoolCore {
    fn new(cap: PoolCapacity) -> Self {
        let slots: Box<[Slot]> = (0..cap.pairs).map(|_| Slot::new()).collect();
        Self {
            cap,
            slots,
            slot_locks: [const { Mutex::new(()) }; SLOT_LOCK_SHARDS],
            next_slot_gen: AtomicU64::new(1),
            cursor: AtomicU32::new(0),
            submitted: Mutex::new(VecDeque::new()),
            dropped: AtomicU64::new(0),
            abandoned: AtomicU64::new(0),
            unresolved_backlog: AtomicU64::new(0),
        }
    }

    #[inline]
    fn slot_lock(&self, pair: u32) -> &Mutex<()> {
        &self.slot_locks[(pair as usize) & (SLOT_LOCK_SHARDS - 1)]
    }

    /// Clears all slot metadata strictly **before** publishing `SLOT_FREE`
    /// while holding `self.slot_lock(pair)` (`P0-01`: prevents a racing
    /// `alloc()` from seeing its freshly written metadata overwritten).
    #[inline]
    fn free_slot_locked(slot: &Slot) {
        slot.recording_pinned.store(false, Relaxed);
        slot.valid.store(false, Relaxed);
        slot.counted_in_backlog.store(false, Relaxed);
        slot.inflight_execs.store(0, Relaxed);
        slot.name_id.store(u32::MAX, Relaxed);
        slot.kind.store(0, Relaxed);
        slot.state.store(SLOT_FREE, Release);
    }

    /// Claims a `FREE` slot, stamping a fresh monotonic `slot_gen` and
    /// transitioning it to `RECORDING` with `recording_pinned = true`.
    fn alloc(&self, kind: Kind, name_id: u32) -> Option<(u32, u64)> {
        let cap = self.cap.pairs;
        if cap == 0 {
            self.dropped.fetch_add(1, Relaxed);
            return None;
        }
        let start = self.cursor.fetch_add(1, Relaxed);
        let probes = ALLOC_PROBE_LIMIT.min(cap);
        for offset in 0..probes {
            let pair = start.wrapping_add(offset) % cap;
            let slot = &self.slots[pair as usize];
            if slot.state.load(Acquire) != SLOT_FREE {
                continue;
            }
            let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
            if slot.state.load(Relaxed) != SLOT_FREE {
                continue;
            }
            let slot_gen = self.next_slot_gen.fetch_add(1, Relaxed);
            slot.generation.store(slot_gen, Relaxed);
            slot.kind.store(kind as u8, Relaxed);
            slot.recording_pinned.store(true, Relaxed);
            slot.valid.store(false, Relaxed);
            slot.counted_in_backlog.store(false, Relaxed);
            slot.inflight_execs.store(0, Relaxed);
            slot.name_id.store(name_id, Relaxed);
            slot.state.store(SLOT_RECORDING, Release);
            return Some((pair, slot_gen));
        }
        self.dropped.fetch_add(1, Relaxed);
        None
    }

    /// Transitions a `RECORDING` slot to `ENDED` (after `ResolveQueryData`),
    /// validating `slot.generation == expected_gen` under the slot shard lock
    /// so a stale `end()` after cancellation/reallocation never mutates a
    /// reused slot's `name_id` or `state` (`P0-01`).
    fn mark_ended(&self, pair: u32, expected_gen: u64, name_id: Option<u32>) -> bool {
        let Some(slot) = self.slots.get(pair as usize) else {
            return false;
        };
        let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
        if slot.generation.load(Acquire) != expected_gen
            || slot.state.load(Relaxed) != SLOT_RECORDING
        {
            return false;
        }
        if let Some(id) = name_id {
            slot.name_id.store(id, Relaxed);
        }
        slot.state.store(SLOT_ENDED, Release);
        true
    }

    /// Phase 1 (called strictly BEFORE `ExecuteCommandLists`): validates
    /// `slot.generation == expected_gen` and transitions `ENDED`/`RECORDING`
    /// into `PREPARED`, re-arms `SLOT_PINNED` on resubmission, or increments
    /// `inflight_execs` for an overlapping repeated execution.
    /// Returns `(prepared_ok, abandoned_delta)`.
    fn prepare_pair(&self, pair: u32, expected_gen: u64, queue_matches: bool) -> (bool, u64) {
        let Some(slot) = self.slots.get(pair as usize) else {
            return (false, 0);
        };
        loop {
            let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation.load(Relaxed) != expected_gen {
                return (false, 0);
            }
            match slot.state.load(Relaxed) {
                SLOT_RETIRING => {
                    drop(_g);
                    std::hint::spin_loop();
                }
                SLOT_ENDED => {
                    slot.state.store(SLOT_PREPARED, Release);
                    slot.inflight_execs.store(1, Relaxed);
                    slot.valid.store(queue_matches, Relaxed);
                    let ab = u64::from(!queue_matches);
                    if ab > 0 {
                        self.abandoned.fetch_add(ab, Relaxed);
                    }
                    return (true, ab);
                }
                SLOT_RECORDING => {
                    // `begin` without `end` before execution: GPU will still execute
                    // the initial `EndQuery`, so quarantine until GPU fence completes.
                    slot.state.store(SLOT_PREPARED, Release);
                    slot.inflight_execs.store(1, Relaxed);
                    slot.valid.store(false, Relaxed);
                    self.abandoned.fetch_add(1, Relaxed);
                    return (true, 1);
                }
                SLOT_PINNED => {
                    // Previous execution of this SAME still-pinned recording
                    // already retired; resubmitting it now re-arms the slot cleanly.
                    slot.state.store(SLOT_PREPARED, Release);
                    slot.inflight_execs.store(1, Relaxed);
                    if !queue_matches {
                        slot.valid.store(false, Relaxed);
                        self.abandoned.fetch_add(1, Relaxed);
                        return (true, 1);
                    }
                    return (true, 0);
                }
                SLOT_PREPARED | SLOT_SUBMITTED => {
                    let cur = slot.inflight_execs.load(Relaxed);
                    slot.inflight_execs.store(cur.saturating_add(1), Relaxed);
                    if !queue_matches {
                        slot.valid.store(false, Relaxed);
                        self.abandoned.fetch_add(1, Relaxed);
                        return (true, 1);
                    }
                    return (true, 0);
                }
                _ => return (false, 0),
            }
        }
    }

    /// Marks prepared pairs as `SUBMITTED` and increments `unresolved_backlog`
    /// once per unique in-flight slot (shared by internal and external fences).
    fn activate_committed_pairs(&self, pairs: Vec<(u32, u64)>) -> Vec<(u32, u64)> {
        let mut live = Vec::with_capacity(pairs.len());
        for (pair, expected_gen) in pairs {
            let Some(slot) = self.slots.get(pair as usize) else {
                continue;
            };
            let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation.load(Relaxed) != expected_gen {
                continue;
            }
            let st = slot.state.load(Relaxed);
            if st == SLOT_QUARANTINED || st == SLOT_FREE {
                continue;
            }
            if st == SLOT_PREPARED {
                slot.state.store(SLOT_SUBMITTED, Release);
            }
            if !slot.counted_in_backlog.swap(true, Relaxed) {
                self.unresolved_backlog.fetch_add(1, Relaxed);
            }
            live.push((pair, expected_gen));
        }
        live
    }

    /// Phase 2 (called ONLY after `Signal(fence, fence_value)` returns `Ok`):
    /// binds prepared pairs to this queue's `fence_value` and publishes them.
    fn commit_prepared(
        &self,
        pairs: Vec<(u32, u64)>,
        foreign_quarantine: Vec<(QueueKind, u32, u64)>,
        fence_value: u64,
    ) {
        let live = self.activate_committed_pairs(pairs);
        if !live.is_empty() || !foreign_quarantine.is_empty() {
            let mut q = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(SubmittedBatch {
                fence_value,
                pairs: live,
                foreign_quarantine,
            });
        }
    }

    /// Marks prepared pairs as permanently quarantined after `ExecuteCommandLists`
    /// ran and `Signal` failed (no completion fence exists to prove the GPU is done).
    fn quarantine_after_failed_signal(&self, pairs: &[(u32, u64)]) -> u64 {
        let mut abandoned = 0u64;
        for &(pair, expected_gen) in pairs {
            let Some(slot) = self.slots.get(pair as usize) else {
                continue;
            };
            let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation.load(Relaxed) != expected_gen {
                continue;
            }
            let prev = slot.state.load(Relaxed);
            if prev != SLOT_QUARANTINED && prev != SLOT_FREE {
                slot.valid.store(false, Relaxed);
                slot.state.store(SLOT_QUARANTINED, Release);
                if slot.counted_in_backlog.swap(false, Relaxed) {
                    self.unresolved_backlog.fetch_sub(1, Relaxed);
                }
                abandoned += 1;
            }
        }
        if abandoned > 0 {
            self.abandoned.fetch_add(abandoned, Relaxed);
        }
        abandoned
    }

    /// Releases a single quarantined foreign-queue pair once its executing GPU
    /// fence has completed (generation-checked, respecting `recording_pinned`).
    fn release_quarantined_on_fence(&self, pair: u32, expected_gen: u64) {
        let Some(slot) = self.slots.get(pair as usize) else {
            return;
        };
        let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
        if slot.generation.load(Relaxed) != expected_gen {
            return;
        }
        let prev = slot.inflight_execs.load(Relaxed);
        if prev > 1 {
            slot.inflight_execs.store(prev - 1, Relaxed);
            return;
        }
        slot.inflight_execs.store(0, Relaxed);
        if slot.counted_in_backlog.swap(false, Relaxed) {
            self.unresolved_backlog.fetch_sub(1, Relaxed);
        }
        slot.valid.store(false, Relaxed);
        if slot.recording_pinned.load(Relaxed) {
            slot.state.store(SLOT_PINNED, Release);
        } else {
            Self::free_slot_locked(slot);
        }
    }

    /// Cancels unsubmitted spans of an ended recording generation immediately
    /// (generation-checked; clears all metadata strictly before `SLOT_FREE`).
    fn cancel_unsubmitted(&self, pairs: &[(u32, u64)]) -> u64 {
        let mut cancelled = 0u64;
        for &(pair, expected_gen) in pairs {
            let Some(slot) = self.slots.get(pair as usize) else {
                continue;
            };
            let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation.load(Relaxed) != expected_gen {
                continue;
            }
            slot.recording_pinned.store(false, Relaxed);
            let st = slot.state.load(Relaxed);
            if st == SLOT_RECORDING || st == SLOT_ENDED {
                Self::free_slot_locked(slot);
                cancelled += 1;
            }
        }
        if cancelled > 0 {
            self.abandoned.fetch_add(cancelled, Relaxed);
        }
        cancelled
    }

    /// Clears `recording_pinned` on already-executed spans of an ended recording
    /// generation (generation-checked to eliminate ABA). Any span already in
    /// `SLOT_PINNED` has its metadata cleared strictly before transitioning to
    /// `SLOT_FREE`; any span still in flight or `SLOT_RETIRING` will be freed
    /// when its final fence retirement finishes.
    fn unpin_executed(&self, pairs: &[(u32, u64)]) -> u64 {
        let mut freed = 0u64;
        for &(pair, expected_gen) in pairs {
            let Some(slot) = self.slots.get(pair as usize) else {
                continue;
            };
            let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
            if slot.generation.load(Relaxed) != expected_gen {
                continue;
            }
            slot.recording_pinned.store(false, Relaxed);
            if slot.state.load(Relaxed) == SLOT_PINNED {
                Self::free_slot_locked(slot);
                freed += 1;
            }
        }
        freed
    }

    /// Retires one completed execution's pairs (whose own internal or external
    /// GPU fence has completed). Decrements `inflight_execs`; when it hits `0`,
    /// holds `SLOT_RETIRING` while reading timing (if `valid`), then moves to
    /// `SLOT_PINNED` if still pinned or clears all metadata strictly before
    /// publishing `SLOT_FREE`.
    fn retire_pair_slice(
        &self,
        pairs: &[(u32, u64)],
        on_valid_retired: &mut impl FnMut(u32, Kind, u32),
    ) -> u64 {
        let mut retired = 0u64;
        for &(pair, expected_gen) in pairs {
            let Some(slot) = self.slots.get(pair as usize) else {
                continue;
            };
            let ready_info = {
                let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
                if slot.generation.load(Relaxed) != expected_gen {
                    continue;
                }
                let st = slot.state.load(Relaxed);
                if st != SLOT_SUBMITTED && st != SLOT_PREPARED {
                    continue;
                }
                let prev_execs = slot.inflight_execs.load(Relaxed);
                if prev_execs > 1 {
                    slot.inflight_execs.store(prev_execs - 1, Relaxed);
                    continue;
                }
                slot.inflight_execs.store(0, Relaxed);
                if slot.counted_in_backlog.swap(false, Relaxed) {
                    self.unresolved_backlog.fetch_sub(1, Relaxed);
                }
                let valid = slot.valid.load(Relaxed);
                let kind = Kind::from_u8(slot.kind.load(Relaxed));
                let name_id = slot.name_id.load(Relaxed);
                if valid {
                    slot.state.store(SLOT_RETIRING, Release);
                    Some((kind, name_id))
                } else {
                    if slot.recording_pinned.load(Relaxed) {
                        slot.state.store(SLOT_PINNED, Release);
                    } else {
                        Self::free_slot_locked(slot);
                    }
                    None
                }
            };
            if let Some((kind, name_id)) = ready_info {
                on_valid_retired(pair, kind, name_id);
                let _g = self.slot_lock(pair).lock().unwrap_or_else(|e| e.into_inner());
                if slot.generation.load(Relaxed) == expected_gen
                    && slot.state.load(Relaxed) == SLOT_RETIRING
                {
                    if slot.recording_pinned.load(Relaxed) {
                        slot.state.store(SLOT_PINNED, Release);
                    } else {
                        Self::free_slot_locked(slot);
                    }
                }
            }
            retired += 1;
        }
        retired
    }

    /// Drains all submitted batches whose `fence_value <= completed_fence`
    /// (never draining anything if `completed_fence == u64::MAX`, which signals
    /// D3D12 device removal). Invokes `on_valid_retired` for valid retired slots
    /// and `on_foreign_release` for quarantined foreign-queue pairs.
    fn retire_completed(
        &self,
        completed_fence: u64,
        mut on_valid_retired: impl FnMut(u32, Kind, u32),
        mut on_foreign_release: impl FnMut(QueueKind, u32, u64),
    ) -> u64 {
        if completed_fence == u64::MAX {
            return 0;
        }
        let mut ready_batches: Vec<SubmittedBatch> = Vec::new();
        {
            let mut q = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(front) = q.front() {
                if front.fence_value <= completed_fence {
                    if let Some(batch) = q.pop_front() {
                        ready_batches.push(batch);
                    }
                } else {
                    break;
                }
            }
            if !q.is_empty() && q.iter().any(|b| b.fence_value <= completed_fence) {
                let mut kept = VecDeque::with_capacity(q.len());
                while let Some(batch) = q.pop_front() {
                    if batch.fence_value <= completed_fence {
                        ready_batches.push(batch);
                    } else {
                        kept.push_back(batch);
                    }
                }
                *q = kept;
            }
        }
        let mut retired = 0u64;
        for batch in ready_batches {
            retired += self.retire_pair_slice(&batch.pairs, &mut on_valid_retired);
            for (fq, fp, fg) in batch.foreign_quarantine {
                on_foreign_release(fq, fp, fg);
            }
        }
        retired
    }
}

/// Pure per-list recording ownership table (shared by production
/// `LIST_TRACKER` and deterministic split-send / replay unit tests).
struct ListRecording {
    generation: u64,
    /// `(span_raw, slot_gen)` recorded in the current generation that have not
    /// yet been prepared for execution.
    unsubmitted: Vec<(u32, u64)>,
    /// `(span_raw, slot_gen)` of this same un-reset generation that were already
    /// prepared for an execution (retained and pinned via `recording_pinned`
    /// until `end_recording` runs on reset, pool return, or drop).
    executed: Vec<(u32, u64)>,
}

struct ListTracker {
    next_gen: AtomicU64,
    shards: [Mutex<Option<HashMap<usize, ListRecording>>>; PENDING_SHARDS],
}

const PENDING_SHARDS: usize = 16;

impl ListTracker {
    const fn new() -> Self {
        Self {
            next_gen: AtomicU64::new(1),
            shards: [const { Mutex::new(None) }; PENDING_SHARDS],
        }
    }

    #[inline]
    fn shard(&self, list_key: usize) -> &Mutex<Option<HashMap<usize, ListRecording>>> {
        &self.shards[(list_key >> 6) & (PENDING_SHARDS - 1)]
    }

    fn track_span(&self, list_key: usize, span_raw: u32, slot_gen: u64) {
        let mut guard = self.shard(list_key).lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        let rec = map.entry(list_key).or_insert_with(|| ListRecording {
            generation: self.next_gen.fetch_add(1, Relaxed),
            unsubmitted: Vec::new(),
            executed: Vec::new(),
        });
        rec.unsubmitted.push((span_raw, slot_gen));
    }

    /// Detaches `(span_raw, slot_gen)` of `list_key` for execution **before**
    /// `ExecuteCommandLists`. Moves `unsubmitted` into `executed` (keeping
    /// `generation` intact for repeated executions of the same recording while
    /// preventing `end_recording` from cancelling already-prepared spans).
    fn detach_for_submit(&self, list_key: usize) -> Vec<(u32, u64)> {
        let mut guard = self.shard(list_key).lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = guard.as_mut().and_then(|m| m.get_mut(&list_key)) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(rec.unsubmitted.len() + rec.executed.len());
        out.extend_from_slice(&rec.executed);
        if !rec.unsubmitted.is_empty() {
            out.extend_from_slice(&rec.unsubmitted);
            rec.executed.append(&mut rec.unsubmitted);
        }
        out
    }

    /// Ends the current recording generation for `list_key`, returning
    /// `(unsubmitted_to_cancel, executed_to_unpin)`.
    fn end_recording(&self, list_key: usize) -> (Vec<(u32, u64)>, Vec<(u32, u64)>) {
        let mut guard = self.shard(list_key).lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut().and_then(|m| m.remove(&list_key)) {
            Some(rec) => {
                let _ = rec.generation;
                (rec.unsubmitted, rec.executed)
            }
            None => (Vec::new(), Vec::new()),
        }
    }
}

static LIST_TRACKER: ListTracker = ListTracker::new();

/// GPU-to-QPC calibration anchor for mapping a queue's timestamp ticks onto
/// a common nanosecond timeline (`host/stamps.rs`-style `GetClockCalibration`).
#[derive(Clone, Copy, Debug)]
struct ClockCalibration {
    gpu_ticks: u64,
    qpc_ticks: u64,
    gpu_freq: u64,
    qpc_freq: u64,
}

impl ClockCalibration {
    /// Converts a GPU timestamp tick on this queue into signed nanoseconds
    /// relative to `qpc_epoch`, using `i128` arithmetic to avoid overflow.
    fn to_rel_ns(self, tick: u64, qpc_epoch: u64) -> Option<i128> {
        if self.gpu_freq == 0 || self.qpc_freq == 0 {
            return None;
        }
        let qpc_base_ns =
            (self.qpc_ticks as i128 - qpc_epoch as i128) * 1_000_000_000i128 / self.qpc_freq as i128;
        let gpu_delta_ns =
            (tick as i128 - self.gpu_ticks as i128) * 1_000_000_000i128 / self.gpu_freq as i128;
        Some(qpc_base_ns + gpu_delta_ns)
    }
}

fn qpc_frequency() -> u64 {
    static FREQ: OnceLock<u64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: plain out-pointer query.
        let ok = unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
        if ok != 0 && f > 0 { f as u64 } else { 0 }
    })
}

/// Cross-poll QPC-calibrated dual-queue timeline aggregator (`P1-03`):
/// ONLY accepts intervals calibrated onto the common QPC-relative nanosecond
/// timeline (never mixes raw absolute GPU ticks into QPC-relative nanoseconds,
/// and never treats equal frequency without `GetClockCalibration` as calibrated).
/// Retains intervals across polls up to `min(direct_done_ns, compute_done_ns)`
/// and marks cap overflow flushes as unreliable.
struct CrossQueueTimeline {
    direct_ns: Vec<(i128, i128)>,
    compute_ns: Vec<(i128, i128)>,
    direct_done_ns: Option<i128>,
    compute_done_ns: Option<i128>,
}

const MAX_RETAINED_TIMELINE_SPANS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimelineDrain {
    overlap_us: u64,
    wall_us: u64,
    drained_any: bool,
    unreliable: bool,
}

#[derive(Clone, Copy, Debug)]
struct DualQueueClocks {
    direct_cal: Option<ClockCalibration>,
    compute_cal: Option<ClockCalibration>,
    qpc_epoch: u64,
}

impl CrossQueueTimeline {
    fn new() -> Self {
        Self {
            direct_ns: Vec::new(),
            compute_ns: Vec::new(),
            direct_done_ns: None,
            compute_done_ns: None,
        }
    }

    /// Converts and pushes Direct & Compute intervals strictly using valid
    /// `ClockCalibration` on BOTH queues. Returns `false` if calibration is
    /// unavailable (caller marks timeline unreliable without pushing raw ticks).
    fn push_calibrated(
        &mut self,
        direct_raw: &[(u64, u64)],
        compute_raw: &[(u64, u64)],
        clocks: DualQueueClocks,
    ) -> bool {
        let (Some(dc), Some(cc)) = (clocks.direct_cal, clocks.compute_cal) else {
            return false;
        };
        if dc.gpu_freq == 0 || dc.qpc_freq == 0 || cc.gpu_freq == 0 || cc.qpc_freq == 0 {
            return false;
        }
        for &(b, e) in direct_raw {
            if e > b
                && let (Some(bn), Some(en)) =
                    (dc.to_rel_ns(b, clocks.qpc_epoch), dc.to_rel_ns(e, clocks.qpc_epoch))
                && en > bn
            {
                self.direct_ns.push((bn, en));
                self.direct_done_ns = Some(self.direct_done_ns.map_or(en, |prev| prev.max(en)));
            }
        }
        for &(b, e) in compute_raw {
            if e > b
                && let (Some(bn), Some(en)) =
                    (cc.to_rel_ns(b, clocks.qpc_epoch), cc.to_rel_ns(e, clocks.qpc_epoch))
                && en > bn
            {
                self.compute_ns.push((bn, en));
                self.compute_done_ns = Some(self.compute_done_ns.map_or(en, |prev| prev.max(en)));
            }
        }
        true
    }

    /// Partitions retained calibrated intervals at the common completion
    /// watermark and returns drained `(overlap_us, wall_us)`. If the retained
    /// buffer overflows `MAX_RETAINED_TIMELINE_SPANS`, discards the stalled
    /// backlog and marks `unreliable = true` instead of emitting distorted data.
    fn drain_up_to_watermark(
        &mut self,
        direct_backlog: u64,
        compute_backlog: u64,
    ) -> TimelineDrain {
        if self.direct_ns.is_empty() && self.compute_ns.is_empty() {
            return TimelineDrain {
                overlap_us: 0,
                wall_us: 0,
                drained_any: false,
                unreliable: false,
            };
        }

        if self.direct_ns.len() + self.compute_ns.len() > MAX_RETAINED_TIMELINE_SPANS {
            self.direct_ns.clear();
            self.compute_ns.clear();
            return TimelineDrain {
                overlap_us: 0,
                wall_us: 0,
                drained_any: false,
                unreliable: true,
            };
        }

        let watermark = match (self.direct_done_ns, self.compute_done_ns) {
            (Some(d), Some(c)) => {
                if compute_backlog == 0 && self.compute_ns.is_empty() {
                    Some(d.max(c))
                } else if direct_backlog == 0 && self.direct_ns.is_empty() {
                    Some(c.max(d))
                } else {
                    Some(d.min(c))
                }
            }
            (Some(d), None) if compute_backlog == 0 => Some(d),
            (None, Some(c)) if direct_backlog == 0 => Some(c),
            _ => None,
        };

        let Some(wm) = watermark else {
            return TimelineDrain {
                overlap_us: 0,
                wall_us: 0,
                drained_any: false,
                unreliable: false,
            };
        };

        let (mut ready_d, keep_d) = split_at_watermark(std::mem::take(&mut self.direct_ns), wm);
        let (mut ready_c, keep_c) = split_at_watermark(std::mem::take(&mut self.compute_ns), wm);
        self.direct_ns = keep_d;
        self.compute_ns = keep_c;

        if ready_d.is_empty() && ready_c.is_empty() {
            return TimelineDrain {
                overlap_us: 0,
                wall_us: 0,
                drained_any: false,
                unreliable: false,
            };
        }

        let d_tot = union_i128(&mut ready_d);
        let c_tot = union_i128(&mut ready_c);
        ready_d.extend_from_slice(&ready_c);
        let w_tot = union_i128(&mut ready_d);
        let ov_tot = d_tot.saturating_add(c_tot).saturating_sub(w_tot);
        TimelineDrain {
            overlap_us: (ov_tot / 1_000).min(10_000_000) as u64,
            wall_us: (w_tot / 1_000).min(10_000_000) as u64,
            drained_any: true,
            unreliable: false,
        }
    }
}

fn split_at_watermark(spans: Vec<(i128, i128)>, watermark: i128) -> (Vec<(i128, i128)>, Vec<(i128, i128)>) {
    let mut ready = Vec::new();
    let mut keep = Vec::new();
    for (b, e) in spans {
        if e <= watermark {
            ready.push((b, e));
        } else if b >= watermark {
            keep.push((b, e));
        } else {
            ready.push((b, watermark));
            keep.push((watermark, e));
        }
    }
    (ready, keep)
}

/// One queue's independent D3D12 timestamp query heap, mapped readback buffer,
/// clock frequency/calibration, and fence-retired slot pool.
struct QueuePool {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// Persistent mapping of `back` (`cap.readback_bytes` bytes).
    mapped: usize,
    frequency: u64,
    calibration: Mutex<Option<ClockCalibration>>,
    core: SlotPoolCore,
    /// Rare probe-only submissions signalled on an external caller fence
    /// (`Host::execute_unwaited`). Empty during normal gameplay.
    external_submitted: Mutex<Vec<ExternalSubmittedBatch>>,
}

// SAFETY: D3D12 query heap & readback buffer are free-threaded for disjoint
// query indices; `mapped` is read only by `collect()` after GPU fence
// completion for that exact slot.
unsafe impl Send for QueuePool {}
// SAFETY: as above.
unsafe impl Sync for QueuePool {}

impl QueuePool {
    fn try_create(
        device: &ID3D12Device,
        frequency: u64,
        calibration: Option<ClockCalibration>,
        desired: PoolCapacity,
        label: &str,
    ) -> Option<Self> {
        let attempt = |cap: PoolCapacity| -> Option<Self> {
            let mut heap: Option<ID3D12QueryHeap> = None;
            let mut back: Option<ID3D12Resource> = None;
            let readback = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: cap.readback_bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            // SAFETY: plain object creation; the readback buffer stays mapped
            // for the lifetime of the process.
            unsafe {
                device
                    .CreateQueryHeap(
                        &D3D12_QUERY_HEAP_DESC {
                            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                            Count: cap.query_count,
                            NodeMask: 0,
                        },
                        &mut heap,
                    )
                    .ok()?;
                device
                    .CreateCommittedResource(
                        &readback,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut back,
                    )
                    .ok()?;
                let (heap, back) = (heap?, back?);
                let mut mapped = std::ptr::null_mut();
                back.Map(0, None, Some(&mut mapped)).ok()?;
                if mapped.is_null() {
                    return None;
                }
                Some(Self {
                    heap,
                    back,
                    mapped: mapped as usize,
                    frequency,
                    calibration: Mutex::new(calibration),
                    core: SlotPoolCore::new(cap),
                    external_submitted: Mutex::new(Vec::new()),
                })
            }
        };

        if let Some(pool) = attempt(desired) {
            return Some(pool);
        }
        if desired.pairs > BASE_PAIRS {
            let fallback = PoolCapacity::fallback();
            tracing::warn!(
                queue = label,
                requested_pairs = desired.pairs,
                fallback_pairs = fallback.pairs,
                "cardmeter: expanded timestamp query heap allocation failed; falling back to base capacity"
            );
            return attempt(fallback);
        }
        None
    }

    #[inline]
    fn read_pair(&self, pair: u32) -> (u64, u64) {
        // SAFETY: `pair < self.core.cap.pairs`, readback buffer holds
        // `cap.pairs * 2` `u64`s, and the GPU fence for this slot has completed.
        unsafe {
            let p = (self.mapped as *const u64).add(pair as usize * 2);
            (p.read_volatile(), p.add(1).read_volatile())
        }
    }

    fn commit_external(
        &self,
        fence: ID3D12Fence,
        fence_value: u64,
        pairs: Vec<(u32, u64)>,
        foreign_quarantine: Vec<(QueueKind, u32, u64)>,
    ) {
        let live = self.core.activate_committed_pairs(pairs);
        if !live.is_empty() || !foreign_quarantine.is_empty() {
            self.external_submitted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ExternalSubmittedBatch {
                    fence,
                    fence_value,
                    pairs: live,
                    foreign_quarantine,
                });
        }
    }

    fn retire_external(
        &self,
        mut on_valid_retired: impl FnMut(u32, Kind, u32),
        mut on_foreign_release: impl FnMut(QueueKind, u32, u64),
    ) {
        let mut ready: Vec<(Vec<(u32, u64)>, Vec<(QueueKind, u32, u64)>)> = Vec::new();
        {
            let mut ext = self
                .external_submitted
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if ext.is_empty() {
                return;
            }
            let mut i = 0;
            while i < ext.len() {
                // SAFETY: caller's live `ID3D12Fence` kept alive in `ext`.
                let done = unsafe { ext[i].fence.GetCompletedValue() };
                if done != u64::MAX && done >= ext[i].fence_value {
                    let batch = ext.swap_remove(i);
                    ready.push((batch.pairs, batch.foreign_quarantine));
                } else {
                    i += 1;
                }
            }
        }
        for (pairs, foreign) in ready {
            self.core.retire_pair_slice(&pairs, &mut on_valid_retired);
            for (fq, fp, fg) in foreign {
                on_foreign_release(fq, fp, fg);
            }
        }
    }
}

/// Immutable per-queue GPU timestamp resources shared across all recording
/// and submission threads.
struct QueryResources {
    direct: QueuePool,
    compute: Option<QueuePool>,
    qpc_epoch: u64,
}

static RES: OnceLock<Option<QueryResources>> = OnceLock::new();

#[inline]
fn list_key_of(list: &ID3D12GraphicsCommandList) -> usize {
    let cl: &ID3D12CommandList = list;
    cl.as_raw() as usize
}

/// Detached ownership of command-list timestamp spans prepared strictly
/// **before** `ExecuteCommandLists` (`P0-01`). Call [`commit`] once `Signal`
/// succeeds, [`commit_external_fence`] for an external caller fence, or
/// [`abandon_after_exec`] if `Signal` fails after `ExecuteCommandLists`.
/// Dropping an uncommitted `PendingSubmit` quarantines its slots defensively.
pub(crate) struct PendingSubmit {
    queue: QueueKind,
    pairs: Vec<(u32, u64)>,
    foreign_quarantine: Vec<(QueueKind, u32, u64)>,
    committed: bool,
}

impl PendingSubmit {
    #[inline]
    pub(crate) fn empty(queue: QueueKind) -> Self {
        Self {
            queue,
            pairs: Vec::new(),
            foreign_quarantine: Vec::new(),
            committed: true,
        }
    }

    /// Merges another `PendingSubmit` of the same queue (e.g. non-deferred
    /// `card_sync` executed ahead of the same submission's `Signal`).
    pub(crate) fn extend(&mut self, mut other: PendingSubmit) {
        debug_assert_eq!(self.queue, other.queue);
        if !other.pairs.is_empty() || !other.foreign_quarantine.is_empty() {
            self.pairs.append(&mut other.pairs);
            self.foreign_quarantine.append(&mut other.foreign_quarantine);
            self.committed = false;
        }
        other.committed = true;
    }

    /// Phase 2: publishes retirement against `(self.queue, fence_value)` after
    /// `queue.Signal(fence, fence_value)` returns `Ok(())`.
    pub(crate) fn commit(mut self, fence_value: u64) {
        self.committed = true;
        if self.pairs.is_empty() && self.foreign_quarantine.is_empty() {
            return;
        }
        let Some(res) = RES.get().and_then(Option::as_ref) else {
            return;
        };
        if let Some(pool) = res.pool(self.queue) {
            pool.core.commit_prepared(
                std::mem::take(&mut self.pairs),
                std::mem::take(&mut self.foreign_quarantine),
                fence_value,
            );
        }
    }

    /// Phase 2 variant for probe-only `Host::execute_unwaited`: binds both
    /// regular pairs AND `foreign_quarantine` to the caller's live external
    /// `ID3D12Fence` (`P1-01c`: retires quarantined foreign pairs on fence
    /// completion instead of abandoning them permanently).
    pub(crate) fn commit_external_fence(mut self, fence: ID3D12Fence, fence_value: u64) {
        self.committed = true;
        if self.pairs.is_empty() && self.foreign_quarantine.is_empty() {
            return;
        }
        let Some(res) = RES.get().and_then(Option::as_ref) else {
            return;
        };
        if let Some(pool) = res.pool(self.queue) {
            pool.commit_external(
                fence,
                fence_value,
                std::mem::take(&mut self.pairs),
                std::mem::take(&mut self.foreign_quarantine),
            );
        }
    }

    /// Called when `ExecuteCommandLists` already ran but `Signal` failed:
    /// permanently quarantines the slots so they are never recycled while the
    /// GPU may still be writing them.
    pub(crate) fn abandon_after_exec(mut self) {
        self.committed = true;
        self.quarantine_now();
    }

    fn quarantine_now(&mut self) {
        if self.pairs.is_empty() && self.foreign_quarantine.is_empty() {
            return;
        }
        let Some(res) = RES.get().and_then(Option::as_ref) else {
            return;
        };
        if !self.pairs.is_empty()
            && let Some(pool) = res.pool(self.queue)
        {
            let n = pool.core.quarantine_after_failed_signal(&self.pairs);
            if n > 0 {
                METER_HEALTH[H_ABANDONED].fetch_add(n, Relaxed);
            }
            self.pairs.clear();
        }
        if !self.foreign_quarantine.is_empty() {
            for &(q, p, g) in &self.foreign_quarantine {
                if let Some(pool) = res.pool(q) {
                    let n = pool.core.quarantine_after_failed_signal(&[(p, g)]);
                    if n > 0 {
                        METER_HEALTH[H_ABANDONED].fetch_add(n, Relaxed);
                    }
                }
            }
            self.foreign_quarantine.clear();
        }
    }
}

impl Drop for PendingSubmit {
    fn drop(&mut self) {
        if !self.committed {
            self.quarantine_now();
        }
    }
}

/// Phase 1 (called strictly BEFORE `ExecuteCommandLists` and `Signal`):
/// detaches spans recorded on `lists` into a [`PendingSubmit`] batch.
pub(crate) fn prepare_submit(queue: QueueKind, lists: &[Option<ID3D12CommandList>]) -> PendingSubmit {
    if !on() || lists.is_empty() {
        return PendingSubmit::empty(queue);
    }
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return PendingSubmit::empty(queue);
    };
    let mut keys = Vec::with_capacity(lists.len());
    for cl in lists.iter().flatten() {
        keys.push(cl.as_raw() as usize);
    }
    prepare_submit_keys_with(res, &LIST_TRACKER, queue, &keys)
}

/// Phase 1 for a single `&ID3D12GraphicsCommandList` (e.g. non-deferred
/// `card_sync` or `execute_unwaited`).
pub(crate) fn prepare_submit_graphics(
    queue: QueueKind,
    list: &ID3D12GraphicsCommandList,
) -> PendingSubmit {
    if !on() {
        return PendingSubmit::empty(queue);
    }
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return PendingSubmit::empty(queue);
    };
    prepare_submit_keys_with(res, &LIST_TRACKER, queue, &[list_key_of(list)])
}

fn prepare_submit_keys_with(
    res: &QueryResources,
    tracker: &ListTracker,
    queue: QueueKind,
    list_keys: &[usize],
) -> PendingSubmit {
    let mut pairs = Vec::new();
    let mut foreign_quarantine = Vec::new();
    let mut abandoned_total = 0u64;
    for &key in list_keys {
        let spans = tracker.detach_for_submit(key);
        for (raw, slot_gen) in spans {
            let Some((span_q, pair)) = Span::decode_raw(raw) else {
                continue;
            };
            if span_q == queue {
                if let Some(pool) = res.pool(queue) {
                    let (ok, ab) = pool.core.prepare_pair(pair, slot_gen, true);
                    abandoned_total += ab;
                    if ok {
                        pairs.push((pair, slot_gen));
                    }
                }
            } else if let Some(owner_pool) = res.pool(span_q) {
                let (ok, ab) = owner_pool.core.prepare_pair(pair, slot_gen, false);
                abandoned_total += ab;
                if ok {
                    foreign_quarantine.push((span_q, pair, slot_gen));
                }
            }
        }
    }
    if abandoned_total > 0 {
        METER_HEALTH[H_ABANDONED].fetch_add(abandoned_total, Relaxed);
    }
    let empty = pairs.is_empty() && foreign_quarantine.is_empty();
    PendingSubmit {
        queue,
        pairs,
        foreign_quarantine,
        committed: empty,
    }
}

/// Process-wide numeric string interner so hot-path `begin_named` /
/// `NamedSpanGuard` calls store a `u32` ID instead of allocating a `String`.
struct NameInterner {
    to_id: HashMap<String, u32>,
    by_id: Vec<String>,
}

impl NameInterner {
    fn new() -> Self {
        Self {
            to_id: HashMap::new(),
            by_id: Vec::new(),
        }
    }

    fn get_id(&self, name: &str) -> Option<u32> {
        self.to_id.get(name).copied()
    }

    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.to_id.get(name) {
            return id;
        }
        let id = self.by_id.len() as u32;
        let owned = name.to_owned();
        self.by_id.push(owned.clone());
        self.to_id.insert(owned, id);
        id
    }

    fn resolve(&self, id: u32) -> Option<&str> {
        self.by_id.get(id as usize).map(String::as_str)
    }
}

static INTERNER: OnceLock<RwLock<NameInterner>> = OnceLock::new();

fn interner() -> &'static RwLock<NameInterner> {
    INTERNER.get_or_init(|| RwLock::new(NameInterner::new()))
}

fn intern_name(name: &str) -> u32 {
    let lock = interner();
    if let Some(id) = lock
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get_id(name)
    {
        return id;
    }
    lock.write()
        .unwrap_or_else(|e| e.into_inner())
        .intern(name)
}

fn resolve_name(id: u32) -> String {
    interner()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .resolve(id)
        .unwrap_or("<unknown>")
        .to_owned()
}

/// Frame-end collector state (touched once per frame in [`collect`]).
struct CollectState {
    /// Since the last table: by interned list-name ID, `(lists, microseconds)`.
    by_name: HashMap<u32, (u64, u64)>,
    /// Since the last table: by interned pipeline-name ID, `(bindings, microseconds)`.
    by_pipeline: HashMap<u32, (u64, u64)>,
    /// Since the last table: by interned named-span ID, `(calls, microseconds)`.
    /// Kept strictly separate from `by_pipeline` and `TOTALS`.
    by_named_span: HashMap<u32, (u64, u64)>,
    /// Frames since the last table.
    frames: u64,
    /// Last-seen raw `(begin, end)` values per slot for the Direct pool,
    /// sized from `res.direct.core.cap.pairs`.
    seen_direct: Vec<(u64, u64)>,
    /// Last-seen raw `(begin, end)` values per slot for the Compute pool,
    /// sized from `res.compute.core.cap.pairs` (empty if no compute pool).
    seen_compute: Vec<(u64, u64)>,
    /// Cross-poll QPC-calibrated timeline for Direct/Compute overlap & wall union.
    timeline: CrossQueueTimeline,
    /// Whether any compute list has ever been seen (enables dual-queue watermark mode).
    saw_compute: bool,
}

static COLLECT: Mutex<Option<CollectState>> = Mutex::new(None);

/// Whether lists are timed.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("VICTORY_CARD_METER") {
        Some(v) => v != "0",
        None => true,
    })
}

/// Whether per-list pipeline-name tables are collected (`VICTORY_CARD_METER_NAMES=1`
/// or `VICTORY_CARD_METER_PIPELINES=1`; off by default to avoid per-bind
/// `String`/`BTreeSet` churn across ~460 lists/frame).
pub(crate) fn names_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        on()
            && (pipelines()
                || std::env::var_os("VICTORY_CARD_METER_NAMES").is_some_and(|v| v == "1"))
    })
}

/// Whether the card's time is also measured pipeline by pipeline and across
/// named GPU spans inside the title's lists (`VICTORY_CARD_METER_PIPELINES=1`;
/// off by default: zero overhead when disabled).
pub(crate) fn pipelines() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        on() && std::env::var_os("VICTORY_CARD_METER_PIPELINES").is_some_and(|v| v == "1")
    })
}

fn resources() -> Option<&'static QueryResources> {
    RES.get_or_init(make).as_ref()
}

fn make() -> Option<QueryResources> {
    let host = crate::host::host()?;
    let device = &host.device;
    let frequency = host.timestamp_frequency();
    if frequency == 0 {
        return None;
    }
    let desired = PoolCapacity::desired(pipelines());
    let qpc_freq = qpc_frequency();
    let direct_cal = (qpc_freq > 0)
        .then(|| host.clock_calibration(false))
        .flatten()
        .map(|(gpu_ticks, qpc_ticks)| ClockCalibration {
            gpu_ticks,
            qpc_ticks,
            gpu_freq: frequency,
            qpc_freq,
        });
    let qpc_epoch = direct_cal.map_or(0, |c| c.qpc_ticks);
    let direct = QueuePool::try_create(device, frequency, direct_cal, desired, "direct")?;
    let compute = if host.compute_queue.is_some() {
        let compute_freq = match host.compute_timestamp_frequency() {
            0 => frequency,
            f => f,
        };
        let compute_cal = (qpc_freq > 0)
            .then(|| host.clock_calibration(true))
            .flatten()
            .map(|(gpu_ticks, qpc_ticks)| ClockCalibration {
                gpu_ticks,
                qpc_ticks,
                gpu_freq: compute_freq,
                qpc_freq,
            });
        QueuePool::try_create(device, compute_freq, compute_cal, desired, "compute")
    } else {
        None
    };
    tracing::info!(
        direct_pairs = direct.core.cap.pairs,
        compute_pairs = compute.as_ref().map_or(0, |c| c.core.cap.pairs),
        direct_freq = direct.frequency,
        compute_freq = compute.as_ref().map_or(0, |c| c.frequency),
        calibrated = direct_cal.is_some(),
        "the card's time is measured by kind of list with recording-pinned GPU fence retirement (VICTORY_CARD_METER=0: not)"
    );
    Some(QueryResources {
        direct,
        compute,
        qpc_epoch,
    })
}

impl QueryResources {
    #[inline]
    fn pool(&self, queue: QueueKind) -> Option<&QueuePool> {
        match queue {
            QueueKind::Direct => Some(&self.direct),
            QueueKind::Compute => self.compute.as_ref(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineWallMode {
    SingleQueueDirect,
    DualDrained,
    DualPending,
    DualUnreliable,
}

fn classify_line_wall(
    compute_lists: u64,
    dual_drained: bool,
    dual_pending: bool,
    unreliable: bool,
) -> LineWallMode {
    if unreliable {
        LineWallMode::DualUnreliable
    } else if dual_drained {
        LineWallMode::DualDrained
    } else if compute_lists > 0 || dual_pending {
        LineWallMode::DualPending
    } else {
        LineWallMode::SingleQueueDirect
    }
}

/// For the frame-rate line, over `frames` frames: the card's time per frame
/// by kind of list, as retired by GPU fence since the last line. Returns `None`
/// whenever cardmeter is off or the dual-queue wall clock is unavailable /
/// pending watermark drain / uncalibrated / overflowed (`P1-03`: callers must
/// not substitute CPU wait, and buffered Direct spans must never be
/// double-counted before watermark drain).
pub(crate) fn line(frames: f64) -> Option<f64> {
    if !on() {
        return None;
    }
    let [sync_us, syncs, check_us, checks, lists_us, lists, compute_us, compute_lists, overlap_us, wall_us] =
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map(|i| TOTALS[i].swap(0, Relaxed));
    let unreliable = WALL_UNRELIABLE.swap(false, Relaxed);
    let dual_drained = WALL_DUAL_DRAINED.swap(false, Relaxed);
    let dual_pending = WALL_DUAL_PENDING.swap(false, Relaxed);
    let dropped = METER_HEALTH[H_DROPPED].swap(0, Relaxed);
    let abandoned = METER_HEALTH[H_ABANDONED].swap(0, Relaxed);
    let backlog = unresolved_backlog_now();
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let lists_ms = ms(lists_us);
    let sync_ms = ms(sync_us);
    let check_ms = ms(check_us);
    let health = if dropped > 0 || abandoned > 0 || backlog > 0 {
        format!(" [dropped={dropped}, abandoned={abandoned}, backlog={backlog}]")
    } else {
        String::new()
    };
    match classify_line_wall(compute_lists, dual_drained, dual_pending, unreliable) {
        LineWallMode::DualUnreliable => {
            tracing::info!(
                "the card's time per frame by kind of list (card meter, fence-retired): {:.1} ms in the title's \
                 {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
                 {:.1} ms in {:.0} of our compare lists, {:.2} ms in {:.1} async compute lists (overlap n/a, wall n/a: dual-queue timeline uncalibrated/overflowed){health}",
                lists_ms,
                lists as f64 / frames,
                sync_ms,
                syncs as f64 / frames,
                check_ms,
                checks as f64 / frames,
                ms(compute_us),
                compute_lists as f64 / frames,
            );
            None
        }
        LineWallMode::DualPending => {
            // Spans are buffered in `CrossQueueTimeline` awaiting the common
            // completion watermark: report `pending` and return `None` so
            // buffered Direct spans are never double-counted (`P1-03`).
            tracing::info!(
                "the card's time per frame by kind of list (card meter, fence-retired): {:.1} ms in the title's \
                 {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
                 {:.1} ms in {:.0} of our compare lists, {:.2} ms in {:.1} async compute lists (overlap pending, wall pending){health}",
                lists_ms,
                lists as f64 / frames,
                sync_ms,
                syncs as f64 / frames,
                check_ms,
                checks as f64 / frames,
                ms(compute_us),
                compute_lists as f64 / frames,
            );
            None
        }
        LineWallMode::DualDrained => {
            let eff_wall = ms(wall_us);
            tracing::info!(
                "the card's time per frame by kind of list (card meter, fence-retired): {:.1} ms in the title's \
                 {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
                 {:.1} ms in {:.0} of our compare lists, {:.2} ms in {:.1} async compute lists (overlap {:.2} ms, wall {:.2} ms){health}",
                lists_ms,
                lists as f64 / frames,
                sync_ms,
                syncs as f64 / frames,
                check_ms,
                checks as f64 / frames,
                ms(compute_us),
                compute_lists as f64 / frames,
                ms(overlap_us),
                eff_wall
            );
            Some(eff_wall)
        }
        LineWallMode::SingleQueueDirect => {
            tracing::info!(
                "the card's time per frame by kind of list (card meter, fence-retired): {:.1} ms in the title's \
                 {:.0} lists and our present copies, {:.1} ms in {:.0} of our lists that bring the card's copies up to date, \
                 {:.1} ms in {:.0} of our compare lists{health}",
                lists_ms,
                lists as f64 / frames,
                sync_ms,
                syncs as f64 / frames,
                check_ms,
                checks as f64 / frames
            );
            Some(lists_ms + sync_ms + check_ms)
        }
    }
}

fn begin_inner(list: &ID3D12GraphicsCommandList, kind: Kind, name_id: u32) -> Span {
    if !on() {
        return Span::NONE;
    }
    let Some(res) = resources() else {
        return Span::NONE;
    };
    let queue = QueueKind::from_list(list);
    let Some(pool) = res.pool(queue) else {
        return Span::NONE;
    };
    let Some((pair, slot_gen)) = pool.core.alloc(kind, name_id) else {
        METER_HEALTH[H_DROPPED].fetch_add(1, Relaxed);
        return Span::NONE;
    };
    let span = Span::encode(queue, pair, slot_gen);
    LIST_TRACKER.track_span(list_key_of(list), span.raw(), slot_gen);
    // SAFETY: an open list and its queue's lock-free immutable query heap.
    unsafe { list.EndQuery(&pool.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2) };
    span
}

/// A list of `kind` begins here: the first timestamp of a pair on the queue
/// pool matching `list.GetType()`.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList, kind: Kind) -> Span {
    begin_inner(list, kind, u32::MAX)
}

/// The list or span ends here: the pair's second timestamp and resolve into
/// its queue's read-back buffer.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, span: Span) {
    end_with_name_id(list, span, None);
}

fn end_with_name_id(list: &ID3D12GraphicsCommandList, span: Span, name_id: Option<u32>) {
    let Some((queue, pair, expected_gen)) = span.decode() else {
        return;
    };
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return;
    };
    let Some(pool) = res.pool(queue) else {
        return;
    };
    if !pool.core.mark_ended(pair, expected_gen, name_id) {
        return;
    }
    // SAFETY: an open list, this queue's query heap and read-back buffer,
    // and the pair's own sixteen bytes of it.
    unsafe {
        list.EndQuery(&pool.heap, D3D12_QUERY_TYPE_TIMESTAMP, pair * 2 + 1);
        list.ResolveQueryData(
            &pool.heap,
            D3D12_QUERY_TYPE_TIMESTAMP,
            pair * 2,
            2,
            &pool.back,
            u64::from(pair) * 16,
        );
    }
}

/// The pipeline `name` is bound on `list` here: the first timestamp of a
/// pair that [`end`] closes where the next pipeline is bound or the list
/// ends. Uses the actual queue of `list` (Direct or Compute) and numeric
/// name interning.
pub(crate) fn begin_named(list: &ID3D12GraphicsCommandList, name: &str) -> Span {
    let id = intern_name(name);
    begin_inner(list, Kind::Pipeline, id)
}

/// Begins an explicit named GPU span (`Kind::NamedSpan`, reported separately
/// from bind-to-next-bind `Kind::Pipeline` totals and never double-counted).
pub(crate) fn begin_named_span(list: &ID3D12GraphicsCommandList, name: &'static str) -> Span {
    if !pipelines() {
        return Span::NONE;
    }
    let id = intern_name(name);
    begin_inner(list, Kind::NamedSpan, id)
}

/// RAII guard for named GPU spans (zero overhead when `pipelines()` is off).
/// Always closes on the same open command list on drop or explicit [`finish`].
pub(crate) struct NamedSpanGuard<'a> {
    list: &'a ID3D12GraphicsCommandList,
    span: Span,
}

impl<'a> NamedSpanGuard<'a> {
    #[inline]
    pub(crate) fn begin(list: &'a ID3D12GraphicsCommandList, name: &'static str) -> Self {
        let span = if pipelines() {
            begin_named_span(list, name)
        } else {
            Span::NONE
        };
        Self { list, span }
    }

    /// Explicitly ends the span before `list.Close()`.
    #[inline]
    pub(crate) fn finish(mut self) {
        let span = std::mem::replace(&mut self.span, Span::NONE);
        if !span.is_none() {
            end(self.list, span);
        }
    }
}

impl Drop for NamedSpanGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        let span = std::mem::replace(&mut self.span, Span::NONE);
        if !span.is_none() {
            end(self.list, span);
        }
    }
}

/// [`end`] for one of the title's lists, with what it mostly is: the
/// pipelines it binds (`names`, in order, as the list keeps them). Every
/// 256 frames (when `VICTORY_CARD_METER_NAMES=1` or `VICTORY_CARD_METER_PIPELINES=1`)
/// the card's time is logged by that name.
pub(crate) fn end_named(
    list: &ID3D12GraphicsCommandList,
    span: Span,
    names: &std::collections::BTreeSet<String>,
) {
    if span.is_none() {
        return;
    }
    let name_id = names_on().then(|| intern_name(&name_of(names)));
    end_with_name_id(list, span, name_id);
}

/// Ends the current recording generation for `list` (called on reset, pool
/// return, drop, or pre-submission failure):
/// - unsubmitted spans of this generation are cancelled immediately;
/// - already-executed spans of this generation have `recording_pinned` cleared
///   so they return to `SLOT_FREE` immediately if their GPU fences already
///   completed, or upon final fence retirement if still in flight (`P0-01`).
pub(crate) fn cancel_list(list: &ID3D12GraphicsCommandList) {
    if !on() {
        return;
    }
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return;
    };
    let (unsubmitted, executed) = LIST_TRACKER.end_recording(list_key_of(list));
    if !unsubmitted.is_empty() {
        let mut direct_pairs = Vec::new();
        let mut compute_pairs = Vec::new();
        for (raw, slot_gen) in unsubmitted {
            if let Some((q, pair)) = Span::decode_raw(raw) {
                match q {
                    QueueKind::Direct => direct_pairs.push((pair, slot_gen)),
                    QueueKind::Compute => compute_pairs.push((pair, slot_gen)),
                }
            }
        }
        if !direct_pairs.is_empty() {
            let n = res.direct.core.cancel_unsubmitted(&direct_pairs);
            if n > 0 {
                METER_HEALTH[H_ABANDONED].fetch_add(n, Relaxed);
            }
        }
        if !compute_pairs.is_empty()
            && let Some(cp) = res.compute.as_ref()
        {
            let n = cp.core.cancel_unsubmitted(&compute_pairs);
            if n > 0 {
                METER_HEALTH[H_ABANDONED].fetch_add(n, Relaxed);
            }
        }
    }
    if !executed.is_empty() {
        let mut direct_exec = Vec::new();
        let mut compute_exec = Vec::new();
        for (raw, slot_gen) in executed {
            if let Some((q, pair)) = Span::decode_raw(raw) {
                match q {
                    QueueKind::Direct => direct_exec.push((pair, slot_gen)),
                    QueueKind::Compute => compute_exec.push((pair, slot_gen)),
                }
            }
        }
        if !direct_exec.is_empty() {
            res.direct.core.unpin_executed(&direct_exec);
        }
        if !compute_exec.is_empty()
            && let Some(cp) = res.compute.as_ref()
        {
            cp.core.unpin_executed(&compute_exec);
        }
    }
}

fn with_collect<R>(direct_pairs: usize, compute_pairs: usize, f: impl FnOnce(&mut CollectState) -> R) -> R {
    let mut guard = COLLECT.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(|| CollectState {
        by_name: HashMap::new(),
        by_pipeline: HashMap::new(),
        by_named_span: HashMap::new(),
        frames: 0,
        seen_direct: vec![(0, 0); direct_pairs],
        seen_compute: vec![(0, 0); compute_pairs],
        timeline: CrossQueueTimeline::new(),
        saw_compute: false,
    });
    if state.seen_direct.len() != direct_pairs {
        state.seen_direct.resize(direct_pairs, (0, 0));
    }
    if state.seen_compute.len() != compute_pairs {
        state.seen_compute.resize(compute_pairs, (0, 0));
    }
    f(state)
}

/// A list's name in the table: how many pipelines it binds and the first
/// two of them (the set is in the order of the names, so a pass has the
/// same name every frame).
fn name_of(names: &std::collections::BTreeSet<String>) -> String {
    let short = |n: &String| n.chars().take(60).collect::<String>();
    let mut first = names.iter();
    match (first.next(), first.next()) {
        (None, _) => "no pipeline (copies, clears, barriers)".to_string(),
        (Some(a), None) => format!("1 pipeline: {}", short(a)),
        (Some(a), Some(b)) => format!("{} pipelines: {} / {}", names.len(), short(a), short(b)),
    }
}

/// Microseconds between two timestamps of a clock of `frequency` ticks a
/// second; 0 if the second is not after the first (a pair the card has not
/// written, or a list that never ran).
fn micros(begin: u64, end: u64, frequency: u64) -> u64 {
    if end <= begin || frequency == 0 {
        return 0;
    }
    ((end - begin) as u128 * 1_000_000 / frequency as u128).min(10_000_000) as u64
}

/// Retires every submitted pair whose queue GPU fence has completed and adds
/// its duration to the frame-rate line totals ([`line`]). Called once a frame.
pub(crate) fn collect() {
    if !on() {
        return;
    }
    let Some(res) = RES.get().and_then(Option::as_ref) else {
        return;
    };
    let Some(host) = crate::host::host() else {
        return;
    };
    let direct_completed = host.direct_fence_completed();
    let compute_completed = host.compute_fence_completed();
    let collect_names = names_on();
    let pipelines_enabled = pipelines();
    let direct_pairs = res.direct.core.cap.pairs as usize;
    let compute_pairs = res.compute.as_ref().map_or(0, |c| c.core.cap.pairs as usize);

    with_collect(direct_pairs, compute_pairs, |m| {
        let mut sync_us = 0u64;
        let mut syncs = 0u64;
        let mut check_us = 0u64;
        let mut checks = 0u64;
        let mut lists_us = 0u64;
        let mut lists = 0u64;
        let mut compute_us = 0u64;
        let mut compute_lists = 0u64;
        let mut direct_spans: Vec<(u64, u64)> = Vec::new();
        let mut compute_spans: Vec<(u64, u64)> = Vec::new();

        let mut handle_direct = |pair: u32, kind: Kind, name_id: u32| {
            let (begin, end) = res.direct.read_pair(pair);
            if std::mem::replace(&mut m.seen_direct[pair as usize], (begin, end)) == (begin, end) {
                return;
            }
            let us = micros(begin, end, res.direct.frequency);
            match kind {
                Kind::Sync => {
                    sync_us += us;
                    syncs += 1;
                    if end > begin {
                        direct_spans.push((begin, end));
                    }
                }
                Kind::Check => {
                    check_us += us;
                    checks += 1;
                    if end > begin {
                        direct_spans.push((begin, end));
                    }
                }
                Kind::Lists => {
                    lists_us += us;
                    lists += 1;
                    if end > begin {
                        direct_spans.push((begin, end));
                    }
                    if collect_names && name_id != u32::MAX {
                        let e = m.by_name.entry(name_id).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += us;
                    }
                }
                Kind::ComputeLists => {
                    compute_us += us;
                    compute_lists += 1;
                    if end > begin {
                        direct_spans.push((begin, end));
                    }
                }
                Kind::Pipeline => {
                    if name_id != u32::MAX {
                        let e = m.by_pipeline.entry(name_id).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += us;
                    }
                }
                Kind::NamedSpan => {
                    if name_id != u32::MAX {
                        let e = m.by_named_span.entry(name_id).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += us;
                    }
                }
            }
        };
        let release_foreign = |fq: QueueKind, fp: u32, fg: u64| {
            if let Some(fp_pool) = res.pool(fq) {
                fp_pool.core.release_quarantined_on_fence(fp, fg);
            }
        };

        res.direct
            .core
            .retire_completed(direct_completed, &mut handle_direct, release_foreign);
        res.direct
            .retire_external(&mut handle_direct, release_foreign);

        if let Some(cp) = res.compute.as_ref() {
            let mut handle_compute = |pair: u32, kind: Kind, name_id: u32| {
                let (begin, end) = cp.read_pair(pair);
                if std::mem::replace(&mut m.seen_compute[pair as usize], (begin, end)) == (begin, end) {
                    return;
                }
                let us = micros(begin, end, cp.frequency);
                match kind {
                    Kind::Sync => {
                        sync_us += us;
                        syncs += 1;
                        if end > begin {
                            compute_spans.push((begin, end));
                        }
                    }
                    Kind::Check => {
                        check_us += us;
                        checks += 1;
                        if end > begin {
                            compute_spans.push((begin, end));
                        }
                    }
                    Kind::Lists | Kind::ComputeLists => {
                        compute_us += us;
                        compute_lists += 1;
                        if end > begin {
                            compute_spans.push((begin, end));
                        }
                        if collect_names && name_id != u32::MAX {
                            let e = m.by_name.entry(name_id).or_insert((0, 0));
                            e.0 += 1;
                            e.1 += us;
                        }
                    }
                    Kind::Pipeline => {
                        if name_id != u32::MAX {
                            let e = m.by_pipeline.entry(name_id).or_insert((0, 0));
                            e.0 += 1;
                            e.1 += us;
                        }
                    }
                    Kind::NamedSpan => {
                        if name_id != u32::MAX {
                            let e = m.by_named_span.entry(name_id).or_insert((0, 0));
                            e.0 += 1;
                            e.1 += us;
                        }
                    }
                }
            };
            cp.core
                .retire_completed(compute_completed, &mut handle_compute, release_foreign);
            cp.retire_external(&mut handle_compute, release_foreign);
        }

        if !compute_spans.is_empty() {
            m.saw_compute = true;
        }
        let compute_backlog = res
            .compute
            .as_ref()
            .map_or(0, |cp| cp.core.unresolved_backlog.load(Relaxed));
        let dual_active =
            res.compute.is_some() && (m.saw_compute || compute_backlog > 0 || !m.timeline.compute_ns.is_empty());

        // Only refresh GPU<->QPC clock calibrations when compute profiling is
        // actually active (`P1-07`/`P2`: zero calibration calls when idle/off).
        if dual_active && (!direct_spans.is_empty() || !compute_spans.is_empty()) {
            let qpc_freq = qpc_frequency();
            if qpc_freq > 0 {
                if let Some((g, p)) = host.clock_calibration(false) {
                    *res.direct.calibration.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(ClockCalibration {
                            gpu_ticks: g,
                            qpc_ticks: p,
                            gpu_freq: res.direct.frequency,
                            qpc_freq,
                        });
                }
                if let Some(cp) = res.compute.as_ref()
                    && let Some((g, p)) = host.clock_calibration(true)
                {
                    *cp.calibration.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(ClockCalibration {
                            gpu_ticks: g,
                            qpc_ticks: p,
                            gpu_freq: cp.frequency,
                            qpc_freq,
                        });
                }
            }
        }

        if syncs > 0 {
            TOTALS[0].fetch_add(sync_us, Relaxed);
            TOTALS[1].fetch_add(syncs, Relaxed);
            HUD_XFER_CARD_US.fetch_add(sync_us, Relaxed);
        }
        if checks > 0 {
            TOTALS[2].fetch_add(check_us, Relaxed);
            TOTALS[3].fetch_add(checks, Relaxed);
            HUD_XFER_CARD_US.fetch_add(check_us, Relaxed);
        }
        if lists > 0 {
            TOTALS[4].fetch_add(lists_us, Relaxed);
            TOTALS[5].fetch_add(lists, Relaxed);
        }
        if compute_lists > 0 {
            TOTALS[6].fetch_add(compute_us, Relaxed);
            TOTALS[7].fetch_add(compute_lists, Relaxed);
        }

        if dual_active {
            // Strictly QPC-calibrated dual-queue path (`P1-03`): never pushes
            // raw absolute GPU ticks into the QPC-relative timeline.
            if !direct_spans.is_empty()
                || !compute_spans.is_empty()
                || !m.timeline.direct_ns.is_empty()
                || !m.timeline.compute_ns.is_empty()
            {
                let direct_cal = *res.direct.calibration.lock().unwrap_or_else(|e| e.into_inner());
                let compute_cal = res
                    .compute
                    .as_ref()
                    .and_then(|cp| *cp.calibration.lock().unwrap_or_else(|e| e.into_inner()));
                let ok = m.timeline.push_calibrated(
                    &direct_spans,
                    &compute_spans,
                    DualQueueClocks {
                        direct_cal,
                        compute_cal,
                        qpc_epoch: res.qpc_epoch,
                    },
                );
                if ok {
                    let direct_backlog = res.direct.core.unresolved_backlog.load(Relaxed);
                    let drained = m
                        .timeline
                        .drain_up_to_watermark(direct_backlog, compute_backlog);
                    if drained.unreliable {
                        WALL_UNRELIABLE.store(true, Relaxed);
                    } else if drained.drained_any {
                        WALL_DUAL_DRAINED.store(true, Relaxed);
                        if drained.overlap_us > 0 {
                            TOTALS[8].fetch_add(drained.overlap_us, Relaxed);
                        }
                        if drained.wall_us > 0 {
                            TOTALS[9].fetch_add(drained.wall_us, Relaxed);
                        }
                    } else if !m.timeline.direct_ns.is_empty() || !m.timeline.compute_ns.is_empty() {
                        // Direct/Compute intervals are buffered in `m.timeline`
                        // waiting for the common completion watermark: suppress
                        // single-queue fallback in `line()` so they are reported
                        // strictly once upon watermark drain (`P1-03`).
                        WALL_DUAL_PENDING.store(true, Relaxed);
                    }
                } else {
                    WALL_UNRELIABLE.store(true, Relaxed);
                }
            }
        } else if !direct_spans.is_empty() {
            // Single-queue Direct-only path: pure Direct-tick union, never
            // touching `m.timeline` (QPC-relative domain).
            let wall_ticks = union_ticks(&mut direct_spans);
            let wall_us = micros(0, wall_ticks, res.direct.frequency);
            if wall_us > 0 {
                TOTALS[9].fetch_add(wall_us, Relaxed);
            }
        }

        if collect_names {
            m.frames += 1;
            if m.frames >= 256 {
                let frames = m.frames as f64;
                let mut table: Vec<(u32, (u64, u64))> = m.by_name.drain().collect();
                table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
                let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
                tracing::info!(
                    "card time of the title's lists by what they bind, per frame over {} frames: {:.1} ms in {:.0} lists of {} kinds; the largest follow",
                    m.frames,
                    all as f64 / 1e3 / frames,
                    table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
                    table.len()
                );
                for (name_id, (n, us)) in table.into_iter().take(24) {
                    let name = resolve_name(name_id);
                    tracing::info!(
                        "  card {:6.2} ms a frame in {:5.1} lists: {name}",
                        us as f64 / 1e3 / frames,
                        n as f64 / frames
                    );
                }
                if !m.by_pipeline.is_empty() {
                    let mut table: Vec<(u32, (u64, u64))> = m.by_pipeline.drain().collect();
                    table.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
                    let all: u64 = table.iter().map(|&(_, (_, us))| us).sum();
                    tracing::info!(
                        "card time by pipeline (from where it is bound to where the next is), per frame over {} frames: {:.1} ms in {:.0} bindings of {} pipelines; the largest follow",
                        m.frames,
                        all as f64 / 1e3 / frames,
                        table.iter().map(|&(_, (n, _))| n).sum::<u64>() as f64 / frames,
                        table.len()
                    );
                    for (name_id, (n, us)) in table.into_iter().take(48) {
                        let name = resolve_name(name_id);
                        tracing::info!(
                            "  pipeline {:6.2} ms a frame in {:6.1} bindings ({:7.1} us each): {name}",
                            us as f64 / 1e3 / frames,
                            n as f64 / frames,
                            us as f64 / n.max(1) as f64
                        );
                    }
                }
                if pipelines_enabled {
                    let mut spans: Vec<(u32, (u64, u64))> = m.by_named_span.drain().collect();
                    let [uav_att, uav_skip, uav_exec] =
                        [0, 1, 2].map(|i| CLEAR_UAV_COUNTS[i].swap(0, Relaxed));
                    if !spans.is_empty() || uav_att > 0 {
                        spans.sort_by_key(|&(_, (_, us))| std::cmp::Reverse(us));
                        let all: u64 = spans.iter().map(|&(_, (_, us))| us).sum();
                        tracing::info!(
                            "card time by named GPU span (separate from bind-to-next-bind pipeline totals, not double-counted), per frame over {} frames: {:.2} ms across {} spans (clear_uav_host: attempted {:.1}/f, skipped {:.1}/f, executed {:.1}/f)",
                            m.frames,
                            all as f64 / 1e3 / frames,
                            spans.len(),
                            uav_att as f64 / frames,
                            uav_skip as f64 / frames,
                            uav_exec as f64 / frames,
                        );
                        for (name_id, (n, us)) in spans {
                            let name = resolve_name(name_id);
                            tracing::info!(
                                "  named_span {:6.2} ms a frame in {:6.1} calls ({:7.1} us each): {name}",
                                us as f64 / 1e3 / frames,
                                n as f64 / frames,
                                us as f64 / n.max(1) as f64
                            );
                        }
                    }
                }
                m.frames = 0;
            }
        }
    });
}

/// Total covered tick duration of a set of `[begin, end]` timestamp intervals.
fn union_ticks(spans: &mut [(u64, u64)]) -> u64 {
    if spans.is_empty() {
        return 0;
    }
    spans.sort_unstable_by_key(|&(b, _)| b);
    let mut total = 0u64;
    let (mut cur_b, mut cur_e) = spans[0];
    for &(b, e) in &spans[1..] {
        if b <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e.saturating_sub(cur_b));
            cur_b = b;
            cur_e = e;
        }
    }
    total.saturating_add(cur_e.saturating_sub(cur_b))
}

/// Total covered duration of a set of `[begin, end]` signed nanosecond intervals.
fn union_i128(spans: &mut [(i128, i128)]) -> u128 {
    if spans.is_empty() {
        return 0;
    }
    spans.sort_unstable_by_key(|&(b, _)| b);
    let mut total = 0u128;
    let (mut cur_b, mut cur_e) = spans[0];
    for &(b, e) in &spans[1..] {
        if b <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            if cur_e > cur_b {
                total = total.saturating_add((cur_e - cur_b) as u128);
            }
            cur_b = b;
            cur_e = e;
        }
    }
    if cur_e > cur_b {
        total = total.saturating_add((cur_e - cur_b) as u128);
    }
    total
}

#[cfg(test)]
#[path = "../tests/unit/cardmeter.rs"]
mod tests;
