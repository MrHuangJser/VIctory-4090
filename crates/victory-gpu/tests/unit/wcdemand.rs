use super::*;
use std::sync::Mutex;
use windows_sys::Win32::System::Memory::{
    GetWriteWatch, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualFree, VirtualQuery,
};

const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// Serializes tests that touch the process-global `wcdemand` state.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn reset_state() {
    ALLOCATOR.store(0, Relaxed);
    RANGE[0].store(0, Relaxed);
    RANGE[1].store(0, Relaxed);
    PROTECT.store(0, Relaxed);
    live().clear();
    for c in &COUNTS {
        c.store(0, Relaxed);
    }
}

#[test]
fn exclusive_decommit_span_preserves_shared_neighbour_pages() {
    // Two allocations sharing page 0x1000..0x2000:
    // A = [0x1000, 0x1800), B = [0x1800, 0x3400), C = [0x3800, 0x4000).
    // Freeing B must only decommit page 0x2000..0x3000 (0x1000 is shared with A, 0x3000 with C).
    assert_eq!(exclusive_decommit_span(0x1800, 0x1C00, 0x1800, 0x3800), (0x2000, 0x3000));

    // Isolated allocation spanning 3 whole pages with no adjacent neighbours: decommits all 3.
    assert_eq!(exclusive_decommit_span(0x10_0000, 3 * PAGE, 0, usize::MAX), (0x10_0000, 0x10_3000));

    // Allocation completely contained within a page shared on both sides: empty span.
    let (from, to) = exclusive_decommit_span(0x1400, 0x400, 0x1400, 0x1800);
    assert!(from >= to, "expected empty span, got {from:#x}..{to:#x}");
}

