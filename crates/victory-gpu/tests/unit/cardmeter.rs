use super::*;

#[test]
fn a_list_is_named_by_the_pipelines_it_binds() {
    let mut names = std::collections::BTreeSet::new();
    assert_eq!(name_of(&names), "no pipeline (copies, clears, barriers)");
    names.insert("compute CS_Blur".to_string());
    assert_eq!(name_of(&names), "1 pipeline: compute CS_Blur");
    names.insert("mesh VS_A, pixel PS_B".to_string());
    names.insert("a".repeat(100));
    assert_eq!(name_of(&names), format!("3 pipelines: {} / compute CS_Blur", "a".repeat(60)));
}

#[test]
fn a_pairs_length_is_in_microseconds_of_the_queues_clock() {
    assert_eq!(micros(1_000, 11_000, 10_000_000), 1_000);
    assert_eq!(micros(0, 25_000_000, 25_000_000), 1_000_000);
    // Not written, or the wrong way round: nothing.
    assert_eq!(micros(5, 5, 1_000), 0);
    assert_eq!(micros(9, 5, 1_000), 0);
    assert_eq!(micros(1, 2, 0), 0);
    // A stale second stamp from the ring's last round cannot add hours.
    assert_eq!(micros(1, u64::MAX, 1), 10_000_000);
}

#[test]
fn pool_capacity_derives_consistent_query_counts_and_bytes() {
    let base = PoolCapacity::desired(false);
    assert_eq!(base.pairs, BASE_PAIRS);
    assert_eq!(base.query_count, BASE_PAIRS * 2);
    assert_eq!(base.readback_bytes, u64::from(BASE_PAIRS) * 16);

    let expanded = PoolCapacity::desired(true);
    assert_eq!(expanded.pairs, PIPELINES_PAIRS);
    assert_eq!(expanded.query_count, PIPELINES_PAIRS * 2);
    assert_eq!(expanded.readback_bytes, u64::from(PIPELINES_PAIRS) * 16);

    assert_eq!(PoolCapacity::fallback(), base);
}

#[test]
fn span_encodes_and_decodes_direct_and_compute_queues() {
    assert_eq!(Span::NONE.decode(), None);
    assert!(Span::NONE.is_none());
    let d = Span::encode(QueueKind::Direct, 1234, 7);
    assert_eq!(d.decode(), Some((QueueKind::Direct, 1234, 7)));
    assert_ne!(d.raw(), u32::MAX);

    let c = Span::encode(QueueKind::Compute, PIPELINES_PAIRS - 1, 99);
    assert_eq!(c.decode(), Some((QueueKind::Compute, PIPELINES_PAIRS - 1, 99)));
    assert_ne!(c.raw(), u32::MAX);
}

