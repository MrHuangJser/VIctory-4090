use super::*;

/// The hooked heap is one global: one test at a time.
static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A heap of `count` slots at `start` adopted with nothing noted, the ways
/// to our view all "none"; dropped, it goes.
struct Adopted(usize);

impl Adopted {
    fn new(start: usize, count: usize) -> Adopted {
        assert!(adopt_now(start, count));
        let t = ADOPTED.read().unwrap();
        let t = t.as_ref().unwrap();
        t.slots.iter().for_each(|s| s.store(0, Relaxed));
        t.marks.iter().for_each(|m| m.store(0, Relaxed));
        CELLS.any.store(0, Relaxed);
        let deltas = CELLS.deltas.load(Acquire);
        for block in 0..=t.blocks {
            // SAFETY: the heap's table, one longer than its blocks.
            unsafe { (*deltas.add(block)).store(1, Relaxed) };
        }
        Adopted(start)
    }
}

impl Drop for Adopted {
    fn drop(&mut self) {
        let_go(self.0 as u64);
    }
}

#[test]
fn cells_are_laid_out_as_the_stubs_read_them() {
    assert_eq!(size_of::<Cells>(), 56);
    assert_eq!(std::mem::offset_of!(Cells, base), 0);
    assert_eq!(std::mem::offset_of!(Cells, len), 8);
    assert_eq!(std::mem::offset_of!(Cells, deltas), 16);
    assert_eq!(std::mem::offset_of!(Cells, slots), 24);
    assert_eq!(std::mem::offset_of!(Cells, blocks), 32);
    assert_eq!(std::mem::offset_of!(Cells, told), 40);
    assert_eq!(std::mem::offset_of!(Cells, any), 48);
}

/// A heap adopted reads whole at its first round; then only what is noted.
#[test]
fn the_first_round_reads_everything() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let start = 0x7_0000_0000usize;
    assert!(adopt_now(start, 5000));
    assert_eq!(
        take(start as u64).unwrap(),
        [(0, 2048), (2048, 2048), (4096, 904)]
    );
    assert_eq!(take(start as u64).unwrap(), []);
    let_go(start as u64);
    assert_eq!(heap().1, 0);
}

/// Records noted come out once, as runs within a block; slots noted as no
/// record or given back are cleared and left out; the last note of a slot
/// counts; nothing outside the heap is noted.
#[test]
fn the_journal_gives_written_records_once() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let start = 0x7_1000_0000usize;
    let _heap = Adopted::new(start, 3 * SLOTS_A_BLOCK);
    let at = |slot: usize| start + slot * SLOT;
    note(at(5), 64, RECORD); // slots 5, 6
    note(at(7) + 8, 8, OTHER); // slot 7
    note(at(9), 4, FREED); // slot 9
    note(at(10) + 31, 2, RECORD); // slots 10, 11 (a store over the edge)
    note(at(20), 32, FREED);
    note(at(20), 32, RECORD); // given back, then written again
    note(at(21), 32, RECORD);
    note(at(21), 32, OTHER); // written, then other bytes over it
    // A run over a block's end is two.
    note(at(SLOTS_A_BLOCK - 1), 64, RECORD);
    // Outside: before and after.
    note(start - 64, 64, RECORD);
    note(at(3 * SLOTS_A_BLOCK), 64, RECORD);
    assert_eq!(
        take(start as u64).unwrap(),
        [
            (5, 2),
            (10, 2),
            (20, 1),
            (SLOTS_A_BLOCK as u32 - 1, 1),
            (SLOTS_A_BLOCK as u32, 1)
        ]
    );
    assert_eq!(take(start as u64).unwrap(), []);
    assert!(take(start as u64 + BLOCK as u64).is_none(), "another heap");
    // Each block noted for the watch once; the flag says so.
    assert_eq!(CELLS.any.load(Relaxed), 1);
}

/// A change by others notes every slot of its range in the heap; a change
/// of what the addresses show has their blocks' ways to our view asked for
/// again.
#[test]
fn a_change_by_others_is_read_whole() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let start = 0x7_2000_0000usize;
    let _heap = Adopted::new(start, 3 * SLOTS_A_BLOCK);
    changed(start + BLOCK - 64, 128);
    assert_eq!(
        take(start as u64).unwrap(),
        [(SLOTS_A_BLOCK as u32 - 2, 2), (SLOTS_A_BLOCK as u32, 2)]
    );
    let deltas = CELLS.deltas.load(Acquire);
    // SAFETY: the test's heap's table.
    let way = |block: usize| unsafe { (*deltas.add(block)).load(Relaxed) };
    assert_eq!(
        (way(0), way(1), way(2)),
        (1, 1, 1),
        "a write by others leaves the ways"
    );
    views_gone(start + BLOCK - 64, 128);
    assert_eq!((way(0), way(1), way(2)), (0, 0, 1));
    changed(0, start);
    changed(start + 3 * BLOCK, BLOCK);
    assert_eq!(take(start as u64).unwrap(), []);
}

/// Our own writes and copies land at our address of the heap (here: the
/// title's, there being no view of ours) and are noted; outside the heap
/// they are not ours to make.
#[test]
fn our_writes_are_made_and_noted() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut memory = vec![0u8; 3 * BLOCK];
    let start = (memory.as_mut_ptr() as usize).next_multiple_of(BLOCK);
    let _heap = Adopted::new(start, SLOTS_A_BLOCK);
    let record = [7u8; 12];
    assert!(write((start + 3 * SLOT) as u64, &record));
    // SAFETY: inside `memory`.
    assert_eq!(
        unsafe { std::slice::from_raw_parts((start + 3 * SLOT) as *const u8, 12) },
        &record
    );
    assert!(!write((start + BLOCK) as u64, &record), "past the heap");
    let source = [9u8; 64];
    // SAFETY: both are memory of the test's.
    assert!(unsafe { copy((start + 8 * SLOT) as u64, source.as_ptr() as u64, 64) });
    // The same bytes again: nothing to write, nothing noted.
    assert_eq!(take(start as u64).unwrap(), [(3, 1), (8, 2)]);
    // SAFETY: as above.
    assert!(unsafe { copy((start + 8 * SLOT) as u64, source.as_ptr() as u64, 64) });
    if crate::toggled!("VICTORY_SAME_RECORDS") {
        assert_eq!(take(start as u64).unwrap(), []);
    }
    drop(memory);
}
