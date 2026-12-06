use super::*;

fn range(min: i32, max: i32, bits: u16) -> Range {
    Range::new(min, max, bits).unwrap()
}

/// A DragonRise-style pad: X Y Z Rz 0..255, an eight-way hat 0..7.
fn dragonrise() -> Shape {
    let byte = range(0, 255, 8);
    Shape {
        axes: [Some(byte), Some(byte), Some(byte), None, None, Some(byte)],
        hat: Some(range(0, 7, 4)),
    }
}

fn at_rest() -> Raw {
    Raw {
        axes: [Some(128), Some(128), Some(128), None, None, Some(128)],
        hat: Some(15),
        ..Raw::default()
    }
}

#[test]
fn a_playstation_look_alike_reads_as_the_console_pad() {
    let shape = dragonrise();
    let mut raw = at_rest();
    let pad = state(&shape, &raw, &Layout::PLAYSTATION);
    assert_eq!(pad.buttons, 0);
    assert!(pad.left_x.abs() < 0.01 && pad.right_y.abs() < 0.01);
    assert_eq!((pad.left_trigger, pad.right_trigger), (0.0, 0.0));
    // Cross, triangle, L1, L2, start; left stick up and left, right
    // stick right; hat down-right.
    raw.buttons = vec![1, 3, 5, 7, 10];
    raw.axes = [Some(0), Some(0), Some(255), None, None, Some(128)];
    raw.hat = Some(3);
    let pad = state(&shape, &raw, &Layout::PLAYSTATION);
    assert_eq!(pad.buttons, A | Y | LEFT_SHOULDER | MENU | RIGHT | DOWN);
    assert_eq!((pad.left_x, pad.left_y, pad.right_x), (-1.0, 1.0, 1.0));
    assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 0.0));
}

#[test]
fn rx_and_ry_are_the_right_stick_without_z_and_rz() {
    // A Switch Pro Controller over Bluetooth: X Y Rx Ry, 16 bits.
    let word = range(0, 65535, 16);
    let shape = Shape {
        axes: [Some(word), Some(word), None, Some(word), Some(word), None],
        hat: Some(range(0, 7, 4)),
    };
    let raw = Raw {
        axes: [Some(32768), Some(32768), None, Some(0), Some(65535), None],
        hat: Some(8),
        buttons: vec![1, 4],
        ..Raw::default()
    };
    let pad = state(&shape, &raw, &Layout::NINTENDO);
    assert_eq!(pad.buttons, A | Y);
    assert_eq!((pad.right_x, pad.right_y), (-1.0, -1.0));
    assert!(pad.left_x.abs() < 0.01);
}

#[test]
fn z_alone_is_both_triggers_and_rx_ry_beside_z_rz_are_the_triggers() {
    let signed = range(-32768, 32767, 16);
    let shape = Shape {
        axes: [
            Some(signed),
            Some(signed),
            Some(signed),
            Some(signed),
            Some(signed),
            None,
        ],
        hat: None,
    };
    let mut raw = Raw {
        axes: [Some(0), Some(0), Some(32767), Some(0), Some(0), None],
        ..Raw::default()
    };
    let pad = state(&shape, &raw, &Layout::DIRECTINPUT);
    assert!((pad.left_trigger - 1.0).abs() < 0.01 && pad.right_trigger == 0.0);
    raw.axes[2] = Some(-32768);
    let pad = state(&shape, &raw, &Layout::DIRECTINPUT);
    assert!(pad.left_trigger == 0.0 && (pad.right_trigger - 1.0).abs() < 0.01);
    // Z and Rz the right stick, Rx and Ry the triggers.
    let byte = range(0, 255, 8);
    let shape = Shape {
        axes: [Some(byte); AXES],
        hat: None,
    };
    let raw = Raw {
        axes: [Some(128), Some(128), Some(255), Some(255), Some(0), Some(0)],
        ..Raw::default()
    };
    let pad = state(&shape, &raw, &Layout::DIRECTINPUT);
    assert_eq!((pad.right_x, pad.right_y), (1.0, 1.0));
    assert_eq!((pad.left_trigger, pad.right_trigger), (1.0, 0.0));
}

#[test]
fn hats_read_in_eighths_or_quarters_and_out_of_range_is_the_centre() {
    let eight = range(0, 7, 4);
    assert_eq!(hat(eight, 0), UP);
    assert_eq!(hat(eight, 5), DOWN | LEFT);
    assert_eq!(hat(eight, 8), 0);
    assert_eq!(hat(eight, 15), 0);
    // From 1, as some pads count.
    let from_one = range(1, 8, 4);
    assert_eq!(hat(from_one, 1), UP);
    assert_eq!(hat(from_one, 8), LEFT | UP);
    assert_eq!(hat(from_one, 0), 0);
    let four = range(0, 3, 2);
    assert_eq!(hat(four, 1), RIGHT);
    assert_eq!(hat(four, 3), LEFT);
}