/// Codex P0-01 deterministic race test:
/// `prepare_submit` detaches Recording A before `ExecuteCommandLists`/`Signal`.
/// Even if the sender pauses right after `Signal(10)`, the list is recycled,
/// `cancel_list` runs, and Recording B begins on the exact same `list_key`,
/// resuming the sender to `commit_submit(batch_A, 10)` NEVER steals Recording B's
/// query slots and `cancel_list` NEVER cancels Recording A's in-flight spans.
#[test]
fn split_send_prepare_commit_never_steals_recycled_recording_b() {
    let pool = SlotPoolCore::new(PoolCapacity::from_pairs(8));
    let tracker = ListTracker::new();
    let list_key: usize = 0x1000_4000;

    // Recording A on `list_key`.
    let (p_a, g_a) = pool.alloc(Kind::Lists, 100).unwrap();
    tracker.track_span(list_key, Span::encode(QueueKind::Direct, p_a, g_a).raw(), g_a);
    assert!(pool.mark_ended(p_a, g_a, None));

    // Phase 1 (strictly BEFORE ExecuteCommandLists & Signal): detach Recording A.
    let detached_a = tracker.detach_for_submit(list_key);
    assert_eq!(detached_a.len(), 1);
    let (ok_a, ab_a) = pool.prepare_pair(p_a, g_a, true);
    assert!(ok_a);
    assert_eq!(ab_a, 0);

    // --- Sender pauses right after Signal(10) ---
    // GPU completes 10, relay recycles `list_key` -> calls end_recording:
    // Recording A was already detached so unsubmitted is empty, and executed
    // holds Recording A's span to unpin once fence 10 retires.
    let (cancelled_a, unpin_a) = tracker.end_recording(list_key);
    assert!(cancelled_a.is_empty());
    assert_eq!(unpin_a, vec![(Span::encode(QueueKind::Direct, p_a, g_a).raw(), g_a)]);
    assert_eq!(pool.unpin_executed(&[(p_a, g_a)]), 0); // still prepared/in-flight -> NOT freed yet!

    // Worker starts Recording B on the EXACT SAME `list_key`.
    let (p_b, g_b) = pool.alloc(Kind::Lists, 200).unwrap();
    assert_ne!(p_b, p_a);
    tracker.track_span(list_key, Span::encode(QueueKind::Direct, p_b, g_b).raw(), g_b);
    assert!(pool.mark_ended(p_b, g_b, None));

    // --- Sender resumes and commits detached batch A at fence 10 ---
    pool.commit_prepared(vec![(p_a, g_a)], Vec::new(), 10);
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 1);

    // Retiring fence 10 retires ONLY Recording A (which is now unpinned -> SLOT_FREE);
    // Recording B stays untouched in `SLOT_ENDED`.
    let mut retired = Vec::new();
    assert_eq!(pool.retire_completed(10, |p, k, n| retired.push((p, k, n)), |_, _, _| {}), 1);
    assert_eq!(retired, vec![(p_a, Kind::Lists, 100)]);
    assert_eq!(pool.slots[p_a as usize].state.load(Acquire), SLOT_FREE);
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 0);
    assert_eq!(pool.slots[p_b as usize].state.load(Acquire), SLOT_ENDED);

    // Recording B later prepares, commits at fence 20, retires to SLOT_PINNED,
    // and returns to SLOT_FREE once its recording ends.
    let detached_b = tracker.detach_for_submit(list_key);
    assert_eq!(detached_b, vec![(Span::encode(QueueKind::Direct, p_b, g_b).raw(), g_b)]);
    assert_eq!(pool.prepare_pair(p_b, g_b, true), (true, 0));
    pool.commit_prepared(vec![(p_b, g_b)], Vec::new(), 20);
    retired.clear();
    assert_eq!(pool.retire_completed(19, |p, k, n| retired.push((p, k, n)), |_, _, _| {}), 0);
    assert_eq!(pool.retire_completed(20, |p, k, n| retired.push((p, k, n)), |_, _, _| {}), 1);
    assert_eq!(retired, vec![(p_b, Kind::Lists, 200)]);
    assert_eq!(pool.slots[p_b as usize].state.load(Acquire), SLOT_PINNED);
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 0);
    let (cancelled_b, unpin_b) = tracker.end_recording(list_key);
    assert!(cancelled_b.is_empty());
    assert_eq!(unpin_b, vec![(Span::encode(QueueKind::Direct, p_b, g_b).raw(), g_b)]);
    assert_eq!(pool.unpin_executed(&[(p_b, g_b)]), 1);
    assert_eq!(pool.slots[p_b as usize].state.load(Acquire), SLOT_FREE);
}

