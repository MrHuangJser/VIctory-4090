use super::{PAGE, by_parts};

#[test]
fn runs_are_cut_to_the_parts_written() {
    const P: usize = PAGE / 16;
    let at = |page: usize, part: usize| page * PAGE + part * P;
    // Pages 10 and 11 again (from the middle of 10's part 1 on), 12
    // never taken, 14 again.
    let runs = vec![
        (at(10, 1) + 100, at(12, 0), true),
        (at(12, 0), at(13, 0), false),
        (at(14, 0), at(14, 9) + 7, true),
    ];
    let pages = [(10, 5), (11, 5), (14, 6)];
    assert_eq!(by_parts(runs.clone(), &pages, &[u16::MAX; 3]), runs);
    assert_eq!(
        by_parts(runs, &pages, &[0b1000_0000_0000_0011, 0b11, 0b10_0000_0000]),
        [
            (at(10, 1) + 100, at(10, 2), true),
            (at(10, 15), at(11, 2), true),
            (at(12, 0), at(13, 0), false),
            (at(14, 9), at(14, 9) + 7, true),
        ]
    );
}
