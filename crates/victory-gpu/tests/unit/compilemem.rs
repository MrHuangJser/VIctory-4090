use super::*;

const GB: u64 = 1 << 30;

fn figures(free_physical: u64, free_commit: u64) -> Option<Figures> {
    Some(Figures { physical: 31 * GB, free_physical, free_commit })
}

fn floors() -> Floors {
    crate::memguard::floors_of(None, None)
}

fn start(s: &mut State, name: &str, f: Option<Figures>, private: u64) -> Verdict {
    s.try_start(name, f, floors(), private, true, false).0
}

#[test]
fn the_first_guess_is_one_gb_until_four_are_measured() {
    let mut e = Estimator::default();
    assert_eq!(e.expected(), GB);
    for _ in 0..3 {
        e.record(100 * MB);
    }
    assert_eq!(e.expected(), GB, "three small ones do not lower a guess");
    e.record(100 * MB);
    assert_eq!(e.expected(), LEAST, "measured, and not under the least");
    let mut big = Estimator::default();
    for _ in 0..4 {
        big.record(2 * GB);
    }
    assert_eq!(big.expected(), 3 * GB, "the mean and a half");
}

#[test]
fn a_big_compile_raises_the_expectation_at_once() {
    let mut e = Estimator::default();
    e.record(3 * GB);
    assert_eq!(e.expected(), 3 * GB);
    for _ in 0..10 {
        e.record(200 * MB);
    }
    let after = e.expected();
    assert!((256 * MB..3 * GB).contains(&after), "it falls as small ones are measured: {after}");
    let mut huge = Estimator::default();
    huge.record(100 * GB);
    assert_eq!(huge.expected(), 6 * GB, "and has a ceiling");
}

#[test]
fn none_running_asks_only_the_floors() {
    assert_eq!(admit(figures(GB, 40 * GB), floors(), 0, GB, false), Verdict::Allow);
    assert_eq!(admit(figures(GB - 1, 40 * GB), floors(), 0, GB, false), Verdict::Throttle);
    // Commit is the hard limit.
    assert_eq!(admit(figures(40 * GB, 4 * GB - 1), floors(), 0, GB, false), Verdict::Commit);
}

#[test]
fn the_cost_of_the_running_ones_is_taken_off_the_free_memory() {
    // 8 GB free, floor 1: seven compiles of 1 GB may be running, not eight.
    assert_eq!(admit(figures(8 * GB, 40 * GB), floors(), 7, GB, false), Verdict::Allow);
    assert_eq!(admit(figures(8 * GB, 40 * GB), floors(), 8, GB, false), Verdict::Throttle);
    // Dearer compiles, fewer at once.
    assert_eq!(admit(figures(8 * GB, 40 * GB), floors(), 3, 3 * GB, false), Verdict::Throttle);
    assert_eq!(admit(figures(8 * GB, 40 * GB), floors(), 2, 3 * GB, false), Verdict::Allow);
    // Commit is held to its floor the same way: 7 GB over a 4 GB floor
    // leaves room for three of 1 GB, not four.
    assert_eq!(admit(figures(30 * GB, 7 * GB), floors(), 3, GB, false), Verdict::Allow);
    assert_eq!(admit(figures(30 * GB, 7 * GB), floors(), 4, GB, false), Verdict::Commit);
}

#[test]
fn unknown_figures_and_off_floors_admit() {
    assert_eq!(admit(None, floors(), 12, 6 * GB, false), Verdict::Allow);
    let off = crate::memguard::floors_of(Some("0"), Some("0"));
    assert_eq!(admit(figures(0, 0), off, 12, 6 * GB, false), Verdict::Allow);
}

