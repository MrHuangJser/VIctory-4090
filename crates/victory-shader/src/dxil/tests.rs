use super::*;

fn fake_bitcode() -> Vec<u8> {
    let mut b = LLVM_BITCODE_MAGIC.to_vec();
    b.extend_from_slice(&[0xAA; 12]);
    b
}

#[test]
fn parses_standard_layout() {
    let bytes = build_standard(0, (6, 0), 0x100, &fake_bitcode());
    let p = DxilProgram::parse(&bytes).unwrap();
    assert_eq!(p.kind, ShaderKind::Pixel);
    assert_eq!(p.shader_model, (6, 0));
    assert!(p.is_standard_layout());
    assert_eq!(p.xbox_extras(), XboxExtras::default());
}

#[test]
fn detects_xbox_layout() {
    // Xbox layout: XDAT table before the bitcode, xbop blob after it.
    let bitcode = fake_bitcode();
    let xdat = b"XDAT\x01\x00\x00\x00";
    let trailer = b"xbop\x02\x00\x00\x00";
    let mut bytes = Vec::new();
    let size = 24 + xdat.len() + bitcode.len() + trailer.len();
    bytes.extend_from_slice(&((5u32 << 16) | 0x65).to_le_bytes()); // cs_6_5
    bytes.extend_from_slice(&((size / 4) as u32).to_le_bytes());
    bytes.extend_from_slice(b"DXIL");
    bytes.extend_from_slice(&0x105u32.to_le_bytes());
    bytes.extend_from_slice(&(16 + xdat.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(bitcode.len() as u32).to_le_bytes());
    bytes.extend_from_slice(xdat);
    bytes.extend_from_slice(&bitcode);
    bytes.extend_from_slice(trailer);

    let p = DxilProgram::parse(&bytes).unwrap();
    assert_eq!(p.kind, ShaderKind::Compute);
    assert_eq!(p.shader_model, (6, 5));
    assert!(!p.is_standard_layout());
    assert_eq!(
        p.xbox_extras(),
        XboxExtras {
            xdat: true,
            xbop: true
        }
    );
    assert_eq!(p.bitcode, &bitcode[..]);
}

#[test]
fn rejects_missing_bitcode_magic() {
    let bytes = build_standard(0, (6, 0), 0x100, &[0u8; 16]);
    assert!(DxilProgram::parse(&bytes).is_err());
}
