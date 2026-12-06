use super::*;

#[test]
fn layouts_match_the_gdk() {
    assert_layout!(PadState, 28, {
        buttons: 0, left_trigger: 4, right_trigger: 8, left_x: 12, left_y: 16, right_x: 20,
        right_y: 24,
    });
    assert_layout!(KeyState, 12, { scan_code: 0, code_point: 4, virtual_key: 8, dead_key: 9 });
    assert_layout!(MouseState, 40, {
        buttons: 0, position_x: 8, position_y: 16, wheel_x: 24, wheel_y: 32,
    });
    assert_layout!(BatteryState, 20, {
        charge_rate: 0, max_charge_rate: 4, remaining_capacity: 8, full_charge_capacity: 12,
        status: 16,
    });
    assert_layout!(DeviceInfo, 320, {
        size: 0, vendor: 4, product: 6, revision: 8, interface: 10, collection: 11, usage: 12,
        versions: 16, id: 32, root_id: 64, family: 96, capabilities: 100, supported_input: 104,
        rumble_motors: 108, rest: 112,
    });
}