/// Codex Round-2/Round-3/Round-4 P0-01 single-slot + ABA regression test:
/// A single-slot pool MUST keep a retired slot pinned (`SLOT_PINNED`) while the
/// command list recording is still un-reset so no other command list can steal
/// its query index before a replay/resubmission, MUST free it cleanly with all
/// metadata cleared strictly before `SLOT_FREE`, and MUST reject stale-generation
/// `mark_ended`/`unpin`/`cancel`/`prepare`/`quarantine` calls after reallocation
/// (zero ABA).
#[test]
fn single_slot_recording_stays_pinned_across_retirement_until_reset() {
    let pool = SlotPoolCore::new(PoolCapacity::from_pairs(1));
    let tracker = ListTracker::new();
    let list_key: usize = 0x3000_1000;

    // 1. Allocate the sole slot and record it onto `list_key`.
    let (p, g1) = pool.alloc(Kind::Lists, 77).unwrap();
    assert_eq!(p, 0);
    tracker.track_span(list_key, Span::encode(QueueKind::Direct, p, g1).raw(), g1);
    assert!(pool.mark_ended(p, g1, None));

    // 2. First execution at fence 10 -> retires to `SLOT_PINNED`, NOT `SLOT_FREE`.
    assert_eq!(
        tracker.detach_for_submit(list_key),
        vec![(Span::encode(QueueKind::Direct, p, g1).raw(), g1)]
    );
    assert_eq!(pool.prepare_pair(p, g1, true), (true, 0));
    pool.commit_prepared(vec![(p, g1)], Vec::new(), 10);
    let mut retired = Vec::new();
    assert_eq!(pool.retire_completed(10, |pair, k, n| retired.push((pair, k, n)), |_, _, _| {}), 1);
    assert_eq!(retired, vec![(0, Kind::Lists, 77)]);
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_PINNED);

    // 3. Another command list trying to allocate while `list_key` is still alive
    //    MUST NOT steal slot 0!
    assert!(pool.alloc(Kind::Lists, 88).is_none());
    assert_eq!(pool.dropped.load(Relaxed), 1);

    // 4. Resubmitting the same un-reset `list_key` at fence 20 re-arms `SLOT_PINNED -> SLOT_PREPARED`.
    assert_eq!(
        tracker.detach_for_submit(list_key),
        vec![(Span::encode(QueueKind::Direct, p, g1).raw(), g1)]
    );
    assert_eq!(pool.prepare_pair(p, g1, true), (true, 0));
    pool.commit_prepared(vec![(p, g1)], Vec::new(), 20);
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_SUBMITTED);

    // 5. Resetting `list_key` while fence 20 is STILL in flight clears
    //    `recording_pinned`, but slot 0 stays in flight until fence 20 completes.
    let (unsub, execd) = tracker.end_recording(list_key);
    assert!(unsub.is_empty());
    assert_eq!(execd, vec![(Span::encode(QueueKind::Direct, p, g1).raw(), g1)]);
    assert_eq!(pool.unpin_executed(&[(p, g1)]), 0);
    assert!(pool.alloc(Kind::Lists, 99).is_none());

    // 6. Completing fence 20 retires slot 0 and clears metadata strictly before `SLOT_FREE`.
    retired.clear();
    assert_eq!(pool.retire_completed(20, |pair, k, n| retired.push((pair, k, n)), |_, _, _| {}), 1);
    assert_eq!(retired, vec![(0, Kind::Lists, 77)]);
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_FREE);
    assert_eq!(pool.slots[0].name_id.load(Relaxed), u32::MAX);
    assert!(!pool.slots[0].valid.load(Relaxed));
    assert!(!pool.slots[0].recording_pinned.load(Relaxed));

    // 7. Reallocation succeeds with a strictly newer monotonic generation `g2 > g1`.
    let (p2, g2) = pool.alloc(Kind::Lists, 100).unwrap();
    assert_eq!(p2, 0);
    assert!(g2 > g1);

    // 8. Round-3/Round-4 ABA defense: stale `g1` operations (including late
    //    `mark_ended`) MUST be no-ops and NEVER mutate `g2`'s `recording_pinned`,
    //    state, or `name_id`!
    assert!(!pool.mark_ended(0, g1, Some(999)));
    assert_eq!(pool.unpin_executed(&[(0, g1)]), 0);
    assert_eq!(pool.cancel_unsubmitted(&[(0, g1)]), 0);
    assert_eq!(pool.prepare_pair(0, g1, true), (false, 0));
    assert_eq!(pool.quarantine_after_failed_signal(&[(0, g1)]), 0);
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_RECORDING);
    assert!(pool.slots[0].recording_pinned.load(Relaxed));
    assert_eq!(pool.slots[0].name_id.load(Relaxed), 100);

    // 9. Legitimate `mark_ended` for `g2` still succeeds cleanly!
    assert!(pool.mark_ended(0, g2, Some(200)));
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_ENDED);
    assert_eq!(pool.slots[0].name_id.load(Relaxed), 200);
}

