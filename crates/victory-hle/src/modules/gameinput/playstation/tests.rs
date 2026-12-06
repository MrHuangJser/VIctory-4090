use super::*;

#[test]
fn automatic_input_prefers_the_remapper_in_any_slot_and_falls_back_to_hid() {
    let physical = PadState {
        buttons: A,
        ..PadState::default()
    };
    let remapped = PadState {
        buttons: Y,
        ..PadState::default()
    };
    let mut assigned = [None; super::super::PADS];
    let none = [None; super::super::PADS];
    let xinput = [None, None, Some(remapped), None];

    assert_eq!(
        slots(Mode::Auto, none, &mut assigned, || vec![(1, physical)])[0],
        Some(physical)
    );
    assert_eq!(
        slots(Mode::Auto, xinput, &mut assigned, || panic!(
            "HID not needed"
        )),
        xinput
    );
    assert_eq!(
        slots(Mode::Off, none, &mut assigned, || panic!("HID disabled")),
        none
    );
    assert_eq!(
        slots(Mode::Auto, none, &mut assigned, || vec![(2, physical)])[0],
        Some(physical)
    );
}

#[test]
fn a_surviving_hid_pad_keeps_its_slot_through_disconnect_and_reconnect() {
    let a = PadState {
        buttons: A,
        ..PadState::default()
    };
    let b = PadState {
        buttons: B,
        ..PadState::default()
    };
    let x = PadState {
        buttons: X,
        ..PadState::default()
    };
    let xinput = [None, Some(x), None, None];
    let mut assigned = [None; super::super::PADS];
    assert_eq!(
        slots(Mode::Both, xinput, &mut assigned, || vec![(7, a), (8, b)]),
        [Some(a), Some(x), Some(b), None]
    );
    assert_eq!(
        slots(Mode::Both, xinput, &mut assigned, || vec![(8, b)]),
        [None, Some(x), Some(b), None]
    );
    assert_eq!(
        slots(Mode::Both, xinput, &mut assigned, || vec![(8, b), (9, a)]),
        [Some(a), Some(x), Some(b), None]
    );
}

#[test]
fn the_pairing_report_holds_the_address() {
    let mut pairing = [0u8; 20];
    pairing[0] = 0x09;
    pairing[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    assert_eq!(mac(&pairing), Some([1, 2, 3, 4, 5, 6]));
    // a pad that answered with nothing cannot be told apart
    assert_eq!(mac(&[0x09; 1]), None);
    assert_eq!(mac(&[0x09, 0, 0, 0, 0, 0, 0]), None);
}

#[test]
fn a_usb_report_reads_as_a_pad() {
    let mut report = [0u8; 64];
    report[0] = 0x01;
    report[1..5].copy_from_slice(&[0, 255, 128, 128]); // left stick: left, down
    report[5] = 255; // L2
    report[8] = 0x20 | 2; // cross, D-pad right
    report[9] = 0x20 | 0x01; // options, L1
    let pad = parse(Sony::DualSense, &report, false).unwrap();
    assert_eq!(pad.buttons, A | RIGHT | MENU | LEFT_SHOULDER);
    assert_eq!(
        (pad.left_x, pad.left_y, pad.left_trigger),
        (-1.0, -1.0, 1.0)
    );
    assert!(pad.right_x.abs() < 0.01 && pad.right_y.abs() < 0.01);
}

#[test]
fn bluetooth_reports_read_one_byte_further_in() {
    let mut report = [0u8; 78];
    report[0] = 0x31;
    report[2..6].copy_from_slice(&[128, 0, 255, 128]); // left up, right right
    report[7] = 255; // R2
    report[9] = 0x80 | 8; // triangle, D-pad centred
    let pad = parse(Sony::DualSense, &report, true).unwrap();
    assert_eq!(pad.buttons, Y);
    assert_eq!(
        (pad.left_y, pad.right_x, pad.right_trigger),
        (1.0, 1.0, 1.0)
    );
    // the same bytes over USB are not a pad report
    assert_eq!(parse(Sony::DualSense, &report, false), None);
}

#[test]
fn the_short_bluetooth_report_reads_too() {
    let mut report = [0u8; 78];
    report[0] = 0x01;
    report[1..5].copy_from_slice(&[128; 4]);
    report[5] = 0x40 | 4; // circle, D-pad down
    report[7] = 0x02; // touchpad click
    report[8] = 128; // L2 halfway
    let pad = parse(Sony::DualSense, &report, true).unwrap();
    assert_eq!(pad.buttons, B | DOWN | VIEW);
    assert!((pad.left_trigger - 0.5).abs() < 0.01);
}

// Ported from VIscosity's hid.rs tests (commit d8db7a0), adapted to
// this reader: sticks centre at 127.5 here, so 128 reads as nearly 0.

/// A DualSense USB report: sticks, triggers, counter, three button
/// bytes, the rest zero.
fn dualsense_usb(sticks: [u8; 4], triggers: [u8; 2], buttons: [u8; 3]) -> Vec<u8> {
    let mut r = vec![0u8; 64];
    r[0] = 0x01;
    r[1..5].copy_from_slice(&sticks);
    r[5..7].copy_from_slice(&triggers);
    r[8..11].copy_from_slice(&buttons);
    r
}

fn at_rest(v: f32) -> bool {
    v.abs() < 0.01
}

#[test]
fn a_dualsense_on_usb_reads_as_a_console_pad() {
    // Cross, R1, Options, D-pad down-left; left stick fully up and
    // left, right stick at rest, L2 full.
    let r = dualsense_usb([0, 0, 128, 128], [255, 0], [0x20 | 5, 0x02 | 0x20, 0]);
    let pad = parse(Sony::DualSense, &r, false).unwrap();
    assert_eq!(pad.buttons, A | RIGHT_SHOULDER | MENU | DOWN | LEFT);
    assert_eq!((pad.left_x, pad.left_y), (-1.0, 1.0));
    assert!(at_rest(pad.right_x) && at_rest(pad.right_y));
    assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 0.0));
}

