use super::*;

/// The button dialog's template lays out the items it says it has.
#[test]
fn a_button_dialog_template_is_whole() {
    let mut t = Template::new("Title", 2, [260, 96]);
    t.item(0, [7, 7, 246, 60], 0xffff, 0x82, "Content");
    t.item(
        wm::BS_DEFPUSHBUTTON as u32,
        [183, 74, 70, 14],
        1000,
        0x80,
        "OK",
    );
    let words = t.words();
    // Style, extended style, then the item count in the low half.
    assert_eq!(words[2] & 0xffff, 2);
    assert_eq!(t.0.len().div_ceil(2), words.len());
}

#[test]
fn a_button_command_before_init_is_ignored() {
    assert_eq!(
        buttons_procedure(std::ptr::null_mut(), wm::WM_COMMAND, 1000, 0),
        0
    );
}

#[test]
fn command_before_init_is_ignored() {
    assert_eq!(
        procedure(std::ptr::null_mut(), wm::WM_COMMAND, wm::IDOK as WPARAM, 0,),
        0
    );
}
