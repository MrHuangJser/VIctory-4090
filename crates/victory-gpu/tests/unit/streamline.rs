use super::*;

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn reset_gate() {
    MOVIE_PLANE_UNTIL_FRAME.store(0, Relaxed);
    BINK_IDLE_UNTIL_FRAME.store(0, Relaxed);
    BINK_IDLE_UNTIL_MS.store(0, Relaxed);
    BINK_MOVIES_OPEN.store(0, Relaxed);
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LAST_SCENE_NOTE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// An in-world Bink video decodes every frame while the 3D scene is upscaled: that is
/// play, and frame generation stays on (#1579). Once the scene stops (a full-screen
/// movie), the gate holds it off again.
#[test]
fn an_upscaled_scene_keeps_frame_generation_on_through_in_world_bink() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    bink_movie_opened();
    note_bink_movie();
    let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    let now = crate::host::now_ms();
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = Some((0, [1280, 720], [2560, 1440], 0, std::time::Instant::now()));
    assert!(!take_movie_plane_at(until - 1, now));
    let long_ago = std::time::Instant::now().checked_sub(std::time::Duration::from_millis(SCENE_UPSCALED_MS + 50));
    *LAST_UPSCALE.lock().unwrap_or_else(|e| e.into_inner()) = long_ago.map(|at| (0, [1280, 720], [2560, 1440], 0, at));
    assert!(take_movie_plane_at(until - 1, now));
    reset_gate();
}

#[test]
fn a_late_movie_note_does_not_shorten_an_earlier_lease() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_movie_plane_at(10);
    note_movie_plane_at(1);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 10 + MOVIE_PLANE_HOLD_FRAMES);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 10 + BINK_IDLE_HOLD_FRAMES);
    reset_gate();
}

/// The latest retest refreshed the movie gate from ordinary A8 UI alpha
/// textures on nearly every frame, with no movie open. Such a note must
/// hold neither the short lease nor the long Bink-idle lease.
#[test]
fn an_alpha_plane_without_a_bink_movie_does_not_hold_the_gate() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_alpha_plane_at(10);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 0);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
    assert!(!take_movie_plane(10));
    reset_gate();
}

/// The exact `R8_UNORM` plane upload uses the dedicated decoder buffer,
/// which ordinary one-byte UI textures can also match. It is no more a
/// movie sign than the A8 near-match unless a Bink movie is open.
#[test]
fn a_plane_upload_without_a_bink_movie_does_not_hold_the_gate() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_plane_upload_at(10);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 0);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
    assert!(!take_movie_plane(10));
    reset_gate();
}

/// With a movie open, an alpha plane still bridges the last few uploads,
/// but must not extend the 1,200-present Bink idle lease: a Bink handle
/// that stays open after the last frame would otherwise keep FG off for
/// the whole run as UI textures refreshed.
#[test]
fn an_alpha_plane_of_an_open_bink_movie_extends_only_the_short_lease() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    BINK_MOVIES_OPEN.store(1, Relaxed);
    note_alpha_plane_at(10);
    assert_eq!(MOVIE_PLANE_UNTIL_FRAME.load(Acquire), 10 + MOVIE_PLANE_HOLD_FRAMES);
    assert_eq!(BINK_IDLE_UNTIL_FRAME.load(Acquire), 0);
    assert!(take_movie_plane(10 + MOVIE_PLANE_HOLD_FRAMES));
    assert!(!take_movie_plane(11 + MOVIE_PLANE_HOLD_FRAMES));
    reset_gate();
}

/// The fresh retest's movie gate: one long Bink handle stayed open, and
/// every present after the retire was classed as a movie forever. The
/// open count is still kept for diagnostics; only the idle lease expires.
#[test]
fn an_idle_bink_handle_stops_holding_the_gate() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_bink_movie();
    BINK_MOVIES_OPEN.store(1, Relaxed);
    let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    assert!(take_movie_plane(until), "the last movie frame must still be held off");
    assert!(!take_movie_plane(until + 1), "an idle handle must not latch the gate forever");
    // Diagnostics still see the handle.
    assert_eq!(BINK_MOVIES_OPEN.load(Acquire), 1);
    reset_gate();
}

