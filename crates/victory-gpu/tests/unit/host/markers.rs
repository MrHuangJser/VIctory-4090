use super::*;

#[test]
fn encode_ansi_label_nul_terminates_and_sanitises_interior_nul() {
    let mut buf = [0xAAu8; MAX_LABEL_BYTES];
    let out = encode_ansi_label("HWRT:\0TLAS", &mut buf);
    assert_eq!(out, b"HWRT: TLAS\0");
}

#[test]
fn encode_ansi_label_truncates_safely_on_utf8_boundary() {
    let long = "a".repeat(MAX_LABEL_BYTES + 40);
    let mut buf = [0u8; MAX_LABEL_BYTES];
    let out = encode_ansi_label(&long, &mut buf);
    assert_eq!(out.len(), MAX_LABEL_BYTES);
    assert_eq!(*out.last().unwrap(), 0);
    assert!(out[..MAX_LABEL_BYTES - 1].iter().all(|&b| b == b'a'));

    // Multi-byte UTF-8 character straddling the truncation boundary must not be split.
    let mut utf8 = "x".repeat(MAX_LABEL_BYTES - 2);
    utf8.push('中'); // 3 bytes; would cross MAX_LABEL_BYTES - 1
    let out2 = encode_ansi_label(&utf8, &mut buf);
    assert_eq!(out2.len(), MAX_LABEL_BYTES - 1);
    assert_eq!(*out2.last().unwrap(), 0);
    assert!(std::str::from_utf8(&out2[..out2.len() - 1]).is_ok());
}

#[test]
fn encode_ansi_label_handles_empty_string() {
    let mut buf = [0xFFu8; MAX_LABEL_BYTES];
    let out = encode_ansi_label("", &mut buf);
    assert_eq!(out, b"\0");
}