/// Codex Round-4 P0-01: when an unsubmitted recording `g1` is cancelled and its
/// slot is immediately reused by `g2`, a late `mark_ended` carrying `g1` MUST
/// be rejected without altering `g2`'s name or state, and `g2`'s own
/// `mark_ended` MUST succeed.
#[test]
fn late_mark_ended_after_cancel_and_reuse_is_rejected_for_stale_generation() {
    let pool = SlotPoolCore::new(PoolCapacity::from_pairs(1));
    let (p1, g1) = pool.alloc(Kind::Lists, 11).unwrap();
    assert_eq!(p1, 0);
    // Cancel `g1` before it ever ended -> slot 0 returns to `SLOT_FREE`.
    assert_eq!(pool.cancel_unsubmitted(&[(p1, g1)]), 1);
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_FREE);

    // Reuse slot 0 with a new allocation `g2`.
    let (p2, g2) = pool.alloc(Kind::Lists, 22).unwrap();
    assert_eq!(p2, 0);
    assert!(g2 > g1);

    // Late `mark_ended` for `g1` MUST return `false` and leave `g2` untouched.
    assert!(!pool.mark_ended(0, g1, Some(111)));
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_RECORDING);
    assert_eq!(pool.slots[0].name_id.load(Relaxed), 22);

    // Subsequent valid `mark_ended` for `g2` succeeds.
    assert!(pool.mark_ended(0, g2, Some(222)));
    assert_eq!(pool.slots[0].state.load(Acquire), SLOT_ENDED);
    assert_eq!(pool.slots[0].name_id.load(Relaxed), 222);
}

