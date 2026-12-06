use super::*;

const CENTER: [u32; 4] = [128, 128, 128, 128];
const RELEASED: u32 = 15;

fn pad(usages: &[u16], hat: u32) -> Reading {
    state(CENTER, [0, 0], hat, usages)
}

#[test]
fn face_buttons_map_as_printed() {
    assert_eq!(pad(&[1], RELEASED).buttons, A);
    assert_eq!(pad(&[2], RELEASED).buttons, B);
    assert_eq!(pad(&[4], RELEASED).buttons, X);
    assert_eq!(pad(&[5], RELEASED).buttons, Y);
}

#[test]
fn shoulders_system_and_stick_clicks_map() {
    assert_eq!(
        pad(&[7, 8, 11, 12, 14, 15], RELEASED).buttons,
        LEFT_SHOULDER | RIGHT_SHOULDER | VIEW | MENU | LEFT_STICK | RIGHT_STICK
    );
    // Unknown usages (assistant, capture) press nothing.
    assert_eq!(pad(&[3, 6, 9, 10, 16, 17], RELEASED).buttons, 0);
}

#[test]
fn hat_directions_run_clockwise_from_up_and_null_is_released() {
    let dirs = [
        UP,
        UP | RIGHT,
        RIGHT,
        DOWN | RIGHT,
        DOWN,
        DOWN | LEFT,
        LEFT,
        UP | LEFT,
    ];
    for (hat, want) in dirs.into_iter().enumerate() {
        assert_eq!(pad(&[], hat as u32).buttons, want, "hat {hat}");
    }
    assert_eq!(pad(&[], 8).buttons, 0);
    assert_eq!(pad(&[], 15).buttons, 0);
}

#[test]
fn sticks_are_centered_signed_and_up_positive() {
    let r = state(CENTER, [0, 0], RELEASED, &[]);
    assert!(r.left_x.abs() < 0.01 && r.left_y.abs() < 0.01);
    assert!(r.right_x.abs() < 0.01 && r.right_y.abs() < 0.01);
    // Full right and full up (HID 0 is up) on the left stick; left and down on the right.
    let r = state([255, 0, 0, 255], [0, 0], RELEASED, &[]);
    assert_eq!((r.left_x, r.left_y), (1.0, 1.0));
    assert_eq!((r.right_x, r.right_y), (-1.0, -1.0));
}

#[test]
fn triggers_run_zero_to_one() {
    let r = state(CENTER, [255, 0], RELEASED, &[]);
    assert_eq!((r.left_trigger, r.right_trigger), (1.0, 0.0));
    let r = state(CENTER, [0, 300], RELEASED, &[]);
    assert_eq!(r.right_trigger, 1.0);
}

/// Not part of the suite: opens the Stadia controller and prints, for 30
/// seconds, every change of the buttons held with the raw usages and the
/// report's bytes. Press each button once to check the table above.
/// `cargo test -p victory-hle --lib stadia -- --ignored --nocapture`
#[test]
#[ignore]
fn shows_what_the_stadia_controller_reports() {
    let paths = device_paths();
    println!("hid interfaces: {}", paths.len());
    match open_pad() {
        Some(pad) => {
            println!(
                "opened a Stadia controller: report length {}; press its buttons",
                pad.input_len
            );
            read_reports(
                &pad,
                Some(std::time::Instant::now() + Duration::from_secs(30)),
            );
        }
        None => {
            println!("no Stadia controller found: is it on, in Bluetooth mode and connected?")
        }
    }
}
