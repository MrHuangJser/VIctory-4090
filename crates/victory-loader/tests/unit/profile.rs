use super::*;

#[test]
fn what_is_asked_is_read_whole_or_not_at_all() {
    assert_eq!(
        asked("150, 160.5,5,D:\\a b,c.txt"),
        Some((
            Duration::from_secs(150),
            Duration::from_millis(160_500),
            Duration::from_millis(5),
            "D:\\a b,c.txt".to_string()
        ))
    );
    assert_eq!(asked("150,160,5"), None);
    assert_eq!(asked("160,150,5,x"), None);
    assert_eq!(asked("a,160,5,x"), None);
    assert_eq!(asked("-1,160,5,x"), None);
    assert_eq!(asked("1,160,0,x"), None);
}