/// Codex P1-01: unended and queue-mismatched executed spans stay quarantined
/// until their executing GPU fence completes (never freed early while the GPU
/// may still write the query heap), and failed `Signal` quarantines slots
/// permanently rather than freeing them.
#[test]
fn unended_mismatched_and_failed_signal_spans_quarantine_safely() {
    let direct = SlotPoolCore::new(PoolCapacity::from_pairs(4));
    let compute = SlotPoolCore::new(PoolCapacity::from_pairs(4));

    let (p_ok, g_ok) = direct.alloc(Kind::Lists, 10).unwrap();
    let (p_unended, g_unended) = direct.alloc(Kind::Pipeline, 11).unwrap();
    let (p_cancel, g_cancel) = direct.alloc(Kind::Check, u32::MAX).unwrap();
    let (p_fail_sig, g_fail_sig) = direct.alloc(Kind::Sync, u32::MAX).unwrap();
    // Pool is full (4/4): next alloc drops.
    assert!(direct.alloc(Kind::Lists, u32::MAX).is_none());
    assert_eq!(direct.dropped.load(Relaxed), 1);

    // End p_ok and p_fail_sig; leave p_unended in SLOT_RECORDING.
    assert!(direct.mark_ended(p_ok, g_ok, None));
    assert!(direct.mark_ended(p_fail_sig, g_fail_sig, None));

    // Also allocate a Compute span that gets mismatched onto a Direct submit.
    let (c_mismatch, gc_mismatch) = compute.alloc(Kind::ComputeLists, 99).unwrap();
    assert!(compute.mark_ended(c_mismatch, gc_mismatch, None));

    // Prepare p_ok (valid), p_unended (unended -> quarantined), c_mismatch (foreign quarantine).
    assert_eq!(direct.prepare_pair(p_ok, g_ok, true), (true, 0));
    assert_eq!(direct.prepare_pair(p_unended, g_unended, true), (true, 1));
    assert_eq!(compute.prepare_pair(c_mismatch, gc_mismatch, false), (true, 1));
    direct.commit_prepared(
        vec![(p_ok, g_ok), (p_unended, g_unended)],
        vec![(QueueKind::Compute, c_mismatch, gc_mismatch)],
        10,
    );

    // Prepare p_fail_sig and simulate `Signal` failure after `ExecuteCommandLists`.
    assert_eq!(direct.prepare_pair(p_fail_sig, g_fail_sig, true), (true, 0));
    assert_eq!(direct.quarantine_after_failed_signal(&[(p_fail_sig, g_fail_sig)]), 1);
    assert_eq!(direct.slots[p_fail_sig as usize].state.load(Acquire), SLOT_QUARANTINED);

    // Cancel p_cancel (never executed): immediately freed.
    assert_eq!(direct.cancel_unsubmitted(&[(p_cancel, g_cancel)]), 1);
    assert_eq!(direct.slots[p_cancel as usize].state.load(Acquire), SLOT_FREE);

    // Before fence 10 (and on device-removed sentinel u64::MAX): p_ok, p_unended, and c_mismatch stay pinned!
    let mut valid_retired = Vec::new();
    let mut foreign_released = Vec::new();
    assert_eq!(
        direct.retire_completed(
            9,
            |p, k, n| valid_retired.push((p, k, n)),
            |q, p, g| foreign_released.push((q, p, g)),
        ),
        0
    );
    assert_eq!(
        direct.retire_completed(
            u64::MAX,
            |p, k, n| valid_retired.push((p, k, n)),
            |q, p, g| foreign_released.push((q, p, g)),
        ),
        0
    );
    assert_eq!(direct.slots[p_unended as usize].state.load(Acquire), SLOT_SUBMITTED);
    assert_eq!(compute.slots[c_mismatch as usize].state.load(Acquire), SLOT_PREPARED);

    // Reaching fence 10: p_ok reports timing, p_unended frees WITHOUT reporting timing,
    // c_mismatch releases back to Compute pool WITHOUT reporting timing, p_fail_sig stays quarantined.
    assert_eq!(
        direct.retire_completed(
            10,
            |p, k, n| valid_retired.push((p, k, n)),
            |q, p, g| {
                foreign_released.push((q, p, g));
                if q == QueueKind::Compute {
                    compute.release_quarantined_on_fence(p, g);
                }
            },
        ),
        2
    );
    assert_eq!(valid_retired, vec![(p_ok, Kind::Lists, 10)]);
    assert_eq!(foreign_released, vec![(QueueKind::Compute, c_mismatch, gc_mismatch)]);
    // All three executed spans retire to SLOT_PINNED until their recording ends, then free cleanly.
    assert_eq!(direct.slots[p_ok as usize].state.load(Acquire), SLOT_PINNED);
    assert_eq!(direct.slots[p_unended as usize].state.load(Acquire), SLOT_PINNED);
    assert_eq!(compute.slots[c_mismatch as usize].state.load(Acquire), SLOT_PINNED);
    assert_eq!(direct.unpin_executed(&[(p_ok, g_ok), (p_unended, g_unended)]), 2);
    assert_eq!(compute.unpin_executed(&[(c_mismatch, gc_mismatch)]), 1);
    assert_eq!(direct.slots[p_ok as usize].state.load(Acquire), SLOT_FREE);
    assert_eq!(direct.slots[p_unended as usize].state.load(Acquire), SLOT_FREE);
    assert_eq!(compute.slots[c_mismatch as usize].state.load(Acquire), SLOT_FREE);
    assert_eq!(direct.slots[p_fail_sig as usize].state.load(Acquire), SLOT_QUARANTINED);
    assert_eq!(direct.unresolved_backlog.load(Relaxed), 0);
}

