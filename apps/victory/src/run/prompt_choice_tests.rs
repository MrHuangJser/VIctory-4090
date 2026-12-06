use super::keyboard_selected_by;

/// Keys only when keyboard is selected; a pad setting or nothing set gives the Xbox pictures.
#[test]
fn keys_only_when_keyboard_is_selected() {
    assert!(keyboard_selected_by(Some("keyboard"), None));
    assert!(keyboard_selected_by(None, Some("1")));
    assert!(keyboard_selected_by(Some("gamepad"), Some("1")));
    assert!(!keyboard_selected_by(None, None));
    assert!(!keyboard_selected_by(Some("gamepad"), None));
    assert!(!keyboard_selected_by(Some("dualsense"), Some("0")));
}
