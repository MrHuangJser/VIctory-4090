use super::*;
use crate::modules::xgameruntime::method;

#[test]
fn the_accessibility_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 22);
}

#[test]
fn streams_are_empty_wave_files() {
    let this: This = &OBJECT;
    type Create = extern "system" fn(This, *mut *const u8) -> HRESULT;
    type Stream = extern "system" fn(This, *const u8, *const c_char, *mut *const u8) -> HRESULT;
    type Size = extern "system" fn(This, *const u8, *mut usize) -> HRESULT;
    type Data = extern "system" fn(This, *const u8, usize, *mut u8, *mut usize) -> HRESULT;
    let (mut synth, mut stream, mut size) = (std::ptr::null(), std::ptr::null(), 0);
    assert_eq!(method::<Create>(&OBJECT, 0x48)(this, &mut synth), S_OK);
    let say = method::<Stream>(&OBJECT, 0x68);
    assert_eq!(say(this, synth, c"Hello".as_ptr(), &mut stream), S_OK);
    assert_eq!(method::<Size>(&OBJECT, 0x78)(this, stream, &mut size), S_OK);
    let mut wav = vec![0u8; size];
    let mut used = 0;
    let data = method::<Data>(&OBJECT, 0x80);
    assert_eq!(data(this, stream, size, wav.as_mut_ptr(), &mut used), S_OK);
    assert_eq!(
        (&wav[..4], &wav[8..16], &wav[36..40]),
        (&b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..])
    );
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
    assert_eq!(used, 44);
}
