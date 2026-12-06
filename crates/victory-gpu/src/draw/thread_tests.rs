use super::*;

#[test]
fn threads_are_counted_in_the_programs_groups() {
    assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
    assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
    assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
    assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
}
