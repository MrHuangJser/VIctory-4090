use super::*;

#[test]
fn a_guid_formats_and_parses_back() {
    let g = Guid::new(
        0x1234_abcd,
        0x00ef,
        0x4a5b,
        [0x80, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde],
    );
    let text = format(&g);
    assert_eq!(
        std::str::from_utf8(&text).unwrap(),
        "1234abcd-00ef-4a5b-8012-3456789abcde"
    );
    assert_eq!(parse(text.iter().copied()), Some(g));
    // Upper case and braces are what `UuidFromString` also takes.
    let upper: Vec<u8> = std::iter::once(b'{')
        .chain(text.iter().map(|b| b.to_ascii_uppercase()))
        .chain(std::iter::once(b'}'))
        .collect();
    assert_eq!(parse(upper.iter().copied()), Some(g));
}

#[test]
fn garbage_is_refused() {
    assert_eq!(parse(b"1234".iter().copied()), None);
    assert_eq!(
        parse(b"1234abcd-00ef-4a5b-8012-3456789abcde-".iter().copied()),
        None
    );
    assert_eq!(
        parse(b"1234abcd-00ef-4a5b-8012-3456789abcdeZ".iter().copied()),
        None
    );
}

#[test]
fn a_created_guid_is_version_four() {
    for _ in 0..64 {
        let mut g = Guid::new(0, 0, 0, [0; 8]);
        assert_eq!(UuidCreate(&mut g), OK);
        assert_eq!((g.data3 >> 12) & 0xf, 4, "{g}");
        assert_eq!(g.data4[0] >> 6, 0b10, "{g}");
        assert_ne!((g.data1, g.data2, g.data3, g.data4), (0, 0, 0, [0; 8]));
    }
}

#[test]
fn a_string_is_freed_once_through_either_call() {
    let g = Guid::new(1, 2, 3, [4, 5, 6, 7, 8, 9, 10, 11]);
    let mut text: *mut c_char = std::ptr::null_mut();
    assert_eq!(UuidToStringA(&g, &mut text), OK);
    assert_eq!(
        // SAFETY: the string we just made, NUL-terminated.
        unsafe { std::ffi::CStr::from_ptr(text) }.to_str().unwrap(),
        "00000001-0002-0003-0405-060708090a0b"
    );
    assert_eq!(RpcStringFreeA(&mut text), OK);
    assert!(text.is_null());

    let mut wide: *mut u16 = std::ptr::null_mut();
    assert_eq!(UuidToStringW(&g, &mut wide), OK);
    // SAFETY: the wide string we just made, NUL-terminated.
    let units = unsafe {
        let mut n = 0;
        while *wide.add(n) != 0 {
            n += 1;
        }
        std::slice::from_raw_parts(wide, n)
    };
    let text: String = units.iter().map(|&u| u as u8 as char).collect();
    assert_eq!(text, "00000001-0002-0003-0405-060708090a0b");
    assert_eq!(RpcStringFreeW(&mut wide), OK);
    assert!(wide.is_null());

    // Freeing nothing is fine, as the runtime's does.
    let mut none: *mut c_char = std::ptr::null_mut();
    assert_eq!(RpcStringFreeA(&mut none), OK);
    assert_eq!(RpcStringFreeA(std::ptr::null_mut()), OK);
}

#[test]
fn uuid_from_string_writes_what_it_reads() {
    let text = c"1234abcd-00ef-4a5b-8012-3456789abcde";
    let mut g = Guid::new(0, 0, 0, [0; 8]);
    assert_eq!(UuidFromStringA(text.as_ptr().cast(), &mut g), OK);
    assert_eq!(
        g,
        Guid::new(
            0x1234_abcd,
            0x00ef,
            0x4a5b,
            [0x80, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde]
        )
    );
    // The wide call takes the same text.
    let wide: Vec<u16> = "1234abcd-00ef-4a5b-8012-3456789abcde\0"
        .chars()
        .map(|c| c as u16)
        .collect();
    let mut w = Guid::new(0, 0, 0, [0; 8]);
    assert_eq!(UuidFromStringW(wide.as_ptr(), &mut w), OK);
    assert_eq!(w, g);
    assert_eq!(
        UuidFromStringA(c"nope".as_ptr().cast(), &mut w),
        INVALID_STRING_UUID
    );
}
