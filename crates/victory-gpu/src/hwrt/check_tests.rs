use super::check;

fn pause() {
    std::thread::sleep(std::time::Duration::from_millis(2));
}

/// A trace after a BLAS its build named was let go, and a build naming one
/// let go before it, are counted with why; one whose address a new structure
/// took before the build is not.
#[test]
fn the_check_finds_blas_let_go_and_named_again() {
    let now = crate::host::now_us;
    // Addresses nothing else here uses.
    let (tlas, other_tlas) = (0x7e57_0000_0000u64, 0x7e57_0100_0000u64);
    let (blas, reused) = (0x7e57_1000_0000u64, 0x7e57_2000_0000u64);
    let first = now();
    check::built(tlas, first, 0);
    check::named(tlas, first, vec![blas]);
    pause();
    check::buried(blas, 0x1234_0000, 4096, check::IDLE);
    pause();
    check::traced(&[(tlas, now())]);
    let said = check::summary();
    assert!(said.contains("traced after being let go: 1 idle, let go by the sweep"), "{said}");

    // Let go, then its address taken by a new structure, then named: the new one.
    check::buried(reused, 0x5678_0000, 4096, check::TITLE);
    pause();
    check::reborn(reused);
    pause();
    let built = now();
    check::built(other_tlas, built, 0);
    check::named(other_tlas, built, vec![reused]);
    pause();
    check::traced(&[(other_tlas, now())]);

    let second = now();
    check::built(tlas, second, now());
    check::named(tlas, second, vec![blas]);
    let said = check::summary();
    assert!(said.contains("named after being let go: 1 idle, let go by the sweep;"), "{said}");
    assert!(!said.contains("the title released its buffer"), "{said}");
}

/// Dropping a `SlotCommit` without calling `commit` marks its `SlotToken`
/// abandoned (`u64::MAX`) so abandoned thin recordings never leak readback
/// slots, whereas calling `commit` records submission, sequence and timestamp.
#[test]
fn abandoned_slot_commit_marks_token_for_recycle() {
    let abandoned_tok = super::SlotToken::new();
    {
        let _commit = super::SlotCommit::new(abandoned_tok.clone());
        assert_eq!(abandoned_tok.submission.load(super::Ordering::Acquire), 0);
    }
    assert_eq!(abandoned_tok.submission.load(super::Ordering::Acquire), u64::MAX);

    let committed_tok = super::SlotToken::new();
    {
        let commit = super::SlotCommit::new(committed_tok.clone());
        commit.commit(42, 7, 123_456);
    }
    assert_eq!(committed_tok.submission.load(super::Ordering::Acquire), 42);
    assert_eq!(committed_tok.build_seq.load(super::Ordering::Relaxed), 7);
    assert_eq!(committed_tok.build_us.load(super::Ordering::Relaxed), 123_456);
}
