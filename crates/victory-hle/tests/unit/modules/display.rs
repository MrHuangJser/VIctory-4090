use super::*;
use crate::modules::xgameruntime::{S_OK, method};

#[test]
fn the_hdr_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::HDR_VTABLE, 5);
}

#[test]
fn the_shell_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(
        &super::SHELL_VTABLE,
        if cfg!(windows) { 6 } else { 4 },
    );
}

#[test]
fn the_capture_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::CAPTURE_VTABLE, 18);
}

#[test]
fn sdr_and_display_deferrals() {
    type Hdr = extern "system" fn(This, u32, *mut c_void) -> u32;
    assert_eq!(
        method::<Hdr>(&HDR_OBJECT, 0x20)(&HDR_OBJECT, 0, std::ptr::null_mut()),
        2
    );
    type Acquire = extern "system" fn(This, *mut *mut c_void) -> HRESULT;
    type Close = extern "system" fn(This, *mut c_void);
    let mut handle = std::ptr::null_mut();
    match method::<Acquire>(&SHELL_OBJECT, 0x20)(&SHELL_OBJECT, &mut handle) {
        S_OK => {
            assert!(!handle.is_null());
            method::<Close>(&SHELL_OBJECT, 0x28)(&SHELL_OBJECT, handle);
        }
        // Windows can reject display power requests on some hosts.
        NOT_SUPPORTED => assert!(handle.is_null()),
        hr => panic!("unexpected display deferral HRESULT {:#010x}", hr as u32),
    }
}

/// A screenshot is asked for: the result names its file and says SDR,
/// laid out as XAppCapture.h's `XAppCaptureTakeScreenshotResult`
/// (`char localId[250]`, then a `uint16_t` flag).
#[test]
fn a_screenshot_is_asked_for_and_named() {
    assert_layout!(ScreenshotResult, 252, { local_id: 0, formats: 250 });
    type Take = extern "system" fn(This, *const c_void, *mut ScreenshotResult) -> HRESULT;
    let take = method::<Take>(&CAPTURE_OBJECT, 0x28);
    let mut result = ScreenshotResult {
        local_id: [0xcc; 250],
        formats: 0,
    };
    assert_eq!(take(&CAPTURE_OBJECT, std::ptr::null(), &mut result), S_OK);
    let id = std::ffi::CStr::from_bytes_until_nul(&result.local_id)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(id.starts_with("photo-") && id.ends_with(".png"), "{id}");
    assert_eq!(result.formats, SDR);
    assert_eq!(
        take(&CAPTURE_OBJECT, std::ptr::null(), std::ptr::null_mut()),
        crate::modules::xasync::E_INVALIDARG
    );
}
