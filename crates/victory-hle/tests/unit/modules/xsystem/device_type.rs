use super::*;

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[test]
fn titles_read_the_chosen_model() {
    assert_eq!(console_mode(Console::SeriesX), 0x64);
    assert_eq!(console_mode(Console::SeriesS), 0x60);
    let mut key = std::ptr::null_mut();
    let path = w(&KEY.to_ascii_lowercase());
    assert_eq!(RegOpenKeyW(LOCAL_MACHINE, path.as_ptr(), &mut key), SUCCESS);
    let (mut kind, mut value, mut size) = (0, 0u32, 4);
    let name = w(VALUE);
    let query = |data: *mut u32, size: *mut u32, kind: *mut u32| {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            kind,
            data.cast(),
            size,
        )
    };
    assert_eq!(query(&mut value, &mut size, &mut kind), SUCCESS);
    assert_eq!((kind, size), (DWORD, 4));
    assert_eq!(value, console_mode(console::current()));
    let mut small = 2;
    assert_eq!(query(&mut value, &mut small, &mut kind), MORE_DATA);
    assert_eq!(small, 4);
    let other = w("Other");
    assert_eq!(
        RegQueryValueExW(
            key,
            other.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut size
        ),
        FILE_NOT_FOUND
    );
    let mut sub = std::ptr::null_mut();
    assert_eq!(
        RegOpenKeyExW(key, other.as_ptr(), 0, 1, &mut sub),
        FILE_NOT_FOUND
    );
    assert_eq!(RegCloseKey(key), SUCCESS);
    let mut again = std::ptr::null_mut();
    assert_eq!(
        RegOpenKeyExW(LOCAL_MACHINE, path.as_ptr(), 0, 1, &mut again),
        SUCCESS
    );
    assert_eq!(again, oem());
}

#[test]
fn other_keys_reach_the_host() {
    let mut key = std::ptr::null_mut();
    let path = w(r"Software\Microsoft\Windows NT\CurrentVersion");
    assert_eq!(RegOpenKeyW(LOCAL_MACHINE, path.as_ptr(), &mut key), SUCCESS);
    assert_ne!(key, oem());
    let (mut size, name) = (0, w("ProductName"));
    assert_eq!(
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size
        ),
        SUCCESS
    );
    assert!(size > 0);
    assert_eq!(RegCloseKey(key), SUCCESS);
}
