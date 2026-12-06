use super::{KERNEL_PAGE, Shadow};

/// A page that only a landing wrote is not sent up again; one the title
/// wrote too is, and so is every page no landing was noted in.
#[test]
fn what_a_landing_wrote_is_not_sent_up_again() {
    const PAGES: usize = 6;
    let room = vec![7u8; (PAGES + 1) * KERNEL_PAGE];
    let title = room.as_ptr() as usize;
    let title = title.next_multiple_of(KERNEL_PAGE);
    let mut side = vec![7u8; PAGES * KERNEL_PAGE];
    let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
    let write = |page: usize| {
        // SAFETY: in `room`.
        unsafe { ((title + page * KERNEL_PAGE + 9) as *mut u8).write_volatile(8) }
    };
    let page = |from: usize, to: usize| (title + from * KERNEL_PAGE, title + to * KERNEL_PAGE);
    copy.note_landing(KERNEL_PAGE, 4 * KERNEL_PAGE);
    // Page 2: the title's too.
    write(2);
    let (from, to) = page(0, 6);
    copy.take_landed(from, to);
    let mut dirty = copy.take_dirty();
    dirty.sort_unstable();
    let part = |a: usize, b: usize| (a * KERNEL_PAGE, b * KERNEL_PAGE);
    assert_eq!(super::joined(dirty), [part(0, 1), part(2, 3), part(4, 6)]);
    assert_eq!(side[2 * KERNEL_PAGE + 9], 8);
    // Looked at: from here on as any other.
    let (from, to) = page(1, 2);
    copy.take_landed(from, to);
    assert_eq!(copy.take_dirty(), [part(1, 2)]);
    // In part: looked at again when the rest is.
    copy.note_landing(3 * KERNEL_PAGE, 3 * KERNEL_PAGE + 1);
    let (from, to) = page(3, 4);
    copy.take_landed(from, from + 100);
    copy.take_landed(from, to);
    assert_eq!(copy.take_dirty(), []);
    drop(room);
}

#[test]
fn take_batches_dirty_runs_for_whole_and_diff_paths() {
    use super::PAGE;
    const PAGES: usize = 3;
    let mut room = vec![0x11u8; (PAGES + 1) * PAGE];
    let title = (room.as_ptr() as usize).next_multiple_of(PAGE);
    let title_off = title - room.as_ptr() as usize;
    let mut side = vec![0u8; PAGES * PAGE];
    let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
    copy.changes_only.store(true, std::sync::atomic::Ordering::Relaxed);

    // Whole path (`known == false`, `before` unset): marks entire range dirty in one run.
    copy.take(title, title + PAGES * PAGE, false);
    assert_eq!(copy.take_dirty(), [(0, PAGES * PAGE)]);
    assert!(side.iter().all(|&b| b == 0x11));

    // Diff path (`known == true`): modifies two dwords on separate pages.
    room[title_off + 64..title_off + 68].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    room[title_off + 2 * PAGE + 128..title_off + 2 * PAGE + 132].copy_from_slice(&0xCAFE_BABEu32.to_le_bytes());
    copy.take(title, title + PAGES * PAGE, true);
    let mut dirty = copy.take_dirty();
    dirty.sort_unstable();
    assert_eq!(dirty, [(64, 68), (2 * PAGE + 128, 2 * PAGE + 132)]);
    assert_eq!(&side[64..68], &0xDEAD_BEEFu32.to_le_bytes());
    assert_eq!(&side[2 * PAGE + 128..2 * PAGE + 132], &0xCAFE_BABEu32.to_le_bytes());

    // Unchanged diff path produces zero dirty runs.
    copy.take(title, title + PAGES * PAGE, true);
    assert_eq!(copy.take_dirty(), []);
}
