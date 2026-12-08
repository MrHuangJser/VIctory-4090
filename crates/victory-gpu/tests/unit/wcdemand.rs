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
