use super::*;
#[test]
fn moving_oracle_rejects_stale_and_nonfinite_output() {
    let pixels: Vec<u8> = (0..128).flat_map(|x| {
        let values = if x < 40 { [0x3000u16,0x3400,0x3800,0x3c00] } else { [0x3a00u16,0x3800,0x3400,0x3c00] };
        values.into_iter().flat_map(u16::to_le_bytes)
    }).collect();
    assert!(inspect_moving(&pixels, [128,1], 40).is_ok());
    assert!(inspect_moving(&pixels, [128,1], 80).is_err());
    let mut poison = pixels;
    poison[..2].copy_from_slice(&0x7e00u16.to_le_bytes());
    assert!(inspect_moving(&poison, [128,1], 40).is_err());
}
