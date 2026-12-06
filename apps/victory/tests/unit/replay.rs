#[test]
fn ranges() {
    assert_eq!(super::range("3..7"), Some((3, 7)));
    assert_eq!(super::range("5"), Some((5, 5)));
    assert_eq!(super::range("x"), None);
    assert_eq!(super::pair("12,7", ','), Some((12, 7)));
    assert_eq!(super::pair("12", ','), None);
    assert_eq!(super::range("1..x"), None);
}