#[test]
fn alloc_free_decommits_preserves_write_watch_and_fault_commits_reads() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_state();

    const SIZE: usize = 64 * PAGE;
    // SAFETY: private write-watched reservation freed before test returns.
    let base = unsafe { VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);

    let fake_alloc = 0xDEAD_BEEFusize;
    ALLOCATOR.store(fake_alloc, Relaxed);
    reserved(base, SIZE, PAGE_READWRITE);

    let query_state = |at: usize| -> u32 {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: querying our own reservation.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        assert_ne!(n, 0);
        info.State
    };

    // Initially uncommitted.
    assert_eq!(query_state(base), MEM_RESERVE);

    // Allocate two adjacent blocks sharing page 2 (base + 0x2000):
    // block A: [0x0000, 0x2800) (pages 0, 1, 2)
    // block B: [0x2800, 0x4000) (pages 2, 3)
    allocated(fake_alloc, base, 2 * PAGE + 0x800);
    allocated(fake_alloc, base + 2 * PAGE + 0x800, PAGE + 0x800);
    assert_eq!(query_state(base), MEM_COMMIT);
    assert_eq!(query_state(base + 2 * PAGE), MEM_COMMIT);
    assert_eq!(query_state(base + 3 * PAGE), MEM_COMMIT);

    // Write into page 0 and verify GetWriteWatch sees it.
    // SAFETY: committed above.
    unsafe { (base as *mut u32).write(0x1234_5678) };
    let mut addrs = [std::ptr::null_mut(); 16];
    let mut count = addrs.len();
    let mut gran = 0u32;
    // SAFETY: our write-watched reservation.
    let rc = unsafe { GetWriteWatch(1, base as *const _, SIZE, addrs.as_mut_ptr(), &mut count, &mut gran) };
    assert_eq!(rc, 0);
    assert!(addrs[..count].iter().any(|&p| p as usize == base), "write watch must track committed page");

    // Free block A: pages 0 and 1 must decommit, shared page 2 must stay committed!
    freeing(fake_alloc, base);
    assert_eq!(query_state(base), MEM_RESERVE);
    assert_eq!(query_state(base + PAGE), MEM_RESERVE);
    assert_eq!(query_state(base + 2 * PAGE), MEM_COMMIT);

    // Reading decommitted page 0 triggers the VEH handler, commits it cleanly as zero, and does not crash.
    // SAFETY: inside our WC reservation; VEH handler commits the page on read fault.
    let read_val = unsafe { (base as *const u32).read_volatile() };
    assert_eq!(read_val, 0);
    assert_eq!(query_state(base), MEM_COMMIT);
    assert!(COUNTS[2].load(Relaxed) >= 1, "outside fault counter should increment");

    // Re-allocating at base + PAGE and writing must still trigger GetWriteWatch!
    allocated(fake_alloc, base + PAGE, PAGE);
    // SAFETY: committed above.
    unsafe { ((base + PAGE) as *mut u32).write(0xCAFE_BABE) };
    let mut count2 = addrs.len();
    // SAFETY: our write-watched reservation.
    let rc2 = unsafe { GetWriteWatch(1, base as *const _, SIZE, addrs.as_mut_ptr(), &mut count2, &mut gran) };
    assert_eq!(rc2, 0);
    assert!(
        addrs[..count2].iter().any(|&p| p as usize == base + PAGE),
        "write watch must survive MEM_DECOMMIT + MEM_COMMIT cycle"
    );

    freeing(fake_alloc, base + PAGE);
    freeing(fake_alloc, base + 2 * PAGE + 0x800);
    reset_state();
    // SAFETY: our private test allocation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn cold_ww_interoperates_with_4kib_alloc_decommit_and_mixed_block_fault() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _one = crate::watch::one_view_test();
    reset_state();

    if !crate::watch::cold_ww_guard_on() {
        return;
    }

    const BLOCK64: usize = crate::watch::PAGE;
    const SIZE: usize = 2 * BLOCK64; // 128 KiB (2 x 64 KiB blocks)
    // SAFETY: private MEM_WRITE_WATCH reservation freed before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);

    let fake_alloc = 0xBEEF_CAFEusize;
    ALLOCATOR.store(fake_alloc, Relaxed);
    reserved(base, SIZE, PAGE_READWRITE);

    let query_mbi = |at: usize| -> MEMORY_BASIC_INFORMATION {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: querying our own reservation.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        assert_ne!(n, 0);
        info
    };

    // Commit two 32 KiB allocations covering the entire 64 KiB block 0.
    allocated(fake_alloc, base, BLOCK64 / 2);
    allocated(fake_alloc, base + BLOCK64 / 2, BLOCK64 / 2);
    assert_eq!(query_mbi(base).State, MEM_COMMIT);
    assert_eq!(query_mbi(base + BLOCK64 / 2).State, MEM_COMMIT);

    // Promote block 0 to COLD_WW_PROTECTED via clean ask_once rounds (note: block 0
    // is in cooldown right after `allocated`, so explicitly open & clear cooldown via
    // title_memory_freed-equivalent isn't needed if we clear cooldown with open_cold_ww_range(false)
    // before running clean asks; actually open_cold_ww_range(false) only clears when protected.
    // Let's run clean asks on block 1 which has no cooldown after direct commit, OR test
    // freeing/faulting on block 0 after promotion!).
    // Direct-commit block 1 (bypassing cooldown) so we can promote it cleanly to PAGE_READONLY,
    // then register two 32 KiB live allocations inside block 1 to test `wcdemand::freeing` + `fault`.
    let b1 = base + BLOCK64;
    // SAFETY: committing block 1 inside our own WC reservation.
    assert!(!unsafe { VirtualAlloc(b1 as *const _, BLOCK64, MEM_COMMIT, PAGE_READWRITE) }.is_null());
    crate::watch::ask_once(&[(b1, b1 + BLOCK64)]);
    for _ in 0..usize::from(crate::watch::COLD_STREAK) {
        crate::watch::ask_once(&[(b1, b1 + BLOCK64)]);
    }
    crate::watch::ask_once_end();
    assert_eq!(
        query_mbi(b1).Protect & windows_sys::Win32::System::Memory::PAGE_READONLY,
        windows_sys::Win32::System::Memory::PAGE_READONLY,
        "block 1 must be promoted to PAGE_READONLY"
    );

    // Part A: `wcdemand::freeing` of the first 32 KiB sub-allocation inside cold block 1
    // MUST reopen block 1 to PAGE_READWRITE before `VirtualFree(MEM_DECOMMIT)` so the
    // surviving second 32 KiB sibling stays writable and `COLD_WW_PROTECTED` is cleared.
    {
        let mut l = live();
        l.insert(b1, BLOCK64 / 2);
        l.insert(b1 + BLOCK64 / 2, BLOCK64 / 2);
    }
    freeing(fake_alloc, b1);
    assert_eq!(query_mbi(b1).State, MEM_RESERVE, "freed first half must be decommitted");
    assert_eq!(query_mbi(b1 + BLOCK64 / 2).State, MEM_COMMIT, "surviving half must stay committed");
    assert_eq!(
        query_mbi(b1 + BLOCK64 / 2).Protect & PAGE_READWRITE,
        PAGE_READWRITE,
        "surviving sibling must be reopened to PAGE_READWRITE"
    );

    // Part B: Write fault into the decommitted first 4 KiB page of block 1 (`b1`)
    // goes through `wcdemand::fault` (which checks `handle_cold_ww_fault` first, sees
    // it's not cold-protected or uncommitted, and commits the 4 KiB page cleanly).
    // SAFETY: inside our WC reservation; VEH commits the 4 KiB page on write fault.
    unsafe { (b1 as *mut u32).write_volatile(0xA5A5_5A5A) };
    assert_eq!(query_mbi(b1).State, MEM_COMMIT);
    // SAFETY: just committed above.
    assert_eq!(unsafe { (b1 as *const u32).read_volatile() }, 0xA5A5_5A5A);

    freeing(fake_alloc, base);
    freeing(fake_alloc, base + BLOCK64 / 2);
    freeing(fake_alloc, b1 + BLOCK64 / 2);
    crate::watch::title_memory_freed(base, SIZE);
    reset_state();
    // SAFETY: our private test allocation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}

