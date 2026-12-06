use super::*;
use crate::modules::xgameruntime::{S_OK, method};

#[test]
fn the_networking_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 21);
}

fn block() -> AsyncBlock {
    AsyncBlock {
        queue: std::ptr::null(),
        context: std::ptr::null_mut(),
        callback: None,
        internal: [0; 4],
    }
}

#[test]
fn settings_are_kept_and_statistics_are_zero() {
    let this: This = &OBJECT;
    type Query = extern "system" fn(This, u32, *mut u64) -> HRESULT;
    type Set = extern "system" fn(This, u32, u64) -> HRESULT;
    type Stats = extern "system" fn(This, u32, *mut TcpQueueStatistics) -> HRESULT;
    let (query, set) = (method::<Query>(&OBJECT, 0x90), method::<Set>(&OBJECT, 0x98));
    assert_eq!(set(this, 2, 1 << 20), S_OK);
    let mut value = 0;
    assert_eq!(query(this, 2, &mut value), S_OK);
    assert_eq!(value, 1 << 20);
    assert_eq!(query(this, 3, &mut value), xasync::E_INVALIDARG);
    assert_eq!(set(this, 3, 1), xasync::E_INVALIDARG);
    let mut stats = TcpQueueStatistics { queued: 9, ..Default::default() };
    assert_eq!(method::<Stats>(&OBJECT, 0xa0)(this, 0, &mut stats), S_OK);
    assert_eq!(stats, TcpQueueStatistics::default());
    assert_eq!(method::<Stats>(&OBJECT, 0xa0)(this, 3, &mut stats), xasync::E_INVALIDARG);
    assert_eq!(size_of::<TcpQueueStatistics>(), 40);
}

#[test]
fn offline_but_initialized() {
    let this: This = &OBJECT;
    type Hint = extern "system" fn(This, *mut ConnectivityHint) -> HRESULT;
    let mut hint = OFFLINE;
    hint.initialized = false;
    assert_eq!(method::<Hint>(&OBJECT, 0x78)(this, &mut hint), S_OK);
    assert!(hint.initialized && hint.level == 1);
    assert_eq!(size_of::<ConnectivityHint>(), 16);

    type Begin = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
    type Port = extern "system" fn(This, *mut AsyncBlock, *mut u16) -> HRESULT;
    let mut b = block();
    assert_eq!(method::<Begin>(&OBJECT, 0x20)(this, &mut b), S_OK);
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
    let mut port = 0;
    assert_eq!(method::<Port>(&OBJECT, 0x28)(this, &mut b, &mut port), S_OK);
    assert_eq!(port, 3074);

    type Register = extern "system" fn(
        This,
        *const c_void,
        *mut c_void,
        *const c_void,
        *mut u64,
    ) -> HRESULT;
    type Unregister = extern "system" fn(This, u64, bool) -> bool;
    let mut token = 0;
    assert_eq!(
        method::<Register>(&OBJECT, 0x30)(
            this,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut token,
        ),
        S_OK
    );
    assert_ne!(token, 0);
    assert!(method::<Unregister>(&OBJECT, 0x38)(this, token, false));

    type Url = extern "system" fn(This, *const c_char, *mut AsyncBlock) -> HRESULT;
    type Size = extern "system" fn(This, *mut AsyncBlock, *mut usize) -> HRESULT;
    let mut b = block();
    let url = c"https://example.invalid/";
    assert_eq!(
        method::<Url>(&OBJECT, 0x40)(this, url.as_ptr(), &mut b),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), UNREACHABLE);
    let mut size = 0;
    assert_eq!(
        method::<Size>(&OBJECT, 0x48)(this, &mut b, &mut size),
        UNREACHABLE
    );

    type UrlUtf16 = extern "system" fn(This, *const u16, *mut AsyncBlock) -> HRESULT;
    let mut b = block();
    let url_utf16: Vec<u16> = "https://example.invalid/\0".encode_utf16().collect();
    assert_eq!(
        method::<UrlUtf16>(&OBJECT, 0x58)(this, url_utf16.as_ptr(), &mut b),
        S_OK
    );
    assert_eq!(xasync::XAsyncGetStatus(&mut b, true), UNREACHABLE);
    let mut size = 0;
    assert_eq!(
        method::<Size>(&OBJECT, 0x60)(this, &mut b, &mut size),
        UNREACHABLE
    );

    token = 0;
    assert_eq!(
        method::<Register>(&OBJECT, 0x80)(
            this,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            &mut token,
        ),
        S_OK
    );
    assert_ne!(token, 0);
    assert!(method::<Unregister>(&OBJECT, 0x88)(this, token, false));
}
