use super::*;

/// Requests are served one per frame, in order.
#[test]
fn requests_are_taken_in_order_one_at_a_time() {
    // (Other tests do not ask for screenshots.)
    assert_eq!(take(), None);
    request(PathBuf::from("a.png"));
    request(PathBuf::from("b.png"));
    assert_eq!(take(), Some(PathBuf::from("a.png")));
    assert_eq!(take(), Some(PathBuf::from("b.png")));
    assert_eq!(take(), None);
}

/// Each layout comes out as RGB, rows past the width and pitch padding
/// left out.
#[test]
fn pixels_become_rgb_scanlines() {
    let pitch = 12;
    let mut rows = vec![0xee; pitch * 2];
    rows[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    rows[pitch..pitch + 8].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
    assert_eq!(
        filtered_rgb(Kind::Rgba8, 2, 2, pitch, &rows),
        [0, 1, 2, 3, 5, 6, 7, 0, 9, 10, 11, 13, 14, 15]
    );
    assert_eq!(
        filtered_rgb(Kind::Bgra8, 2, 1, pitch, &rows),
        [0, 3, 2, 1, 7, 6, 5]
    );
    // 10-bit: red 0x3ff, green 0x200, blue 0.
    let v: u32 = 0x3ff | 0x200 << 10;
    assert_eq!(
        filtered_rgb(Kind::Rgb10A2, 1, 1, 4, &v.to_le_bytes()),
        [0, 255, 128, 0]
    );
    assert_eq!(Kind::of(DXGI_FORMAT_R16G16B16A16_FLOAT), None);
}

/// A PNG's structure: signature, IHDR of the size, a CRC that a
/// standard CRC-32 check value confirms, and the trailer.
#[test]
fn png_files_have_their_structure() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(crc32(b"IEND"), 0xae42_6082, "the PNG check value");
    let png = encode_png(2, 1, &[0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png[12..16], b"IHDR");
    assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
    assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
}
