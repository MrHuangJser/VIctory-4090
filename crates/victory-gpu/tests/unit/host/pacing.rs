use super::*;
#[test]
fn irregular_windows_partition_exact_intervals_and_outcomes() {
    let mut w = Window::default();
    w.observe(None, -1, Some(0));
    w.observe(Some(Duration::from_nanos(16_666_666)), 0, None);
    w.observe(Some(Duration::from_nanos(16_666_667)), 0x087a0001, None);
    let first = std::mem::take(&mut w);
    w.observe(Some(Duration::from_nanos(33_333_333)), -1, Some(-2));
    w.observe(Some(Duration::from_nanos(33_333_334)), -1, None);
    assert_eq!(
        (first.intervals, first.over_60hz, first.over_30hz),
        (2, 1, 0)
    );
    assert_eq!((w.intervals, w.over_60hz, w.over_30hz), (2, 2, 1));
    assert_eq!(first.elapsed_ns + w.elapsed_ns, 100_000_000);
    assert_eq!(
        (
            first.attempts,
            first.retried,
            first.refused_attempts,
            first.accepted,
            first.status
        ),
        (4, 1, 1, 2, 1)
    );
    assert_eq!(
        (w.attempts, w.retried, w.refused_attempts, w.failed),
        (3, 1, 3, 2)
    );
}
