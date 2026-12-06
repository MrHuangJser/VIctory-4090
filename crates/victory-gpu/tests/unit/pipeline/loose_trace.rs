use super::*;

#[test]
fn dxbc_hash_uses_the_digest_after_the_hash_flags() {
    let mut bytes = [0u8; 64];
    bytes[..4].copy_from_slice(b"DXBC");
    bytes[20..22].copy_from_slice(&1u16.to_le_bytes());
    bytes[24..28].copy_from_slice(&64u32.to_le_bytes());
    bytes[28..32].copy_from_slice(&1u32.to_le_bytes());
    bytes[32..36].copy_from_slice(&36u32.to_le_bytes());
    bytes[36..40].copy_from_slice(b"HASH");
    bytes[40..44].copy_from_slice(&20u32.to_le_bytes());
    bytes[44..48].fill(0x11);
    bytes[48..].fill(0x72);
    assert_eq!(dxbc_hash(&bytes), Some(MetadataId([0x72; 16])));
    assert_eq!(dxbc_hash(&bytes[..63]), None);
}

#[test]
fn shader_metadata_hash_requires_matching_layout_and_terminal_record() {
    let mut memory = [0u8; 112];
    let compute = Part {
        address: 8,
        size: 56,
    };
    let pixel = Part {
        address: 64,
        size: 48,
    };
    memory[8..12].copy_from_slice(&0x403u32.to_le_bytes());
    memory[12..16].copy_from_slice(&36u32.to_le_bytes());
    memory[32..36].copy_from_slice(&0x43u32.to_le_bytes());
    memory[36..52].fill(0xa1);
    memory[64..68].copy_from_slice(&2u32.to_le_bytes());
    memory[68..72].copy_from_slice(&36u32.to_le_bytes());
    memory[80..84].copy_from_slice(&0x43u32.to_le_bytes());
    memory[84..100].fill(0xb2);
    let read = |at: usize, to: &mut [u8]| {
        to.copy_from_slice(&memory[at..at + to.len()]);
        true
    };
    assert_eq!(
        record43_hash(compute, false, read),
        Some(MetadataId([0xa1; 16]))
    );
    assert_eq!(
        record43_hash(pixel, true, read),
        Some(MetadataId([0xb2; 16]))
    );
    assert_eq!(record43_hash(compute, true, read), None);
    assert_eq!(record43_hash(pixel, false, read), None);
    assert_eq!(record43_hash(Part { size: 47, ..pixel }, true, read), None);
    let bad_tag = |at: usize, to: &mut [u8]| {
        read(at, to);
        if at == 80 {
            to[0] = 0x42;
        }
        true
    };
    assert_eq!(record43_hash(pixel, true, bad_tag), None);
}
