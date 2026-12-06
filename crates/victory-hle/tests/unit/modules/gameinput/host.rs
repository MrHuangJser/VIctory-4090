use super::*;

#[test]
fn live_key_lines() {
    let t = Instant::now();
    let k = live_line("Enter", t).unwrap();
    assert_eq!((k.vk, k.from, k.hold), (0x0D, t, Duration::from_millis(200)));
    let k = live_line("  w 3  ", t).unwrap();
    assert_eq!((k.vk, k.hold), (b'W', Duration::from_secs(3)));
    let k = live_line("Up 0.5 2", t).unwrap();
    assert_eq!((k.vk, k.from, k.hold), (0x26, t + Duration::from_secs(2), Duration::from_millis(500)));
    // Holds are kept to a minute; unknown keys and bad numbers say nothing or fall back.
    assert_eq!(live_line("S 999", t).unwrap().hold, Duration::from_secs(60));
    assert_eq!(live_line("D x", t).unwrap().hold, Duration::from_millis(200));
    assert!(live_line("Shift", t).is_none());
    assert!(live_line("", t).is_none());
}

#[test]
fn keys_from_the_world() {
    let t = Instant::now();
    let world = t + Duration::from_secs(90);
    // VICTORY_KEYS: from input's start, or from the world (nothing before it).
    assert_eq!(script_base(t, None, false), Some(t));
    assert_eq!(script_base(t, Some(world), false), Some(t));
    assert_eq!(script_base(t, None, true), None);
    assert_eq!(script_base(t, Some(world), true), Some(world));
}

#[test]
fn all_physical_pad_slots_share_one_idle_reset_per_second() {
    let mut activity = PadActivity::default();
    let start = Instant::now();
    let pressed = Some(PadState {
        buttons: A,
        ..Default::default()
    });
    let pads = [None, pressed, pressed, None];
    let mut resets = 0;
    for (ms, expected) in [(0, 1), (999, 1), (1000, 2)] {
        let first = activity.first_pad(
            &pads,
            || start + Duration::from_millis(ms),
            || true,
            || resets += 1,
            Vec::new,
        );
        assert_eq!(first, None);
        assert_eq!(resets, expected);
    }
}

#[test]
fn pad_idle_reset_uses_normalized_xinput_thresholds() {
    let quiet = PadState {
        left_x: 7848.0 / 32767.0,
        right_y: -8689.0 / 32767.0,
        left_trigger: 30.0 / 255.0,
        right_trigger: 29.0 / 255.0,
        ..Default::default()
    };
    let mut activity = PadActivity::default();
    for pads in [[None; PADS], [Some(quiet); PADS]] {
        assert_eq!(
            activity.first_pad(
                &pads,
                Instant::now,
                || true,
                || panic!("idle input reset the timers"),
                Vec::new,
            ),
            pads[0]
        );
    }
    for pad in [
        PadState {
            left_x: 7850.0 / 32767.0,
            ..quiet
        },
        PadState {
            right_y: -8690.0 / 32767.0,
            ..quiet
        },
        PadState {
            left_trigger: 31.0 / 255.0,
            ..quiet
        },
        PadState {
            right_trigger: 31.0 / 255.0,
            ..quiet
        },
        PadState {
            left_x: 0.2,
            left_y: 0.2,
            ..quiet
        },
    ] {
        assert!(pad_active(pad));
    }
}

#[test]
fn a_background_pad_does_not_reset_idle_or_delay_the_first_foreground_reset() {
    let mut activity = PadActivity::default();
    let now = Instant::now();
    let pad = Some(PadState {
        buttons: B,
        ..Default::default()
    });
    let pads = [pad, None, None, None];
    let mut resets = 0;
    for (foreground, expected) in [(false, 0), (true, 1)] {
        let first = activity.first_pad(&pads, || now, || foreground, || resets += 1, Vec::new);
        assert_eq!(first, pad);
        assert_eq!(resets, expected);
    }
}

#[test]
fn scripted_buttons_are_delivered_without_resetting_idle() {
    let mut activity = PadActivity::default();
    let pads = [Some(PadState::default()), None, None, None];
    let first = activity.first_pad(
        &pads,
        Instant::now,
        || true,
        || panic!("a scripted button reset the timers"),
        || vec![0x0D], // Enter -> A
    );
    assert_eq!(
        first,
        Some(PadState {
            buttons: A,
            ..Default::default()
        })
    );
    assert_eq!(pads[0], Some(PadState::default()));
}

#[test]
fn host_pads_convert_to_console_pads() {
    let pad = XINPUT_GAMEPAD {
        wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT,
        bLeftTrigger: 255,
        sThumbLX: -32768,
        sThumbLY: 32767,
        ..Default::default()
    };
    let state = convert(&pad);
    assert_eq!(state.buttons, A | MENU | LEFT);
    assert_eq!(
        (
            state.left_trigger,
            state.left_x,
            state.left_y,
            state.right_x
        ),
        (1.0, -1.0, 1.0, 0.0)
    );
}
