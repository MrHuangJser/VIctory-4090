use super::*;

#[test]
fn layouts_match_the_console() {
    assert_layout!(StreamDesc, 28, {
        kind: 0, options: 4, frames: 8, channels: 12, ir_floats: 16, ir: 20,
    });
    assert_layout!(Status, 16, { submitted: 0, completed: 4, reserved: 8, result: 12 });
    assert_layout!(Command, 32, { gains: 0, input: 8, output: 16, reserved: 24 });
}