/// The new retest held 13-15 presents off every second after the movie
/// closed with 0 Bink signs: 1,200 presents is ~100 s at gameplay's 12
/// presents/s. The wall-clock half must end that tail at 5 s, before the
/// frame half would, while still holding the queued presents taken before
/// the last sign.
#[test]
fn an_idle_bink_lease_expires_by_clock_before_its_frame_count() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_bink_movie();
    let until_frame = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    let until_ms = BINK_IDLE_UNTIL_MS.load(Acquire);
    assert!(until_frame > MOVIE_PLANE_HOLD_FRAMES);
    assert!(take_movie_plane_at(until_frame - 1, until_ms - 1));
    assert!(!take_movie_plane_at(until_frame - 1, until_ms + 1));
    reset_gate();
}

/// A skipped movie is held on its last frame and returns before the
/// wrapper's normal sign; each wrapped call must keep renewing the lease.
#[test]
fn late_signs_extend_the_idle_lease_without_shortening_it() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_gate();
    note_movie_plane_at(10);
    note_movie_plane_at(10 + BINK_IDLE_HOLD_FRAMES - MOVIE_PLANE_HOLD_FRAMES);
    let until = BINK_IDLE_UNTIL_FRAME.load(Acquire);
    assert_eq!(until, 10 + 2 * BINK_IDLE_HOLD_FRAMES - MOVIE_PLANE_HOLD_FRAMES);
    assert!(take_movie_plane(until));
    assert!(!take_movie_plane(until + 1));
    reset_gate();
}

/// `P0-A6` + `P2`: directly invokes production [`resolve_present_inputs`]
/// verifying that an empty `Captured` snapshot and `FrameGenerationDisabled`
/// NEVER invoke the global `SUBMITTED` lookup closure, while `SynchronousLookup`
/// does.
#[test]
fn w1_present_input_mode_empty_capture_never_falls_back_to_global() {
    let mut sync_called = false;
    let (wanted, video, fresh, hudless) = resolve_present_inputs(
        PresentInputMode::SynchronousLookup,
        true,
        || {
            sync_called = true;
            (3, None, None)
        },
    );
    assert!(sync_called, "SynchronousLookup must invoke the synchronous lookup path");
    assert_eq!((wanted, video, fresh.is_some(), hudless.is_some()), (3, true, false, false));

    let (wanted, video, fresh, hudless) = resolve_present_inputs(
        PresentInputMode::FrameGenerationDisabled,
        true,
        || panic!("FrameGenerationDisabled must NEVER invoke global SUBMITTED lookup"),
    );
    assert_eq!((wanted, video, fresh.is_some(), hudless.is_some()), (0, true, false, false));

    let empty_cap = PresentInputMode::Captured(Box::new(CapturedFgInputs {
        fresh: None,
        hudless: None,
        wanted: 2,
        video: false,
    }));
    let (wanted, video, fresh, hudless) = resolve_present_inputs(
        empty_cap,
        true,
        || panic!("empty Captured snapshot must NEVER fall back to global SUBMITTED lookup"),
    );
    assert_eq!((wanted, video, fresh.is_some(), hudless.is_some()), (2, false, false, false));
}

