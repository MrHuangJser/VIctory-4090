use super::*;

#[test]
fn registry_value_to_dark() {
    assert!(apps_use_dark(Some(0)));
    assert!(!apps_use_dark(Some(1)));
    assert!(!apps_use_dark(None));
}

#[test]
fn switch_parsing() {
    assert_eq!(Mode::parse(None), Mode::Auto);
    assert_eq!(Mode::parse(Some("auto")), Mode::Auto);
    assert_eq!(Mode::parse(Some("")), Mode::Auto);
    assert_eq!(Mode::parse(Some("1")), Mode::Dark);
    assert_eq!(Mode::parse(Some(" 0 ")), Mode::Off);
}

#[test]
fn what_the_caption_should_be() {
    assert_eq!(wants_dark(Mode::Off, Some(0)), None);
    assert_eq!(wants_dark(Mode::Dark, Some(1)), Some(true));
    assert_eq!(wants_dark(Mode::Auto, Some(0)), Some(true));
    assert_eq!(wants_dark(Mode::Auto, Some(1)), Some(false));
    assert_eq!(wants_dark(Mode::Auto, None), Some(false));
}

#[test]
fn theme_setting_name() {
    let name: Vec<u16> = "ImmersiveColorSet".encode_utf16().collect();
    assert!(is_theme_setting(&name));
    let other: Vec<u16> = "intl".encode_utf16().collect();
    assert!(!is_theme_setting(&other));
    assert!(!is_theme_setting(&[]));
}