#[test]
fn a_dualsense_on_bluetooth_reads_in_both_report_forms() {
    // The full report: the USB layout one byte later.
    let usb = dualsense_usb([255, 255, 0, 255], [0, 128], [0x80 | 8, 0x40, 0x02]);
    let mut full = vec![0x31, 0x00];
    full.extend(&usb[1..]);
    full.resize(78, 0);
    let pad = parse(Sony::DualSense, &full, true).unwrap();
    assert_eq!(pad, parse(Sony::DualSense, &usb, false).unwrap());
    assert_eq!(pad.buttons, Y | LEFT_STICK | VIEW);
    assert_eq!(
        (pad.left_x, pad.left_y, pad.right_x, pad.right_y),
        (1.0, -1.0, -1.0, -1.0)
    );
    // The short report before the full ones are asked for: buttons
    // before triggers.
    let short = [0x01, 128, 128, 128, 128, 0x10, 0x01, 0, 0, 255];
    let pad = parse(Sony::DualSense, &short, true).unwrap();
    assert_eq!(pad.buttons, X | UP | LEFT_SHOULDER);
    assert_eq!(pad.right_trigger, 1.0);
}

#[test]
fn a_dualshock_4_reads_on_usb_and_bluetooth() {
    let mut usb = vec![0u8; 64];
    usb[0] = 0x01;
    usb[1..5].copy_from_slice(&[128, 128, 255, 0]);
    usb[5] = 0x40 | 2; // circle, D-pad right
    usb[6] = 0x10 | 0x80; // share, R3
    usb[7] = 0x02; // touchpad click
    usb[8] = 0;
    usb[9] = 255;
    let pad = parse(Sony::DualShock4, &usb, false).unwrap();
    assert_eq!(pad.buttons, B | RIGHT | VIEW | RIGHT_STICK);
    assert_eq!(
        (pad.right_x, pad.right_y, pad.right_trigger),
        (1.0, 1.0, 1.0)
    );
    assert!(at_rest(pad.left_x) && at_rest(pad.left_y) && pad.left_trigger == 0.0);
    // The same 0x01 report on Bluetooth, before the full ones: the 10
    // bytes the pad sends then.
    assert_eq!(parse(Sony::DualShock4, &usb[..10], true), Some(pad));
    // The full Bluetooth report: two bytes further in.
    let mut bt = vec![0x11, 0xC0, 0x00];
    bt.extend(&usb[1..]);
    bt.resize(547, 0);
    assert_eq!(parse(Sony::DualShock4, &bt, true), Some(pad));
    // Reports that are not input state, or too short.
    assert_eq!(parse(Sony::DualShock4, &[0x05, 0, 0], false), None);
    assert_eq!(parse(Sony::DualShock4, &usb[..9], false), None);
    assert_eq!(parse(Sony::DualSense, &[], false), None);
    // A DualShock 4 report is not a DualSense's, nor the other way.
    assert_eq!(parse(Sony::DualSense, &bt, true), None);
    assert_eq!(parse(Sony::DualShock4, &[0x31; 78], true), None);
}

#[test]
fn the_adapter_without_a_pad_reads_as_no_pad() {
    let mut report = [0u8; 64];
    report[0] = 0x01;
    assert!(!dongle_empty(&report));
    report[31] = 0x04;
    assert!(dongle_empty(&report));
    // only the 64-byte USB report says so
    assert!(!dongle_empty(&report[..32]));
}

