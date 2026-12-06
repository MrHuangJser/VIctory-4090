use super::*;
#[test]
fn rejects_unwritten_and_flat_output() {
    assert!(inspect(&[0; 64], [8, 1]).is_err());
    let poison: Vec<u8> = (0..32).flat_map(|_| 0x7e00u16.to_le_bytes()).collect();
    assert!(inspect(&poison, [8, 1]).is_err());
    assert!(half(0x7c00).is_infinite());
    assert!(half(0x7e00).is_nan());
    assert_eq!(half(0x3000), 0.125);
    assert_eq!(half(0x3a00), 0.75);
}
#[test]
fn accepts_reference_and_rejects_channel_corruption() {
    let mut pixels = Vec::new();
    for x in 0..8 {
        for c in if x < 4 {
            [0x3000u16, 0x3400, 0x3800, 0x3c00]
        } else {
            [0x3a00, 0x3800, 0x3400, 0x3c00]
        } {
            pixels.extend_from_slice(&c.to_le_bytes());
        }
    }
    assert!(inspect(&pixels, [8, 1]).is_ok());
    for p in pixels.chunks_exact_mut(8) {
        p[2..4].copy_from_slice(&0u16.to_le_bytes());
    }
    assert!(inspect(&pixels, [8, 1]).is_err());
    assert!(inspect(&pixels[..8], [8, 1]).is_err());
}