/// `P0-1 (A7)`: 4-slot ownership-stateful `HudlessSlotMachine` enforces
/// `Available -> Recording -> Submitted -> ReservedForPresent -> Available`,
/// skips gracefully when full, NEVER steals `Recording` slots by copy-ID age,
/// releases unsubmitted recordings only on explicit `cancel_recording`, and
/// retires superseded `Submitted` slots strictly by GPU fence (`Retiring`).
#[test]
fn w1_hudless_slot_machine_ownership_lifecycle_and_full_pool_graceful_skip() {
    let mut m = HudlessSlotMachine::new(1);
    let target_a = 0x1000usize;
    let target_b = 0x2000usize;

    // Acquire all 4 slots across targets.
    let s0 = m.acquire_for_recording(1, target_a, 0).unwrap();
    let s1 = m.acquire_for_recording(2, target_b, 0).unwrap();
    let s2 = m.acquire_for_recording(3, target_a, 0).unwrap();
    let s3 = m.acquire_for_recording(4, target_b, 0).unwrap();
    assert_eq!([s0, s1, s2, s3], [0, 1, 2, 3]);

    // Pool is full (4/4): even a huge copy_id gap MUST NEVER steal an active
    // `Recording` slot (`P0-1`: age-based stealing removed).
    assert_eq!(m.acquire_for_recording(5, target_a, 0), None);
    assert_eq!(m.acquire_for_recording(10_000, target_a, 0), None);
    assert_eq!(
        m.states[3],
        HudlessSlotState::Recording { copy_id: 4, target: target_b }
    );

    // Submit copies 1 (fence 10), 2 (fence 11), 3 with un-retirable `u64::MAX`
    // placeholder (`P0-1`: real fence bound only after `ExecuteCommandLists` + `Signal`);
    // leave 4 Recording.
    assert!(m.mark_submitted(1, 10));
    assert!(m.mark_submitted(2, 11));
    assert!(m.mark_submitted(3, u64::MAX));
    assert!(!m.mark_submitted(99, 13));

    // Reserve for `target_a` while GPU is at fence 10: picks oldest copy (`1`
    // in slot 0) and moves superseded `Submitted` copy (`3` in slot 2, fence `u64::MAX`)
    // to `Retiring { copy_id: 3, retire_fence: u64::MAX }`.
    assert_eq!(m.reserve_for_present(target_a, 10), Some((0, 1)));
    assert_eq!(
        m.states[0],
        HudlessSlotState::ReservedForPresent { copy_id: 1, target: target_a }
    );
    assert_eq!(
        m.states[2],
        HudlessSlotState::Retiring { copy_id: 3, retire_fence: u64::MAX }
    );

    // While `retire_fence == u64::MAX`, slot 2 MUST NEVER be reclaimed for any
    // completed fence value (even huge ones)!
    assert_eq!(m.acquire_for_recording(6, target_a, 999_999), None);

    // Once `ExecuteCommandLists` + `Signal` succeeds with real fence 12,
    // `set_submit_fence(3, 12)` updates even an already-superseded `Retiring` slot!
    assert!(m.set_submit_fence(3, 12));
    assert_eq!(
        m.states[2],
        HudlessSlotState::Retiring { copy_id: 3, retire_fence: 12 }
    );

    // Slot 2 cannot be acquired while fence < 12 or device lost (`u64::MAX`).
    assert_eq!(m.acquire_for_recording(6, target_a, 11), None);
    assert_eq!(m.acquire_for_recording(6, target_a, u64::MAX), None);

    // Once direct fence reaches 12, `Retiring` slot 2 is safely reclaimed!
    assert_eq!(m.acquire_for_recording(6, target_a, 12), Some(2));
    assert!(m.cancel_recording(6));
    assert_eq!(m.states[2], HudlessSlotState::Available);

    // Stale `pool_gen` (resize) or mismatched `copy_id` cannot release slot 0!
    assert!(!m.release_reserved(999, 0, 1));
    assert!(!m.release_reserved(1, 0, 99));
    assert_eq!(
        m.states[0],
        HudlessSlotState::ReservedForPresent { copy_id: 1, target: target_a }
    );

    // Matching `(pool_gen, slot, copy_id)` releases slot 0 cleanly to `Available`.
    assert!(m.release_reserved(1, 0, 1));
    assert_eq!(m.states[0], HudlessSlotState::Available);

    // Unsubmitted `Recording` in slot 3 (`copy_id = 4`) is released ONLY via
    // explicit `cancel_recording(4)` (from `HostList::reset` / `Drop`).
    assert!(!m.cancel_recording(999));
    assert_eq!(
        m.states[3],
        HudlessSlotState::Recording { copy_id: 4, target: target_b }
    );
    assert!(m.cancel_recording(4));
    assert_eq!(m.states[3], HudlessSlotState::Available);
}

/// `P0-2 (A4/A7)`: production [`fg_inputs_ready_to_reap`] strictly separates
/// unavailable Streamline fences from confirmed completions and rejects
/// device-lost `u64::MAX` values.
#[test]
fn w1_sl_fence_status_distinguishes_unavailable_from_confirmed_complete() {
    // Unavailable Streamline fence is NEVER complete without conservative settle!
    assert!(!fg_inputs_ready_to_reap(SlFenceCheck::Unavailable, true, false));
    assert!(!fg_inputs_ready_to_reap(SlFenceCheck::Unavailable, false, true));
    assert!(fg_inputs_ready_to_reap(SlFenceCheck::Unavailable, true, true));

    // Tracked Streamline fence requires both direct_done AND valid sl completed >= target.
    assert!(!fg_inputs_ready_to_reap(
        SlFenceCheck::Tracked { completed: 9, target: 10 },
        true,
        true
    ));
    assert!(!fg_inputs_ready_to_reap(
        SlFenceCheck::Tracked { completed: u64::MAX, target: 10 },
        true,
        true
    ));
    assert!(!fg_inputs_ready_to_reap(
        SlFenceCheck::Tracked { completed: 10, target: 10 },
        false,
        false
    ));
    assert!(fg_inputs_ready_to_reap(
        SlFenceCheck::Tracked { completed: 10, target: 10 },
        true,
        false
    ));

    // NotRequired (FG off / retired old pool) is gated solely by direct_done.
    assert!(!fg_inputs_ready_to_reap(SlFenceCheck::NotRequired, false, true));
    assert!(fg_inputs_ready_to_reap(SlFenceCheck::NotRequired, true, false));
}