#[test]
fn cold_ww_promotes_whole_wc_reserve_blocks_and_reopens_on_read_or_alloc() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _one = crate::watch::one_view_test();
    reset_state();

    if !crate::watch::cold_ww_guard_on() {
        return;
    }

    const BLOCK64: usize = crate::watch::PAGE;
    const RESERVE_BLOCKS: usize = 16; // >= 1 MiB threshold for direct MEM_RESERVE promotion
    const SIZE: usize = (1 + RESERVE_BLOCKS) * BLOCK64;
    // SAFETY: private MEM_WRITE_WATCH reservation freed before returning.
    let base = unsafe { VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
    assert_ne!(base, 0);

    let fake_alloc = 0xCAFE_BEEFusize;
    ALLOCATOR.store(fake_alloc, Relaxed);
    reserved(base, SIZE, PAGE_READWRITE);
    assert!(is_wc_range(base, base + SIZE));

    let query_state = |at: usize| -> u32 {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: querying our own reservation.
        let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        assert_ne!(n, 0);
        info.State
    };

    // Keep blocks 1..17 completely MEM_RESERVE; run COLD_STREAK clean ask_once rounds across the full reservation.
    crate::watch::ask_once(&[(base, base + SIZE)]);
    for _ in 0..usize::from(crate::watch::COLD_STREAK) {
        crate::watch::ask_once(&[(base, base + SIZE)]);
    }
    crate::watch::ask_once_end();

    // Whole-64 KiB MEM_RESERVE blocks must stay MEM_RESERVE (zero commit/VP!) while promoted.
    let b1 = base + BLOCK64;
    let b2 = base + 2 * BLOCK64;
    assert_eq!(query_state(b1), MEM_RESERVE, "promoted WC reserve block 1 must stay MEM_RESERVE");
    assert_eq!(query_state(b2), MEM_RESERVE, "promoted WC reserve block 2 must stay MEM_RESERVE");

    // A READ fault (what == 0) into promoted MEM_RESERVE block 1 must clear COLD_WW_PROTECTED
    // via `open_cold_ww_range` BEFORE committing the 4 KiB page cleanly as zero.
    // SAFETY: inside our WC reservation; VEH clears COLD_WW_PROTECTED and commits page.
    let v = unsafe { (b1 as *const u32).read_volatile() };
    assert_eq!(v, 0);
    assert_eq!(query_state(b1), MEM_COMMIT);

    // `wcdemand::allocated` into promoted MEM_RESERVE block 2 must clear COLD_WW_PROTECTED
    // and commit cleanly so subsequent writes are visible to GetWriteWatch.
    allocated(fake_alloc, b2, PAGE);
    assert_eq!(query_state(b2), MEM_COMMIT);
    // SAFETY: committed above.
    unsafe { (b2 as *mut u32).write_volatile(0x1357_2468) };
    assert_eq!(unsafe { (b2 as *const u32).read_volatile() }, 0x1357_2468);

    freeing(fake_alloc, b2);
    crate::watch::title_memory_freed(base, SIZE);
    reset_state();
    // SAFETY: our private test allocation.
    unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
}
