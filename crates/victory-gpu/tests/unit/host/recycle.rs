use super::class;

#[test]
fn sizes_go_to_powers_of_two_from_64_kib() {
    assert_eq!(class(1), Some(1 << 16));
    assert_eq!(class(1 << 16), Some(1 << 16));
    assert_eq!(class((1 << 16) + 1), Some(1 << 17));
    assert_eq!(class(16 << 20), Some(16 << 20));
    assert_eq!(class((16 << 20) + 1), None);
}
