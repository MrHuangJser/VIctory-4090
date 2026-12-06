use super::{Figures, Floors, Verdict, decide, floors_of};

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

fn figures(free_physical: u64, free_commit: u64) -> Option<Figures> {
    Some(Figures { physical: 31 * GB, free_physical, free_commit })
}

fn floors() -> Floors {
    floors_of(None, None)
}

#[test]
fn the_defaults_are_one_gb_of_memory_and_four_of_commit() {
    assert_eq!(floors(), Floors { physical: GB, commit: 4 * GB });
    assert_eq!(floors_of(Some(" 1024 "), Some("0")), Floors { physical: GB, commit: 0 });
    assert_eq!(floors_of(Some("many"), Some("")), floors(), "what is not a number is the default");
}

#[test]
fn plenty_of_room_lets_a_compile_through() {
    assert_eq!(decide(GB, figures(20 * GB, 40 * GB), floors()), Verdict::Allow);
    // Just on the floors: what remains is the floor, which is allowed.
    assert_eq!(decide(GB, figures(2 * GB, 5 * GB), floors()), Verdict::Allow);
}

#[test]
fn free_memory_under_its_floor_throttles_and_refuses_nothing() {
    assert_eq!(decide(0, figures(GB - 1, 40 * GB), floors()), Verdict::Throttle);
    assert_eq!(decide(64 * MB, figures(GB + 63 * MB, 40 * GB), floors()), Verdict::Throttle);
    assert_eq!(decide(64 * MB, figures(GB + 64 * MB, 40 * GB), floors()), Verdict::Allow);
    // More than is free: throttled, not wrapped around, and not refused.
    let v = decide(40 * GB, figures(2 * GB, 400 * GB), floors());
    assert_eq!(v, Verdict::Throttle);
    assert!(!v.refuses());
    // Commit comes first: with both short the answer is the hard one.
    assert_eq!(decide(0, figures(0, 0), floors()), Verdict::Commit);
    assert!(Verdict::Commit.refuses() && !Verdict::Allow.refuses());
}

#[test]
fn commit_under_its_floor_refuses_even_with_free_memory() {
    assert_eq!(decide(0, figures(20 * GB, 4 * GB - 1), floors()), Verdict::Commit);
    assert_eq!(decide(GB, figures(20 * GB, 4 * GB + GB - 1), floors()), Verdict::Commit);
    assert_eq!(decide(GB, figures(20 * GB, 5 * GB), floors()), Verdict::Allow);
}

#[test]
fn a_floor_of_zero_is_not_checked_and_unknown_figures_let_it_through() {
    let off = floors_of(Some("0"), Some("0"));
    assert_eq!(decide(40 * GB, figures(0, 0), off), Verdict::Allow);
    assert_eq!(decide(40 * GB, None, floors()), Verdict::Allow);
    let commit_only = floors_of(Some("0"), None);
    assert_eq!(decide(0, figures(0, 40 * GB), commit_only), Verdict::Allow);
    assert_eq!(decide(0, figures(40 * GB, 0), commit_only), Verdict::Commit);
}

#[test]
fn a_compile_refused_for_memory_is_told_to_its_maker_once() {
    super::take_deferred();
    assert!(!super::deferred());
    super::refuse_compile("a test", Verdict::Commit, figures(GB, 2 * GB));
    assert!(super::deferred(), "looking does not take it");
    assert!(super::take_deferred(), "refused: told");
    assert!(!super::take_deferred(), "and taken");
}
