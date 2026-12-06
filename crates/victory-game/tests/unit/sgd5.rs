use super::*;

fn record_bytes(name: &str, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; zlib_rs::compress_bound(payload.len())];
    let config = zlib_rs::DeflateConfig {
        window_bits: -15,
        ..zlib_rs::DeflateConfig::new(6)
    };
    let (packed, rc) = zlib_rs::compress_slice(&mut buf, payload, config);
    assert_eq!(rc, zlib_rs::ReturnCode::Ok);
    let n = (packed.len() + 12) as u32;
    let mut out = vec![0xF4, 0x01, 0, 0, name.len() as u8 + 1];
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&[0, kind]);
    for v in [n, 0x000D_DCE7, n, payload.len() as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(packed);
    out
}

#[test]
fn reads_records() {
    let long = format!("PS_{}_Wrapped", "x".repeat(40));
    let mut file = MAGIC.to_vec();
    file.extend_from_slice(&[1, 2, 3, 4]);
    file.extend(record_bytes(
        "VS_Blit_0011aabb_Wrapped",
        0x32,
        b"first container",
    ));
    // A marker whose sizes disagree is not a record.
    file.extend_from_slice(&[9, 0, 0, 0, 0xE7, 0xDC, 0x0D, 0, 8, 0, 0, 0]);
    file.extend(record_bytes(&long, 0x41, &[7; 300]));

    assert!(is_sgd5(&file));
    let found: Vec<_> = records(&file).collect();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].name, Some("VS_Blit_0011aabb_Wrapped"));
    assert_eq!(found[0].kind, 0x32);
    assert_eq!(found[0].unpack().as_deref(), Some(&b"first container"[..]));
    assert_eq!(found[1].name, Some(long.as_str()));
    assert_eq!(found[1].unpack(), Some(vec![7; 300]));

    // The same file inside an archive.
    let mut archive = vec![0x5A; 0x1000];
    archive.extend_from_slice(&file);
    assert!(is_sgd5(&archive));
    assert_eq!(records(&archive).count(), 2);
    assert!(!is_sgd5(&archive[..0x1000]));
}

#[test]
fn corrupt_stream_does_not_unpack() {
    let mut file = record_bytes("CS_x", 0x3c, &[1; 64]);
    file[27] = 0xFF; // first packed byte: reserved block type
    let r = records(&file).next().unwrap();
    assert_eq!(r.unpack(), None);
}

#[test]
fn handles_empty_and_rejects_mismatched_or_truncated_streams() {
    let empty = record_bytes("CS_empty", 0x3c, &[]);
    assert_eq!(records(&empty).next().unwrap().unpack(), Some(Vec::new()));

    let payload: Vec<u8> = (0..16_384u32)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 5)) as u8)
        .collect();
    let good = record_bytes("PS_big", 0x32, &payload);
    let r = records(&good).next().unwrap();
    assert_eq!(r.unpack(), Some(payload.clone()));

    // Oversized stream (declared unpacked_size smaller than actual output).
    let mut smaller = good.clone();
    smaller[r.offset + 8..r.offset + 12]
        .copy_from_slice(&((payload.len() - 1) as u32).to_le_bytes());
    assert_eq!(records(&smaller).next().unwrap().unpack(), None);

    // Under-filled stream (declared unpacked_size larger than actual output).
    let mut larger = good.clone();
    larger[r.offset + 8..r.offset + 12]
        .copy_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
    assert_eq!(records(&larger).next().unwrap().unpack(), None);

    // Truncated raw deflate stream.
    let mut truncated = good[..good.len() - 1].to_vec();
    let new_n = (truncated.len() - r.offset) as u32;
    truncated[r.offset - 4..r.offset].copy_from_slice(&new_n.to_le_bytes());
    truncated[r.offset + 4..r.offset + 8].copy_from_slice(&new_n.to_le_bytes());
    assert_eq!(records(&truncated).next().unwrap().unpack(), None);
}
