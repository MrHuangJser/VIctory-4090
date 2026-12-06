use super::FrameTimes;

/// Each interval the meter measured adds a length in tenths of a millisecond (rounded up),
/// and the cap counts what it leaves out.
#[test]
fn each_interval_adds_a_length() {
    let mut times = FrameTimes::default();
    times.add(&[]);
    assert!(times.each.is_empty());
    times.add(&[2.0, 16.65, 0.04]);
    assert_eq!(times.each, [20, 167, 1]);
    times.each.resize(FrameTimes::MAX, 1);
    times.add(&[3.0]);
    assert_eq!((times.each.len(), times.lost), (FrameTimes::MAX, 1));
}