/// Codex P1-01 + P1-04 + Round-2 P1-01c: repeated execution of the same un-reset
/// recording across independent fence domains (including a smaller external fence
/// value after a larger internal fence value) tracks per-execution retirement via
/// `inflight_execs` without any cross-fence value comparison, keeps the slot
/// pinned until the LAST execution completes AND the recording ends, and never
/// double-counts or underflows `unresolved_backlog`.
#[test]
fn repeated_execution_of_same_recording_retains_slot_until_last_fence() {
    let pool = SlotPoolCore::new(PoolCapacity::from_pairs(4));
    let tracker = ListTracker::new();
    let list_key: usize = 0x2000_8000;

    let (p, g) = pool.alloc(Kind::Lists, 42).unwrap();
    tracker.track_span(list_key, Span::encode(QueueKind::Direct, p, g).raw(), g);
    assert!(pool.mark_ended(p, g, None));

    // 1st execution at internal fence 100.
    let d1 = tracker.detach_for_submit(list_key);
    assert_eq!(d1.len(), 1);
    assert_eq!(pool.prepare_pair(p, g, true), (true, 0));
    pool.commit_prepared(vec![(p, g)], Vec::new(), 100);
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 1);

    // 2nd execution on an independent fence domain with a SMALLER fence value (5).
    let d2 = tracker.detach_for_submit(list_key);
    assert_eq!(d2.len(), 1);
    assert_eq!(pool.prepare_pair(p, g, true), (true, 0));
    let ext_live = pool.activate_committed_pairs(vec![(p, g)]);
    assert_eq!(ext_live, vec![(p, g)]);
    // Backlog counts unique in-flight slots, not duplicate submissions.
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 1);

    // Completing internal fence 100 FIRST must NOT retire `p` while the external
    // execution (fence 5) is still in flight.
    let mut retired = Vec::new();
    assert_eq!(pool.retire_completed(100, |pair, k, n| retired.push((pair, k, n)), |_, _, _| {}), 0);
    assert!(retired.is_empty());
    assert_eq!(pool.slots[p as usize].state.load(Acquire), SLOT_SUBMITTED);
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 1);

    // Completing the independent external fence (value 5 < 100) retires `p`
    // cleanly without any cross-fence numeric comparison blocking it!
    assert_eq!(pool.retire_pair_slice(&ext_live, &mut |pair, k, n| retired.push((pair, k, n))), 1);
    assert_eq!(retired, vec![(p, Kind::Lists, 42)]);
    assert_eq!(pool.slots[p as usize].state.load(Acquire), SLOT_PINNED);
    assert_eq!(pool.unresolved_backlog.load(Relaxed), 0);

    // Ending the recording unpins `p` back to `SLOT_FREE`.
    let (_, execd) = tracker.end_recording(list_key);
    assert_eq!(execd, vec![(Span::encode(QueueKind::Direct, p, g).raw(), g)]);
    assert_eq!(pool.unpin_executed(&[(p, g)]), 1);
    assert_eq!(pool.slots[p as usize].state.load(Acquire), SLOT_FREE);
}

/// Codex Round-3 P1-03: when Direct intervals have been buffered into
/// `CrossQueueTimeline` while Compute is in flight (no compute retired and no
/// watermark drained yet), `classify_line_wall` MUST select `DualPending` (never
/// `SingleQueueDirect`) so buffered Direct spans are never reported twice.
#[test]
fn dual_pending_suppresses_direct_fallback_until_watermark_drains() {
    assert_eq!(classify_line_wall(0, false, false, false), LineWallMode::SingleQueueDirect);
    assert_eq!(classify_line_wall(0, false, true, false), LineWallMode::DualPending);
    assert_eq!(classify_line_wall(2, false, false, false), LineWallMode::DualPending);
    assert_eq!(classify_line_wall(0, true, false, false), LineWallMode::DualDrained);
    assert_eq!(classify_line_wall(0, true, true, false), LineWallMode::DualDrained);
    assert_eq!(classify_line_wall(1, true, true, true), LineWallMode::DualUnreliable);
}