#[test]
fn reflex_cpu_bound_pauses_resumes_and_applies_128_frame_backoff_with_decay() {
    let mut state = ReflexCpuBound::new();
    assert!(!state.is_paused());
    assert_eq!(state.need, REFLEX_CALM_FRAMES);

    // First 15 frames fill the 16-frame rolling window without triggering pause.
    for _ in 0..15 {
        assert_eq!(state.record_frame(50, 0), None);
    }
    assert!(!state.is_paused());

    // 32 consecutive calm frames (< 88% mean GPU busy) pause Reflex sleep.
    for _ in 0..31 {
        assert_eq!(state.record_frame(50, 0), None);
    }
    assert_eq!(state.record_frame(50, 0), Some(ReflexChange::Paused));
    assert!(state.is_paused());

    // Fill window to 14x100 + 2x50 -> mean = 1500/16 = 93% (< 96%), streak stays 0.
    for _ in 0..14 {
        assert_eq!(state.record_frame(100, 0), None);
    }
    // Next 4 calls hit mean >= 96% (96%, 100%, 100%, 100%): resumes on the 4th consecutive reading.
    assert_eq!(state.record_frame(100, 0), None);
    assert_eq!(state.record_frame(100, 0), None);
    assert_eq!(state.record_frame(100, 0), None);
    assert_eq!(state.record_frame(100, 0), Some(ReflexChange::Resumed));
    assert!(!state.is_paused());
    // Short paused stretch (< 240 frames) doubles backoff `need`: 32 -> 64.
    assert_eq!(state.need, 64);

    // Backoff doubles again up to 128 cap on another short stretch.
    for _ in 0..16 {
        let _ = state.record_frame(50, 0);
    }
    let mut paused_again = false;
    for _ in 0..64 {
        if state.record_frame(50, 0) == Some(ReflexChange::Paused) {
            paused_again = true;
            break;
        }
    }
    assert!(paused_again);
    // Immediate GPU wait >= 2 ms resumes right away and doubles 64 -> 128.
    assert_eq!(state.record_frame(50, 2_500), Some(ReflexChange::Resumed));
    assert_eq!(state.need, 128);

    // 128 calm frames decay `need` back down toward 32.
    assert_eq!(state.record_frame(50, 0), None);
    for _ in 0..127 {
        let _ = state.record_frame(50, 0);
    }
    // After 128 calm frames `need` halved to 64 (and calm >= 64 triggers pause).
    assert!(state.need <= 64);
}

#[test]
fn reflex_sl_sleep_policy_and_markers_opt_default() {
    assert!(!parse_reflex_markers_opt(None));
    assert!(!parse_reflex_markers_opt(Some("0")));
    assert!(parse_reflex_markers_opt(Some("1")));
    assert!(parse_reflex_markers_opt(Some("on")));

    assert_eq!(parse_sl_sleep(None), SlSleep::Auto);
    assert_eq!(parse_sl_sleep(Some("auto")), SlSleep::Auto);
    assert_eq!(parse_sl_sleep(Some("1")), SlSleep::On);
    assert_eq!(parse_sl_sleep(Some("0")), SlSleep::Off);

    // Auto skips sleep on uncapped FG, non-FG single-authority cap, or CPU-bound pause.
    assert!(should_sl_sleep(SlSleep::Auto, false, false, false));
    assert!(!should_sl_sleep(SlSleep::Auto, false, false, true));
    assert!(!should_sl_sleep(SlSleep::Auto, true, false, false));
    assert!(!should_sl_sleep(SlSleep::Auto, false, true, false));
    assert!(should_sl_sleep(SlSleep::Auto, false, true, true));
    assert!(!should_sl_sleep(SlSleep::Off, false, false, false));
    assert!(should_sl_sleep(SlSleep::On, false, true, false));
    assert!(should_sl_sleep(SlSleep::On, false, false, true));
    assert!(!should_sl_sleep(SlSleep::On, true, true, false));
}
