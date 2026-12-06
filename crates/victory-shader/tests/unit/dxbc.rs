use super::*;

#[test]
fn round_trips_parts() {
    let bytes = build(&[(FourCC::SFI0, &[1, 2, 3, 4]), (FourCC::HASH, &[9; 20])]);
    let c = Container::parse(&bytes).unwrap();
    assert_eq!(c.parts.len(), 2);
    assert_eq!(c.part(FourCC::SFI0).unwrap().data, &[1, 2, 3, 4]);
    assert_eq!(c.part(FourCC::HASH).unwrap().data.len(), 20);
    assert!(c.part(FourCC::DXIL).is_none());
}

#[test]
fn rejects_parts_aliasing_header_and_offset_table() {
    let bytes = build(&[(FourCC::SFI0, &[1, 2, 3, 4]), (FourCC::HASH, &[9; 20])]);
    for at in 0..40u32 {
        let mut bad = bytes.clone();
        bad[0x20..0x24].copy_from_slice(&at.to_le_bytes());
        assert!(Container::parse(&bad).is_err(), "offset {at}");
    }
    // A declared table extending beyond the declared container size.
    let mut bad = bytes.clone();
    bad[0x18..0x1c].copy_from_slice(&36u32.to_le_bytes());
    assert!(Container::parse(&bad).is_err());
    // The parser preserves table order, even when physical order differs.
    let mut reversed = bytes.clone();
    let first: [u8; 4] = bytes[0x20..0x24].try_into().unwrap();
    let second: [u8; 4] = bytes[0x24..0x28].try_into().unwrap();
    reversed[0x20..0x24].copy_from_slice(&second);
    reversed[0x24..0x28].copy_from_slice(&first);
    let c = Container::parse(&reversed).unwrap();
    assert_eq!(c.parts[0].fourcc, FourCC::HASH);
    assert_eq!(c.parts[1].fourcc, FourCC::SFI0);
}

#[test]
fn extreme_offsets_and_lengths_return_errors_without_panicking() {
    let bytes = build(&[(FourCC::SFI0, &[0; 8])]);
    for at in [usize::MAX, usize::MAX - 1, usize::MAX - 3, bytes.len()] {
        assert!(u16_at(&bytes, at).is_err());
        assert!(u32_at(&bytes, at).is_err());
        assert!(u64_at(&bytes, at).is_err());
    }
    for value in [u32::MAX, u32::MAX - 3] {
        let mut bad = bytes.clone();
        bad[0x20..0x24].copy_from_slice(&value.to_le_bytes());
        assert!(Container::parse(&bad).is_err());
        let mut bad = bytes.clone();
        bad[40..44].copy_from_slice(&value.to_le_bytes());
        assert!(Container::parse(&bad).is_err());
    }
    for len in 0..bytes.len() {
        assert!(Container::parse(&bytes[..len]).is_err());
    }
    assert!(Container::parse(&bytes).is_ok());
}

#[test]
fn rejects_bad_input() {
    assert_eq!(Container::parse(b"nope").unwrap_err(), ShaderError::NotDxbc);
    let mut bytes = build(&[(FourCC::SFI0, &[0; 8])]);
    let last = bytes.len() - 1;
    bytes[0x20] = 0xFF; // corrupt the first part offset
    assert!(Container::parse(&bytes).is_err());
    bytes.truncate(last);
    assert!(Container::parse(&bytes).is_err());
}