#[test]
fn a_bluetooth_serial_number_holds_the_address_last_byte_first() {
    let pairing = Some([0x56, 0x34, 0x12, 0xEF, 0xCD, 0xAB]);
    assert_eq!(serial_mac("abcdef123456"), pairing);
    assert_eq!(serial_mac("AB:CD:EF:12:34:56"), pairing);
    assert_eq!(serial_mac("ab-cd-ef-12-34-56"), pairing);
    assert_eq!(serial_mac("000000000000"), None);
    assert_eq!(serial_mac("abcdef12345"), None);
    assert_eq!(serial_mac("abcdef1234567"), None);
    assert_eq!(serial_mac("Wireless Controller"), None);
    assert_eq!(serial_mac(""), None);
}

#[test]
fn the_crc_is_ieee_crc_32() {
    assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
}

#[test]
fn rumble_reports_put_the_motors_where_sony_reads_them() {
    let r = rumble_report(Sony::DualSense, false, 48, 0xFF00, 0x8000);
    assert_eq!(r.len(), 48);
    assert_eq!(&r[..5], &[0x02, 0x03, 0x00, 0x80, 0xFF]);
    let r = rumble_report(Sony::DualShock4, false, 32, 0x1000, 0x2000);
    assert_eq!(r.len(), 32);
    assert_eq!(&r[..6], &[0x05, 0x01, 0x00, 0x00, 0x20, 0x10]);
    // Over Bluetooth the CRC ends the 78-byte report however long the
    // write is.
    for pad in [Sony::DualSense, Sony::DualShock4] {
        for length in [78, 547] {
            let r = rumble_report(pad, true, length, 0xFFFF, 0);
            assert_eq!(r.len(), length);
            let crc = crc32(&[&[0xA2], &r[..74]]);
            assert_eq!(&r[74..78], &crc.to_le_bytes());
            assert!(r[78..].iter().all(|&b| b == 0));
        }
    }
    let r = rumble_report(Sony::DualSense, true, 547, 0xFFFF, 0);
    assert_eq!(&r[..7], &[0x31, 0x00, 0x10, 0x03, 0x00, 0x00, 0xFF]);
    let r = rumble_report(Sony::DualShock4, true, 547, 0xFFFF, 0);
    assert_eq!(&r[..8], &[0x11, 0xC0, 0x00, 0x01, 0x00, 0x00, 0x00, 0xFF]);
}

#[test]
fn sony_pads_are_known_by_vendor_and_product() {
    assert_eq!(Sony::of(0x054C, 0x0CE6), Some(Sony::DualSense));
    assert_eq!(Sony::of(0x054C, 0x0DF2), Some(Sony::DualSense));
    assert_eq!(Sony::of(0x054C, 0x05C4), Some(Sony::DualShock4));
    assert_eq!(Sony::of(0x054C, 0x09CC), Some(Sony::DualShock4));
    assert_eq!(Sony::of(0x054C, 0x0BA0), Some(Sony::DualShock4));
    assert_eq!(Sony::of(0x054C, 0x0268), None); // DualShock 3
    assert_eq!(Sony::of(0x045E, 0x0B12), None);
}

/// With a pad connected: rumbles each PlayStation pad for a second, then
/// prints every change of state for `VICTORY_PAD_SECONDS` (default 20).
#[cfg(windows)]
#[test]
#[ignore = "needs a pad: cargo test -p victory-hle connected_playstation_pads -- --ignored --nocapture"]
fn connected_playstation_pads() {
    use std::time::{Duration, Instant};
    let found = Instant::now();
    while pads().is_empty() && found.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let ids: Vec<u64> = pads().iter().map(|&(id, _)| id).collect();
    eprintln!("PlayStation pads: {ids:?}");
    for &id in &ids {
        rumble(id, 0xFFFF, 0x8000);
    }
    std::thread::sleep(Duration::from_secs(1));
    for &id in &ids {
        rumble(id, 0, 0);
    }
    let seconds = std::env::var("VICTORY_PAD_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut last = Vec::new();
    while Instant::now() < end {
        let now = pads();
        if now != last {
            for (id, pad) in &now {
                eprintln!(
                    "pad {id}: buttons {:#06x} lt {:.2} rt {:.2} left ({:.2}, {:.2}) right ({:.2}, {:.2})",
                    pad.buttons,
                    pad.left_trigger,
                    pad.right_trigger,
                    pad.left_x,
                    pad.left_y,
                    pad.right_x,
                    pad.right_y
                );
            }
            last = now;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}
