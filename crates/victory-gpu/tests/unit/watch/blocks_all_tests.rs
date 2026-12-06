use super::Blocks;

/// `Blocks::all` answers as counting the range block by block did, across words and pieces.
#[test]
fn all_is_the_count_of_the_range() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let span = Blocks::IN_PIECE * 2 + 300;
    for round in 0..200 {
        let mut set = Blocks::new();
        let start = Blocks::IN_PIECE - 150;
        let hole = next() as usize % (span * 2);
        for block in start..start + span {
            if block != start + hole && (round % 7 != 0 || next() % 50 != 0) {
                set.insert(block);
            }
        }
        for _ in 0..200 {
            let a = start.saturating_sub(70) + next() as usize % (span + 140);
            let b = a + next() as usize % 300;
            let counted = set.range(a..b).count() == b - a;
            assert_eq!(set.all(a, b), counted, "round {round}, [{a}, {b})");
        }
    }
    assert!(Blocks::new().all(5, 5));
    assert!(!Blocks::new().all(5, 6));
}

#[test]
fn watched_blocks_tracks_write_watch_and_excludes_views_and_frees() {
    use super::{BLOCK, VIEW_BLOCKS, WATCHED_BLOCKS, all_known_watched, kernel_written, title_memory_freed};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const MEM_WRITE_WATCH: u32 = 0x0020_0000;
    let bytes = 2 * BLOCK;
    // SAFETY: plain private write-watched allocation freed at the end of the test.
    let base = unsafe { VirtualAlloc(std::ptr::null(), bytes, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);
    let end = base + bytes;
    let (first, last) = (base / BLOCK, end.div_ceil(BLOCK));
    WATCHED_BLOCKS.clear_all(first, last);
    assert!(!all_known_watched(base, end));
    assert!(kernel_written(first, last).is_some());
    assert!(all_known_watched(base, end));
    // View or guarded blocks must never report known-watched.
    VIEW_BLOCKS.set_range(first, first + 1);
    assert!(!all_known_watched(base, end));
    assert!(all_known_watched(base + BLOCK, end));
    VIEW_BLOCKS.clear_all(first, last);
    assert!(all_known_watched(base, end));
    // Freeing clears the cached write-watch hint.
    title_memory_freed(base, bytes);
    assert!(!all_known_watched(base, end));
    // SAFETY: frees the allocation made above.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn page_epochs_any_after_matches_exact_boundaries() {
    use super::PageEpochs;
    let table = PageEpochs::new();
    assert!(!table.any_after(0, 10000, 0));
    assert!(!table.any_after(50, 50, 0));
    table.swap_max(5, 10);
    table.swap_max(1024 + 7, 25);
    table.swap_max(65536 + 3, 40);
    assert!(table.any_after(0, 10, 9));
    assert!(!table.any_after(0, 10, 10));
    assert!(!table.any_after(6, 1031, 0));
    assert!(table.any_after(6, 1032, 24));
    assert!(!table.any_after(6, 1032, 25));
    assert!(table.any_after(0, 70000, 39));
    assert!(!table.any_after(0, 70000, 40));
}

#[test]
fn landed_direct_invalidates_cached_ahead_window_and_pre_commit_interleaving() {
    let _sub = super::one_submission_test();
    use std::sync::atomic::{AtomicU64, Ordering};
    use super::{
        AHEAD_ASKED, BLOCK, KERNEL_PAGE, KEPT, PAGE, ask_once_end, for_each_written_epoch,
        journal_mut, landed_direct, landed_direct_range, lockfree_known_epoch, next_asking,
        nothing_new_with, parts_written,
    };
    // Pick two high synthetic 64 KiB blocks disjoint from other unit tests.
    let b1 = 0x1_4000usize;
    let b2 = b1 + 1;
    let start = b1 * PAGE;
    let end = (b2 + 1) * PAGE;
    let ahead = [(b1, b2 + 1)];

    // Case 1: `ask_first` already committed a clean `j.ahead` window at `t_ask`,
    // then `relay_land` finishes a direct landing and calls `landed_direct`.
    let t_ask = {
        let mut j = journal_mut();
        let now = next_asking();
        j.ahead = ahead.to_vec();
        j.ahead_asked = now;
        j.kept = true;
        AHEAD_ASKED.store(now, Ordering::Release);
        KEPT.store(true, Ordering::Release);
        now
    };
    let copied = [AtomicU64::new(t_ask), AtomicU64::new(t_ask)];
    assert!(nothing_new_with(&ahead, start, end, b1, &copied, 0));

    // Direct landing touches 4 KiB part #3 of `b1`.
    let p_4k = (b1 * BLOCK) / KERNEL_PAGE + 3;
    landed_direct(&[p_4k], &[(p_4k * KERNEL_PAGE, KERNEL_PAGE)]);

    // `AHEAD_ASKED` must NOT advance (conservative against concurrent `refresh_front`),
    // yet `nothing_new_with` MUST immediately return `false` and report exact part #3.
    assert_eq!(AHEAD_ASKED.load(Ordering::Acquire), t_ask);
    assert!(!nothing_new_with(&ahead, start, end, b1, &copied, 0));
    let (known_now, _) = lockfree_known_epoch(&ahead, start, end).expect("ahead window stands");
    assert_eq!(known_now, t_ask);
    let mut observed = 0u64;
    for_each_written_epoch(b1, b1 + 1, |p, e| {
        if p == b1 {
            observed = e;
        }
    });
    assert!(observed > t_ask);
    assert_eq!(parts_written(&[(b1, t_ask)]), vec![1u16 << 3]);

    // Case 2: `landed_direct_range` runs BEFORE `ask_once` sets `j.kept = true`
    // (while `GetWriteWatch` was in flight), then `ask_once` commits `t_ask2`.
    ask_once_end();
    let t_prev = t_ask;
    let copied2 = [AtomicU64::new(t_prev), AtomicU64::new(t_prev)];
    landed_direct_range(b2 * BLOCK + 2 * KERNEL_PAGE, 2 * KERNEL_PAGE);
    let t_ask2 = {
        let mut j = journal_mut();
        let now = next_asking();
        j.ahead = ahead.to_vec();
        j.ahead_asked = now;
        j.kept = true;
        AHEAD_ASKED.store(now, Ordering::Release);
        KEPT.store(true, Ordering::Release);
        now
    };
    assert!(t_ask2 > t_prev);
    assert!(!nothing_new_with(&ahead, b2 * PAGE, end, b1, &copied2, 0));
    assert_eq!(parts_written(&[(b2, t_prev)]), vec![(1u16 << 2) | (1u16 << 3)]);
    ask_once_end();
}
