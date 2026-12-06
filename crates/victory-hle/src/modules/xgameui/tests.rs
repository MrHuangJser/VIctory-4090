use super::*;
use crate::modules::xgameruntime::method;

#[test]
fn the_game_ui_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 51);
}

fn block() -> AsyncBlock {
    AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    }
}

/// The other system pages: the message dialog ends with the button
/// chosen (tests choose the default), the error dialog when closed,
/// achievements at once, pages for other players as dismissed, the
/// player picker with nobody when nobody is required.
#[test]
fn system_pages_end_as_offline() {
    let this: This = &OBJECT;
    let null = std::ptr::null::<c_char>();
    type Message = extern "system" fn(
        This,
        *mut AsyncBlock,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
        u32,
        u32,
    ) -> HRESULT;
    type Button = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    type Done = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
    let message = method::<Message>(&OBJECT, 0x18);
    let mut b = block();
    let (yes, no) = (c"Yes".as_ptr(), c"No".as_ptr());
    assert_eq!(
        message(
            this,
            &mut b,
            c"T".as_ptr(),
            c"C".as_ptr(),
            yes,
            no,
            null,
            1,
            1
        ),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut chosen = 9;
    assert_eq!(
        method::<Button>(&OBJECT, 0x20)(this, &mut b, &mut chosen),
        S_OK
    );
    assert_eq!(chosen, 1);
    let mut b = block();
    assert_eq!(
        message(this, &mut b, null, null, null, null, null, 0, 0),
        xasync::E_INVALIDARG
    );

    type Error = extern "system" fn(This, *mut AsyncBlock, HRESULT, *const c_char) -> HRESULT;
    let mut b = block();
    let failed = 0x8000_4005_u32 as i32;
    assert_eq!(
        method::<Error>(&OBJECT, 0x70)(this, &mut b, failed, null),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    assert_eq!(method::<Done>(&OBJECT, 0x78)(this, &mut b), S_OK);

    type Achievements =
        extern "system" fn(This, *mut AsyncBlock, *const c_void, u32) -> HRESULT;
    let mut b = block();
    assert_eq!(
        method::<Achievements>(&OBJECT, 0x48)(this, &mut b, null.cast(), 7),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    assert_eq!(method::<Done>(&OBJECT, 0x50)(this, &mut b), S_OK);

    type Invite = extern "system" fn(This, *mut AsyncBlock, *const c_void) -> HRESULT;
    let mut b = block();
    assert_eq!(
        method::<Invite>(&OBJECT, 0xf0)(this, &mut b, null.cast()),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), E_ABORT);
    assert_eq!(method::<Done>(&OBJECT, 0xf8)(this, &mut b), E_ABORT);

    type Picker = extern "system" fn(
        This,
        *mut AsyncBlock,
        *const c_void,
        *const c_char,
        u32,
        *const u64,
        u32,
        *const u64,
        u32,
        u32,
    ) -> HRESULT;
    type Count = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    let picker = method::<Picker>(&OBJECT, 0x58);
    let none = std::ptr::null::<u64>();
    let mut b = block();
    assert_eq!(
        picker(this, &mut b, none.cast(), null, 0, none, 0, none, 0, 4),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut count = 9;
    assert_eq!(
        method::<Count>(&OBJECT, 0x60)(this, &mut b, &mut count),
        S_OK
    );
    assert_eq!(count, 0);
    let mut b = block();
    assert_eq!(
        picker(this, &mut b, none.cast(), null, 0, none, 0, none, 1, 4),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), E_ABORT);

    type Hint = extern "system" fn(This, u32) -> HRESULT;
    assert_eq!(method::<Hint>(&OBJECT, 0x80)(this, 2), S_OK);
}

#[test]
fn dialogs_end_with_what_was_typed() {
    let this: This = &OBJECT;
    let mut b = block();
    type Card = extern "system" fn(This, *mut AsyncBlock, *const c_void, u64) -> HRESULT;
    type Done = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
    assert_eq!(
        method::<Card>(&OBJECT, 0x38)(this, &mut b, std::ptr::null(), 1),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    assert_eq!(method::<Done>(&OBJECT, 0x40)(this, &mut b), S_OK);

    type Entry = extern "system" fn(
        This,
        *mut AsyncBlock,
        *const c_char,
        *const c_char,
        *const c_char,
        u32,
        u32,
    ) -> HRESULT;
    type Size = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    type Result_ =
        extern "system" fn(This, *mut AsyncBlock, u32, *mut c_char, *mut u32) -> HRESULT;
    let null = std::ptr::null();
    let entry = method::<Entry>(&OBJECT, 0x88);
    // Dismissed: cancelled.
    let mut b = block();
    assert_eq!(
        entry(this, &mut b, c"Name".as_ptr(), null, null, 0, 16),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), E_ABORT);
    let mut size = 0;
    assert_eq!(
        method::<Size>(&OBJECT, 0x90)(this, &mut b, &mut size),
        E_ABORT
    );
    // Typed: the text, cut to the limit, with its NUL.
    let mut b = block();
    let default = c"abc".as_ptr();
    assert_eq!(
        entry(this, &mut b, c"Type".as_ptr(), null, default, 0, 6),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    assert_eq!(method::<Size>(&OBJECT, 0x90)(this, &mut b, &mut size), S_OK);
    assert_eq!(size, 7);
    let mut out = [0 as c_char; 7];
    let mut used = 0;
    let result = method::<Result_>(&OBJECT, 0x98);
    assert_eq!(result(this, &mut b, 7, out.as_mut_ptr(), &mut used), S_OK);
    assert_eq!((text(out.as_ptr()).as_deref(), used), (Some("abctyp"), 7));
    assert_eq!(limit("\u{e9}t\u{e9}s", 3), "\u{e9}t\u{e9}");
}

/// 0 and limits over 1024 mean 1024; a password ignores the title's.
#[test]
fn text_entry_limits_follow_the_console() {
    assert_eq!(max_length_for(0, 0), 1024);
    assert_eq!(max_length_for(0, 5000), 1024);
    assert_eq!(max_length_for(0, 16), 16);
    assert_eq!(max_length_for(PASSWORD, 8), 1024);

    type Entry = extern "system" fn(
        This,
        *mut AsyncBlock,
        *const c_char,
        *const c_char,
        *const c_char,
        u32,
        u32,
    ) -> HRESULT;
    type Size = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    type Result_ =
        extern "system" fn(This, *mut AsyncBlock, u32, *mut c_char, *mut u32) -> HRESULT;
    let this: This = &OBJECT;
    let entry = method::<Entry>(&OBJECT, 0x88);
    let null = std::ptr::null();
    let long = std::ffi::CString::new("a".repeat(2000)).unwrap();
    for (scope, max, default, expect) in [
        (0, 0, long.as_ptr(), 1025),
        // The stub marks what a password dialog hid with "*".
        (PASSWORD, 8, c"abc".as_ptr(), 10),
    ] {
        let mut b = block();
        let title = c"Type".as_ptr();
        assert_eq!(entry(this, &mut b, title, null, default, scope, max), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        let mut size = 0;
        assert_eq!(method::<Size>(&OBJECT, 0x90)(this, &mut b, &mut size), S_OK);
        assert_eq!(size, expect, "scope {scope}, max {max}");
        let mut out = vec![0 as c_char; size as usize];
        let result = method::<Result_>(&OBJECT, 0x98);
        let used = std::ptr::null_mut();
        assert_eq!(result(this, &mut b, size, out.as_mut_ptr(), used), S_OK);
    }
}

/// The console's Password input scope (31) hides what is typed (GDK:
/// "the textbox hides characters as the user types"); any other scope
/// leaves it visible.
#[test]
fn a_password_entry_asks_for_a_text_box_that_hides_what_is_typed() {
    let this: This = &OBJECT;
    type Entry = extern "system" fn(
        This,
        *mut AsyncBlock,
        *const c_char,
        *const c_char,
        *const c_char,
        u32,
        u32,
    ) -> HRESULT;
    type Size = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
    type Result_ =
        extern "system" fn(This, *mut AsyncBlock, u32, *mut c_char, *mut u32) -> HRESULT;
    let null = std::ptr::null();
    let entry = method::<Entry>(&OBJECT, 0x88);
    let size_of = method::<Size>(&OBJECT, 0x90);
    let result = method::<Result_>(&OBJECT, 0x98);
    let default = c"abc".as_ptr();
    // Password scope: the dialog was asked to hide the text ("*").
    let mut b = block();
    assert_eq!(
        entry(this, &mut b, c"Type".as_ptr(), null, default, 31, 16),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut size = 0;
    assert_eq!(size_of(this, &mut b, &mut size), S_OK);
    assert_eq!(size, 10);
    let mut out = [0 as c_char; 10];
    let mut used = 0;
    assert_eq!(result(this, &mut b, 10, out.as_mut_ptr(), &mut used), S_OK);
    assert_eq!(
        (text(out.as_ptr()).as_deref(), used),
        (Some("abctyped*"), 10)
    );
    // The default scope shows it, as before.
    let mut b = block();
    assert_eq!(
        entry(this, &mut b, c"Type".as_ptr(), null, default, 0, 16),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    assert_eq!(size_of(this, &mut b, &mut size), S_OK);
    assert_eq!(size, 9);
    let mut out = [0 as c_char; 9];
    assert_eq!(result(this, &mut b, 9, out.as_mut_ptr(), &mut used), S_OK);
    assert_eq!((text(out.as_ptr()).as_deref(), used), (Some("abctyped"), 9));
}
