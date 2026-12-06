use super::*;

/// The execution a breadcrumb history stops at is found by the ones
/// before it, and its pipeline and user data are told.
#[test]
fn an_indirect_execution_is_found_by_its_place_in_the_history() {
    let mut all = Indirects::default();
    all.note(1, "[compute a]", 2, 1, &[0x2549f40, 0x20, 0x11]);
    all.note(2, "[compute b]", 2, 1, &[7; 20]);
    all.note(1, "another name of the same is not taken", 10, 4, &[]);
    // dispatch, indirect, barrier, indirect, indirect
    let history = [6, 5, 15, 5, 5];
    let nth = before(&history, 3, |op| *op == 5);
    assert_eq!(nth, 1);
    let (text, words) = all.nth(nth, false).unwrap();
    assert!(text.starts_with("[compute b] (indirect kind 2 max 1"), "{text}");
    assert_eq!(words, [7; WORDS]);
    all.note(2, "[mesh b]", DIRECT, 9, &[1]);
    let (text, _) = all.nth(0, true).unwrap();
    assert!(text.starts_with("[compute b] (a mesh dispatch of 9 groups"), "{text}");
    assert!(all.nth(1, true).is_none());
    let (text, words) = all.nth(2, false).unwrap();
    assert!(text.starts_with("[compute a] (indirect kind 10 max 4"), "{text}");
    assert!(words.is_empty());
    assert!(all.nth(3, false).is_none());
    assert_eq!(before(&history, 99, |op| *op == 5), 3);
    all.clear();
    assert!(all.nth(0, false).is_none() && all.nth(0, true).is_none());
}

/// A table's byte offset names the slots from it on; a small word that
/// is no multiple of a descriptor's bytes names its own slot.
#[test]
fn user_data_names_slots() {
    let words = [0, 0x2549f40, 0x20, 0x11, 0x26f1, 0xffff_ffff];
    let slots = slots(&words, 1_245_184, 2);
    assert_eq!(slots, [(1, 0x2549f40 / 32), (1, 0x2549f40 / 32 + 1), (3, 0x11), (4, 0x26f1)]);
}
