use super::sources;

#[test]
fn embedded_containers_keep_runtime_hashes() {
    // A 32-byte DXBC with no parts; the scan should not add carrier bytes.
    let shader = b"DXBC\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\x20\0\0\0\0\0\0\0";
    let first = [b"MZ".as_slice(), shader, b"first suffix"].concat();
    let second = [b"PE header".as_slice(), shader, b"other suffix", b"DXBC"].concat();
    let runtime_hash = blake3::hash(shader);
    for (carrier, label) in [(&first, "@0x2"), (&second, "@0x9")] {
        let entries = sources(carrier);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label(), label);
        assert_eq!(blake3::hash(&entries[0].bytes().unwrap()), runtime_hash);
    }
}
