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

#[test]
fn shared_zeros_retires_outgrown_buffers_instead_of_leaking() {
    use windows::core::Interface;
    let Some(host) = crate::host::host() else {
        return;
    };
    let before =
        crate::hostmem::now().pools[crate::hostmem::Pool::Upload as usize][crate::hostmem::Place::Card as usize];
    let b4 = shared_zeros(host, 4 << 20).expect("4 MiB zeros");
    let b4_refs_while_active = crate::host::references(&b4);
    let b16 = shared_zeros(host, 16 << 20).expect("16 MiB zeros");
    let b32 = shared_zeros(host, 32 << 20).expect("32 MiB zeros");
    let b32_reuse = shared_zeros(host, 8 << 20).expect("reuses 32 MiB zeros");
    assert_ne!(b4.as_raw(), b16.as_raw());
    assert_ne!(b16.as_raw(), b32.as_raw());
    assert_eq!(b32.as_raw(), b32_reuse.as_raw());
    drop(b32_reuse);
    // Outgrown buffers are handed to `host::retire_resource` (not retained in a
    // permanent Vec): 1 local ref when `bury_lag() == 0`, or 2 (local + RETIRED)
    // when `bury_lag() > 0`. An earlier test in the same process may already hold
    // a ref on the initial 4 MiB buffer, so check `b4` didn't grow past its active
    // count and strictly check freshly allocated `b16`.
    let max_refs = if crate::host::bury_lag() == 0 { 1 } else { 2 };
    let max_b4_refs = if crate::host::bury_lag() == 0 {
        b4_refs_while_active.saturating_sub(1)
    } else {
        b4_refs_while_active
    };
    assert!(
        crate::host::references(&b4) <= max_b4_refs,
        "4 MiB outgrown buffer refs={} > {max_b4_refs}",
        crate::host::references(&b4)
    );
    assert!(
        crate::host::references(&b16) <= max_refs,
        "16 MiB outgrown buffer refs={} > {max_refs}",
        crate::host::references(&b16)
    );
    // Active 32 MiB buffer is cached in `ZEROS` (local + static = 2) and tracked in hostmem.
    assert!(crate::host::references(&b32) >= 2);
    let after =
        crate::hostmem::now().pools[crate::hostmem::Pool::Upload as usize][crate::hostmem::Place::Card as usize];
    assert!(after >= before + (32 << 20), "active 32 MiB zero buffer must be tracked in hostmem");
    drop(b4);
    drop(b16);
    drop(b32);
}
