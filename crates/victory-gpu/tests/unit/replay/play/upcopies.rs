use super::*;

#[test]
fn up_keeps_copy_offsets_independent() {
    let up = Up::new(
        2,
        &Cmd::CopyBuffer {
            dst: 10,
            dst_at: 0x200,
            src: 20,
            src_at: 0x80,
            len: 0x40,
        },
    )
    .unwrap();
    assert_eq!(up.submit, 2);
    assert_eq!((up.src, up.src_at), (20, 0x80));
    assert_eq!((up.dst, up.dst_at), (10, 0x200));
    assert_eq!(up.len, 0x40);

    let asked = up.readback(&"destination", &"base", &"source");
    assert_eq!(
        asked,
        [
            ("destination", 0x200, 0x40),
            ("base", 0x200, 0x40),
            ("source", 0x80, 0x40),
        ]
    );
}
