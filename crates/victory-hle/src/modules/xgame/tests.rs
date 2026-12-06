use super::*;
use crate::modules::xgameruntime::method;

#[test]
fn the_title_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::TITLE_VTABLE, 6);
}

#[test]
fn the_features_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::FEATURES_VTABLE, 4);
}

#[test]
fn the_invites_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::INVITES_VTABLE, 8);
}

#[test]
fn the_events_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::EVENTS_VTABLE, 4);
}

#[test]
fn a_relaunch_keeps_our_options() {
    let ours: Vec<std::ffi::OsString> =
        ["run", "G:/game.exe", "--execute", "--console", "series-s", "--", "-old"]
            .map(Into::into)
            .into();
    let current = std::ffi::OsStr::new("G:/game.exe");
    let again = relaunch_args(ours.clone(), current, "G:/game.exe", " -config=x  -y ");
    let expected = ["run", "G:/game.exe", "--execute", "--console", "series-s", "--"];
    assert_eq!(again[..6], expected.map(std::ffi::OsString::from));
    assert_eq!(again[6..], ["-config=x", "-y"].map(std::ffi::OsString::from));
    let other = relaunch_args(ours, current, "G:/other.exe", "");
    assert_eq!(other.len(), 5);
    assert_eq!(other[1], "G:/other.exe");
}

#[test]
fn a_relaunch_replaces_a_relative_startup_executable() {
    // `runtime::set_image_path` makes this absolute before the launch.
    let current = std::path::absolute("game.exe").unwrap();
    let ours: Vec<std::ffi::OsString> =
        ["run", "game.exe", "--execute", "--console", "series-s", "--", "-old"]
            .map(Into::into)
            .into();
    let again = relaunch_args(
        ours,
        current.as_os_str(),
        "other.exe",
        r#"--config="C:\Program Files\game" "" -name=O'Brien -y"#,
    );
    let expected: Vec<std::ffi::OsString> = [
        "run",
        "other.exe",
        "--execute",
        "--console",
        "series-s",
        "--",
        r"--config=C:\Program Files\game",
        "",
        "-name=O'Brien",
        "-y",
    ]
    .map(Into::into)
    .into();
    assert_eq!(again, expected, "the requested exe and quoted args survive");
}

#[test]
fn served_areas_are_available_others_not() {
    type Check = extern "system" fn(This, u32) -> bool;
    let check = method::<Check>(&FEATURES_OBJECT, 0x18);
    assert!(check(&FEATURES_OBJECT, 18), "users");
    assert!(!check(&FEATURES_OBJECT, 21), "game streaming");

    type Register = extern "system" fn(
        This,
        *const c_void,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    type Unregister = extern "system" fn(This, u64, bool) -> bool;
    let null = std::ptr::null();
    let mut token = 0;
    let register = method::<Register>(&INVITES_OBJECT, 0x18);
    assert_eq!(
        register(&INVITES_OBJECT, null, null as _, null, &mut token),
        S_OK
    );
    assert_ne!(token, 0);
    assert!(method::<Unregister>(&INVITES_OBJECT, 0x20)(
        &INVITES_OBJECT,
        token,
        true
    ));
}