#[test]
fn an_allocation_that_just_failed_lets_no_second_compile_start() {
    // Plenty of room, but the system just said out of memory: one goes on
    // alone, the next waits for it (a wait, not a refusal).
    let f = figures(20 * GB, 40 * GB);
    assert_eq!(admit(f, floors(), 0, GB, true), Verdict::Allow, "one always runs");
    let second = admit(f, floors(), 1, GB, true);
    assert_eq!(second, Verdict::Throttle);
    assert!(!second.refuses());
    assert_eq!(admit(f, floors(), 1, GB, false), Verdict::Allow);
    // The state does the same: the first starts, the second is not let.
    let mut s = State::default();
    assert_eq!(s.try_start("a", f, floors(), 0, true, true).0, Verdict::Allow);
    assert_eq!(s.try_start("b", f, floors(), 0, true, true).0, Verdict::Throttle);
    // Off: it makes no difference.
    assert_eq!(s.try_start("c", f, floors(), 0, false, true).0, Verdict::Allow);
}

#[test]
fn the_state_starts_compiles_until_the_rule_says_wait_and_one_always_runs() {
    let mut s = State::default();
    let f = figures(8 * GB, 40 * GB);
    let mut started = 0;
    while start(&mut s, "p", f, 0) == Verdict::Allow {
        started += 1;
        assert!(started < 100);
    }
    assert_eq!(started, 8, "the eighth sees seven running, 7 GB over the floor");
    assert_eq!(s.running.len(), 8);
    // Short of free memory (half a GB, under the soft floor): one runs,
    // and the next waits (Throttle), none is refused.
    let mut low = State::default();
    let short = figures(GB / 2, 40 * GB);
    assert_eq!(start(&mut low, "a", short, 0), Verdict::Allow);
    let second = start(&mut low, "b", short, 0);
    assert_eq!(second, Verdict::Throttle);
    assert!(!second.refuses());
    // Out of commit it is refused.
    assert!(start(&mut State::default(), "c", figures(40 * GB, GB), 0).refuses());
    // With nothing running and room over the floor, one goes ahead
    // however dear the compiles are expected to be.
    let mut dear = State::default();
    dear.estimator.record(6 * GB);
    assert_eq!(start(&mut dear, "q", figures(3 * GB, 40 * GB), 0), Verdict::Allow);
    // Off: everything goes ahead.
    let mut off = State::default();
    for _ in 0..20 {
        assert_eq!(off.try_start("p", figures(GB, GB), floors(), 0, false, false).0, Verdict::Allow);
    }
}

#[test]
fn a_finished_compile_is_measured_by_its_peak_shared_among_the_overlapping() {
    let mut s = State::default();
    let f = figures(40 * GB, 40 * GB);
    start(&mut s, "a", f, 10 * GB);
    start(&mut s, "b", f, 10 * GB);
    s.sample(14 * GB);
    s.sample(12 * GB);
    // `a` ended with the peak seen: 4 GB over the two that ran together.
    let id = s.running[0].id;
    assert_eq!(s.finish(id, 11 * GB), Some(2 * GB));
    assert_eq!(s.finish(id, 11 * GB), None, "once");
    assert_eq!(s.finished, 1);
    assert_eq!(s.biggest, vec![(2 * GB, "a".to_owned())]);
    // Alone, it is its own.
    let mut alone = State::default();
    start(&mut alone, "c", f, GB);
    let id = alone.running[0].id;
    assert_eq!(alone.finish(id, 2 * GB), Some(GB));
}

#[test]
fn the_biggest_three_are_kept() {
    let mut s = State::default();
    let f = figures(40 * GB, 40 * GB);
    for (i, size) in [1u64, 5, 3, 4, 2].into_iter().enumerate() {
        start(&mut s, &format!("p{i}"), f, 0);
        let id = s.running[0].id;
        s.finish(id, size * GB);
    }
    let sizes: Vec<u64> = s.biggest.iter().map(|b| b.0 / GB).collect();
    assert_eq!(sizes, vec![5, 4, 3]);
}

/// A compile that is put off tells its maker (the thread's flag), and a
/// permit that is dropped leaves the gate free.
#[test]
fn begin_lets_one_compile_run_and_frees_the_gate_when_it_ends() {
    crate::memguard::take_deferred();
    // With nothing running it goes ahead wherever the PC has room; where
    // the PC has none it is put off, and says so.
    let permit = begin("a test");
    assert_eq!(permit.is_none(), crate::memguard::take_deferred());
    drop(permit);
    assert!(!crate::memguard::take_deferred());
}
