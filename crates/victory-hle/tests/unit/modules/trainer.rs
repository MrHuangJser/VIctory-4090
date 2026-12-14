use super::*;

#[test]
fn menu_chord_must_come_from_one_controller() {
    assert_eq!((decode(LEFT_SHOULDER) | decode(UP)) & MENU, 0);
    assert_ne!(decode(LEFT_SHOULDER | UP) & MENU, 0);
    assert_eq!(decode(DOWN | B), NEXT | BACK);
}

#[test]
fn limits_apply_only_in_their_own_context_and_never_create_buttons() {
    let pad = PadState {
        left_x: 1.0,
        left_y: -1.0,
        right_trigger: 0.8,
        right_x: 0.8,
        right_y: -0.1,
        buttons: UP,
        ..Default::default()
    };
    let flags = u32::from_le_bytes([50, 25, 200, 0]);
    let foot = scaled(pad, VehicleSeat::None, flags);
    assert_eq!((foot.left_x, foot.left_y, foot.right_trigger), (0.5, -0.5, 0.8));
    assert_eq!((foot.right_x, foot.right_y, foot.buttons), (1.0, -0.2, UP));
    let drive = scaled(pad, VehicleSeat::Driver, flags);
    assert_eq!((drive.left_x, drive.right_trigger), (1.0, 0.25));
    assert_eq!(scaled(pad, VehicleSeat::Passenger, flags).right_trigger, 0.8);
    assert_eq!(scaled(pad, VehicleSeat::AircraftPilot, flags).right_trigger, 0.8);
    assert_eq!(scaled(pad, VehicleSeat::None, u32::from_le_bytes([100, 100, 100, 0])), pad);
}
