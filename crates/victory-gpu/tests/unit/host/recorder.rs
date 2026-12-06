use super::*;

#[test]
fn pack_rgba8_handles_pitch_padding_and_swap_chain_formats() {
    // 2x2 image with 16-byte pitch (8 bytes row + 8 bytes padding)
    let mut src = vec![0u8; 32];
    // Row 0: pixel 0 = (10,20,30,255), pixel 1 = (40,50,60,255)
    src[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 255]);
    // Row 1: pixel 0 = (70,80,90,255), pixel 1 = (100,110,120,255)
    src[16..24].copy_from_slice(&[70, 80, 90, 255, 100, 110, 120, 255]);

    let mut dst = vec![0u8; 16];
    pack_rgba8(DXGI_FORMAT_R8G8B8A8_UNORM, 2, 2, 16, &src, &mut dst);
    assert_eq!(dst, [10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255]);

    pack_rgba8(DXGI_FORMAT_B8G8R8A8_UNORM, 2, 2, 16, &src, &mut dst);
    assert_eq!(dst, [30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 255]);

    // R10G10B10A2: r=1023, g=512, b=0 -> (255, 128, 0, 255)
    let mut p10 = vec![0u8; 16];
    let packed = 1023u32 | (512u32 << 10);
    p10[0..4].copy_from_slice(&packed.to_le_bytes());
    let mut out1 = vec![0u8; 4];
    pack_rgba8(DXGI_FORMAT_R10G10B10A2_UNORM, 1, 1, 16, &p10, &mut out1);
    assert_eq!(out1, [255, 128, 0, 255]);

    // RGBA16F: (1.0, 0.0, 0.214, 1.0) -> (~255, 0, ~127, 255)
    let mut p16 = vec![0u8; 16];
    let one: u16 = 0x3C00;
    let zero: u16 = 0x0000;
    let mid: u16 = 0x32DA; // ~0.214 linear -> ~0.50 sRGB
    p16[0..2].copy_from_slice(&one.to_le_bytes());
    p16[2..4].copy_from_slice(&zero.to_le_bytes());
    p16[4..6].copy_from_slice(&mid.to_le_bytes());
    p16[6..8].copy_from_slice(&one.to_le_bytes());
    pack_rgba8(DXGI_FORMAT_R16G16B16A16_FLOAT, 1, 1, 16, &p16, &mut out1);
    assert_eq!(out1[0], 255);
    assert_eq!(out1[1], 0);
    assert!((120..=135).contains(&out1[2]), "got {}", out1[2]);
    assert_eq!(out1[3], 255);
}

#[test]
fn write_ppm_thumbnail_downsamples_rgba_cleanly() {
    let dir = std::env::temp_dir().join(format!("victory-rec-snap-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let out = dir.join("snap.ppm");
    // 4x2 RGBA image: left half red (255,0,0), right half blue (0,0,255)
    let mut rgba = vec![0u8; 4 * 2 * 4];
    for y in 0..2 {
        for x in 0..4 {
            let i = (y * 4 + x) * 4;
            if x < 2 {
                rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            } else {
                rgba[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
    }
    write_ppm_thumbnail(&rgba, 4, 2, 2, 1, &out).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    let prefix = b"P6\n2 1\n255\n";
    assert!(bytes.starts_with(prefix));
    assert_eq!(&bytes[prefix.len()..], &[255, 0, 0, 0, 0, 255]);
    let _ = std::fs::remove_dir_all(&dir);
}
