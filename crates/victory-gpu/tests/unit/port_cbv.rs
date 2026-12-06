use super::*;

#[test]
fn raw_views_need_sixteen_bytes() {
    assert!(raw_ok(0x3500_0010));
    assert!(raw_ok(0x3500_0100));
    assert!(!raw_ok(0x3500_0008));
    assert!(!raw_ok(0x3500_0004));
}
