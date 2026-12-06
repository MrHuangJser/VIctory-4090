use super::*;

#[test]
fn layouts_match_the_console() {
    assert_layout!(ShapeContexts, 96, { counts: 0, arrays: 24, apu: 72 });
    assert_layout!(Message, 28, { kind: 0, dropped: 4, usec: 8, data: 12 });
}