#[test]
fn ranges_read_signed_values_and_unsigned_maxima_given_as_negative() {
    let signed = range(-128, 127, 8);
    assert_eq!(signed.value(0xFF), -1);
    assert_eq!(signed.value(0x80), -128);
    assert_eq!(signed.stick(-128), -1.0);
    // 255 in 8 bits given as -1.
    let unsigned = range(0, -1, 8);
    assert_eq!(
        (unsigned.min, unsigned.max, unsigned.signed),
        (0, 255, false)
    );
    assert_eq!(unsigned.value(0xFF), 255);
    assert_eq!(unsigned.stick(255), 1.0);
    let word = range(0, -1, 16);
    assert_eq!(word.max, 65535);
    // Empty ranges are no range.
    assert_eq!(Range::new(5, 5, 8), None);
    // Bits beyond the value's are not its.
    assert_eq!(range(0, 255, 8).value(0x1FF), 255);
}

#[test]
fn the_button_layout_can_be_set() {
    assert_eq!(
        Layout::parse(" 2, 3,1,4,5,6,7,8,9,10,11,12"),
        Some(Layout::DIRECTINPUT)
    );
    let dpad = Layout::parse("3,2,4,1,5,6,7,8,9,10,11,12,13,14,15,16").unwrap();
    assert_eq!(dpad.text(), "3,2,4,1,5,6,7,8,9,10,11,12,13,14,15,16");
    assert_eq!(Layout::PLAYSTATION.text(), "3,2,4,1,5,6,7,8,9,10,11,12");
    assert_eq!(Layout::parse("1,2,3"), None);
    assert_eq!(Layout::parse("a,b,c,d,e,f,g,h,i,j,k,l"), None);
    assert_eq!(Layout::parse(""), None);
    // D-pad buttons.
    let raw = Raw {
        buttons: vec![13, 16],
        ..Raw::default()
    };
    assert_eq!(state(&Shape::default(), &raw, &dpad).buttons, UP | RIGHT);
    // 0 is no button.
    let none = Layout::parse("0,0,0,0,0,0,0,0,0,0,0,0").unwrap();
    assert_eq!(state(&Shape::default(), &raw, &none).buttons, 0);
}

#[test]
fn axes_resting_away_from_the_centre_are_not_sticks() {
    // A flight stick: X Y Z (throttle, at its bottom) Rz (twist).
    let shape = dragonrise();
    assert!(off_centre(&shape, 2, 0));
    assert!(off_centre(&shape, 2, 255));
    assert!(!off_centre(&shape, 2, 128));
    assert!(!off_centre(&shape, 0, 140));
    // Rx and Ry beside Z and Rz are triggers: at rest at an end.
    let byte = range(0, 255, 8);
    let six = Shape {
        axes: [Some(byte); AXES],
        hat: None,
    };
    assert!(!off_centre(&six, 3, 0) && !off_centre(&six, 4, 0));
    assert!(off_centre(&six, 5, 0));
    // Without Z and Rz, Rx and Ry are the right stick.
    let mut four = six;
    four.axes[2] = None;
    four.axes[5] = None;
    assert!(off_centre(&four, 3, 0));
    // An axis the pad does not have is never off.
    assert!(!off_centre(&four, 2, 0));
}

#[test]
fn layouts_by_vendor() {
    assert_eq!(Layout::for_pad(0x0079), Layout::PLAYSTATION);
    assert_eq!(Layout::for_pad(0x046D), Layout::DIRECTINPUT);
    assert_eq!(Layout::for_pad(0x057E), Layout::NINTENDO);
}

#[test]
fn desktop_buttons_are_start_select_and_the_d_pad() {
    let raw = Raw {
        desktop: vec![USAGE_START, 0x90, 0x93],
        ..Raw::default()
    };
    assert_eq!(
        state(&Shape::default(), &raw, &Layout::PLAYSTATION).buttons,
        MENU | UP | LEFT
    );
}

#[test]
fn a_monitor_line_names_numbers_and_console_buttons() {
    let shape = dragonrise();
    let mut raw = at_rest();
    raw.buttons = vec![3];
    let pad = state(&shape, &raw, &Layout::PLAYSTATION);
    let text = line(&shape, &raw, &pad);
    assert!(text.starts_with("buttons [3], X +0.00"), "{text}");
    assert!(text.contains("->  A  ("), "{text}");
}