/// Codex P1-03 + Round-2 P1-03: dual-queue calibrated intervals retired on
/// different polls are retained until the common completion watermark
/// `min(direct_done_ns, compute_done_ns)`. Uncalibrated queues (even with equal
/// frequencies!) are strictly rejected so raw GPU ticks never mix into
/// QPC-relative nanoseconds, and exceeding `MAX_RETAINED_TIMELINE_SPANS`
/// clears the buffer and flags `unreliable = true`.
#[test]
fn cross_queue_watermark_merges_intervals_retired_on_different_polls() {
    // Direct queue @ 100 MHz (10 ns/tick), Compute queue @ 25 MHz (40 ns/tick), QPC @ 10 MHz.
    let qpc_freq = 10_000_000u64;
    let qpc_epoch = 1_000_000u64;
    let direct_cal = ClockCalibration {
        gpu_ticks: 1_000_000,
        qpc_ticks: qpc_epoch,
        gpu_freq: 100_000_000,
        qpc_freq,
    };
    let compute_cal = ClockCalibration {
        gpu_ticks: 5_000_000,
        qpc_ticks: qpc_epoch,
        gpu_freq: 25_000_000,
        qpc_freq,
    };
    // Direct runs [0..2000 us] = [1_000_000..1_200_000] ticks @ 100 MHz.
    // Compute runs [1000..3000 us] = [5_025_000..5_075_000] ticks @ 25 MHz.
    let direct = [(1_000_000, 1_200_000)];
    let compute = [(5_025_000, 5_075_000)];

    let mut tl = CrossQueueTimeline::new();

    let clocks = DualQueueClocks {
        direct_cal: Some(direct_cal),
        compute_cal: Some(compute_cal),
        qpc_epoch,
    };

    // Poll 1: only Direct retired while Compute still has backlog -> wait for watermark!
    assert!(tl.push_calibrated(&direct, &[], clocks));
    let d1 = tl.drain_up_to_watermark(0, 1);
    assert_eq!(
        d1,
        TimelineDrain {
            overlap_us: 0,
            wall_us: 0,
            drained_any: false,
            unreliable: false,
        }
    );

    // Poll 2: Compute [1000..3000 us] retires on a LATER poll!
    // Watermark = min(2000, 3000) = 2000 us -> Direct [0..2000] + Compute [1000..2000] drain,
    // leaving Compute [2000..3000] retained.
    assert!(tl.push_calibrated(&[], &compute, clocks));
    let d2 = tl.drain_up_to_watermark(1, 0);
    assert_eq!(
        d2,
        TimelineDrain {
            overlap_us: 1_000,
            wall_us: 2_000,
            drained_any: true,
            unreliable: false,
        }
    );

    // Poll 3: Direct backlog drains to 0 with no newer Direct work -> watermark advances to 3000 us.
    let d3 = tl.drain_up_to_watermark(0, 0);
    assert_eq!(
        d3,
        TimelineDrain {
            overlap_us: 0,
            wall_us: 1_000,
            drained_any: true,
            unreliable: false,
        }
    );
    // Total across all polls: overlap = 1000 us, wall = 3000 us (EXACT).
    assert_eq!(d1.overlap_us + d2.overlap_us + d3.overlap_us, 1_000);
    assert_eq!(d1.wall_us + d2.wall_us + d3.wall_us, 3_000);

    // Missing calibration on either queue (even if both ran at the exact same frequency)
    // MUST be rejected so raw GPU ticks never mix into QPC-relative nanoseconds.
    let mut uncal = CrossQueueTimeline::new();
    assert!(!uncal.push_calibrated(
        &direct,
        &compute,
        DualQueueClocks {
            direct_cal: Some(direct_cal),
            compute_cal: None,
            qpc_epoch,
        },
    ));
    assert!(!uncal.push_calibrated(
        &direct,
        &compute,
        DualQueueClocks {
            direct_cal: None,
            compute_cal: Some(compute_cal),
            qpc_epoch,
        },
    ));

    // Cap overflow (> MAX_RETAINED_TIMELINE_SPANS) MUST clear retained spans and
    // return `unreliable = true` rather than quietly reporting truncated wall time.
    let mut ov = CrossQueueTimeline::new();
    let flood: Vec<(u64, u64)> = (0..=MAX_RETAINED_TIMELINE_SPANS as u64)
        .map(|i| (1_000_000 + i * 10, 1_000_005 + i * 10))
        .collect();
    assert!(ov.push_calibrated(&flood, &[], clocks));
    let drained_ov = ov.drain_up_to_watermark(0, 1);
    assert_eq!(
        drained_ov,
        TimelineDrain {
            overlap_us: 0,
            wall_us: 0,
            drained_any: false,
            unreliable: true,
        }
    );
    assert!(ov.direct_ns.is_empty());
    assert!(ov.compute_ns.is_empty());
}

#[test]
fn name_interner_deduplicates_and_resolves_ids() {
    let mut interner = NameInterner::new();
    let a = interner.intern("xfer_cross_sync");
    let b = interner.intern("hud_draw");
    let a2 = interner.intern("xfer_cross_sync");
    assert_eq!(a, a2);
    assert_ne!(a, b);
    assert_eq!(interner.resolve(a), Some("xfer_cross_sync"));
    assert_eq!(interner.resolve(b), Some("hud_draw"));
}
