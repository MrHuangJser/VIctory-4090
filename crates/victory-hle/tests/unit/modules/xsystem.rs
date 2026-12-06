use super::*;
use crate::modules::xgameruntime::{S_OK, method};

#[test]
fn the_system_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 9);
}

#[test]
fn the_analytics_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::ANALYTICS_VTABLE, 4);
}

#[test]
fn identity_strings_fit_the_documented_sizes() {
    type Get = extern "system" fn(This, usize, *mut u8, *mut usize) -> HRESULT;
    let this: This = &OBJECT;
    let mut buffer = [0u8; 64];
    let mut used = 0;
    for (slot, size) in [(0x18, 39), (0x20, 16), (0x28, 45)] {
        let get = method::<Get>(&OBJECT, slot);
        assert_eq!(get(this, size, buffer.as_mut_ptr(), &mut used), S_OK);
        assert!(used <= size && buffer[used - 1] == 0, "slot {slot:#x}");
    }
    assert_eq!(&buffer[..7], b"VkljdG9");
}

#[test]
fn analytics_info_comes_back_through_the_buffer() {
    type Get = extern "system" fn(This, *mut AnalyticsInfo) -> *mut AnalyticsInfo;
    let mut info = std::mem::MaybeUninit::<AnalyticsInfo>::uninit();
    let get = method::<Get>(&ANALYTICS_OBJECT, 0x18);
    let back = get(&ANALYTICS_OBJECT, info.as_mut_ptr());
    assert_eq!(back, info.as_mut_ptr());
    // SAFETY: written by the call.
    let info = unsafe { info.assume_init() };
    assert_eq!(size_of::<AnalyticsInfo>(), 0x90);
    assert_eq!(info.os.build, 22000);
    assert_eq!(&info.form[..14], b"Xbox Series X\0");
}
