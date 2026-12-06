use super::*;

#[test]
fn fetch_buffers_shrink_in_steps_and_always_hold_the_bytes() {
    assert_eq!(sizes(2_686_976, false), vec![16 << 20, 3 << 20, 2_686_976u64.next_multiple_of(1 << 16)]);
    assert_eq!(sizes(2_686_976, true)[0], 3 << 20);
    assert_eq!(sizes(4128, true), vec![1 << 20, 1 << 16]);
    assert_eq!(sizes(1 << 16, true), vec![1 << 20, 1 << 16]);
    assert_eq!(sizes(1 << 20, true), vec![1 << 20], "the steps that are the same are one");
    for total in [1u64, 4128, 2_686_976, 40 << 20] {
        for tight in [false, true] {
            let sizes = sizes(total, tight);
            assert!(!sizes.is_empty());
            assert!(sizes.iter().all(|&s| s >= total), "{sizes:?} for {total}");
        }
    }
}

#[test]
fn the_usual_size_is_made_when_the_pc_has_room() {
    let mut asked = Vec::new();
    let made = buffer(4128, false, |s| { asked.push(s); Some(s) }, || panic!("no pause needed"));
    assert_eq!(made, Some((16 << 20, 16 << 20)));
    assert_eq!(asked, vec![16 << 20]);
}

#[test]
fn a_refused_size_steps_down_to_the_one_that_fits() {
    let mut asked = Vec::new();
    // Anything over a megabyte is turned down.
    let made = buffer(2_686_976, false, |s| { asked.push(s); (s <= 3 << 20).then_some(s) }, || panic!("no pause needed"));
    assert_eq!(made, Some((3 << 20, 3 << 20)));
    assert_eq!(asked, vec![16 << 20, 3 << 20]);
    // Only the least fits: it is that, and the bytes still fit in it.
    let least = 2_686_976u64.next_multiple_of(1 << 16);
    let made = buffer(2_686_976, false, |s| (s == least).then_some(s), || panic!("no pause needed"));
    assert_eq!(made, Some((least, least)));
}

#[test]
fn the_least_is_tried_once_more_after_a_pause_and_then_the_fetch_is_skipped() {
    let mut asked = Vec::new();
    let mut paused = false;
    let none = buffer::<u64>(4128, false, |s| { asked.push(s); None }, || paused = true);
    assert!(none.is_none(), "the caller skips the fetch");
    assert!(paused);
    assert_eq!(asked, vec![16 << 20, 1 << 20, 1 << 16, 1 << 16], "each size, then the least again");
    // The card gives the memory back meanwhile: the second try of the
    // least is the one that is made.
    let mut tries = 0;
    let made = buffer(4128, true, |s| { tries += 1; (tries == 3).then_some(s) }, || {});
    assert_eq!(made, Some((1 << 16, 1 << 16)));
}

#[test]
fn a_skip_is_counted_by_its_bytes() {
    let before = counts();
    skipped("a test", 4128, 3);
    let after = counts();
    assert_eq!(after[0], before[0] + 1);
    assert!(after[1] >= before[1] + 4128);
}
