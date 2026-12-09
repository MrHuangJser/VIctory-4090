use super::*;

#[test]
fn a_committed_middle_page_is_not_wholly_unmapped() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const PAGE: usize = 4096;
    // SAFETY: reserve a new private range for this test.
    let base = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!base.is_null());
    let middle = (base as usize + PAGE) as *mut std::ffi::c_void;
    // SAFETY: the middle page is part of the reservation above.
    assert_eq!(unsafe { VirtualAlloc(middle, PAGE, MEM_COMMIT, PAGE_READWRITE) }, middle);
    {
        let reading = crate::watch::title_memory_reading();
        assert!(!wholly_unmapped(base as usize, 3 * PAGE, &reading));
    }
    // SAFETY: the middle page is this test's committed page.
    assert_ne!(unsafe { VirtualFree(middle, PAGE, MEM_DECOMMIT) }, 0);
    {
        let reading = crate::watch::title_memory_reading();
        assert!(wholly_unmapped(base as usize, 3 * PAGE, &reading));
    }
    // SAFETY: release the entire private reservation.
    assert_ne!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 0);
}

#[test]
fn fingerprint_slice_matches_direct_fingerprint_and_detects_edits() {
    for len in [4096usize, 49152, 131_072] {
        let mut buf: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8).collect();
        let fp_slice = fingerprint_slice(&buf);
        let fp_mem = fingerprint(buf.as_ptr() as u64, buf.len() as u64);
        assert_ne!(fp_slice, 0);
        assert_eq!(fp_slice, fp_mem, "len={len}");

        // Single-byte mutation in head, middle, or tail changes the quick fingerprint.
        for pos in [0usize, len / 2, len - 1] {
            buf[pos] ^= 0x5A;
            assert_ne!(fingerprint_slice(&buf), fp_slice, "len={len} pos={pos}");
            buf[pos] ^= 0x5A;
        }
    }
}
