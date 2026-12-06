use super::{
    gpu_readonly_freed, overlaps_gpu_readonly, title_memory_gpu_readonly, title_memory_gpu_writable,
    writable_subranges,
};

/// Simulates a single placed buffer spanning a GPU-read-only CPU constant
/// ring followed by GPU-read-write pools: subtracting GPU-read-only pages
/// keeps only the writable suffix.
#[test]
fn clips_gpu_readonly_prefix_and_keeps_writable_suffix() {
    let base = 0x7e10_0000_0000usize;
    let ro_len = 0x0100_0000usize; // 16 MiB GPU-read-only constant ring
    let rw_len = 0x09e0_0000usize; // ~158 MiB GPU-writable pools
    let total = (ro_len + rw_len) as u64;

    title_memory_gpu_readonly(base, ro_len);
    title_memory_gpu_writable(base + ro_len, rw_len);

    assert_eq!(
        writable_subranges(base as u64, total),
        Some(vec![((base + ro_len) as u64, base as u64 + total)])
    );
    assert!(overlaps_gpu_readonly(base as u64, 0x1000));
    assert!(overlaps_gpu_readonly((base + ro_len - 0x1000) as u64, 0x2000));
    assert!(!overlaps_gpu_readonly((base + ro_len) as u64, 0x1000));
    assert_eq!(writable_subranges((base + ro_len) as u64, rw_len as u64), None);

    gpu_readonly_freed(base, ro_len + rw_len);
    assert_eq!(writable_subranges(base as u64, total), None);
}

/// Middle holes split into two writable ranges, wholly read-only ranges
/// return an empty list, and disjoint ranges take the fast `None` path.
#[test]
fn splits_middle_hole_suffix_and_whole_ro() {
    let base = 0x7e20_0000_0000usize;
    title_memory_gpu_readonly(base + 0x2_0000, 0x3_0000);

    // Wholly inside RO.
    assert_eq!(writable_subranges((base + 0x2_0000) as u64, 0x3_0000), Some(vec![]));
    assert_eq!(writable_subranges((base + 0x3_0000) as u64, 0x1_0000), Some(vec![]));

    // Middle RO hole splits into two writable halves.
    assert_eq!(
        writable_subranges(base as u64, 0x8_0000),
        Some(vec![
            (base as u64, (base + 0x2_0000) as u64),
            ((base + 0x5_0000) as u64, (base + 0x8_0000) as u64),
        ])
    );

    // Suffix RO leaves prefix only.
    assert_eq!(
        writable_subranges(base as u64, 0x4_0000),
        Some(vec![(base as u64, (base + 0x2_0000) as u64)])
    );

    // Disjoint ranges before and after take the fast None path.
    assert_eq!(writable_subranges(base as u64, 0x2_0000), None);
    assert_eq!(writable_subranges((base + 0x5_0000) as u64, 0x3_0000), None);

    gpu_readonly_freed(base + 0x2_0000, 0);
    assert!(!overlaps_gpu_readonly((base + 0x2_0000) as u64, 0x3_0000));
}

/// Adjacent/overlapping read-only intervals merge, and marking a sub-range
/// writable splits or clears them cleanly.
#[test]
fn merges_and_splits_gpu_readonly_intervals() {
    let base = 0x7e30_0000_0000usize;
    title_memory_gpu_readonly(base, 0x2_0000);
    title_memory_gpu_readonly(base + 0x2_0000, 0x2_0000); // adjacent
    title_memory_gpu_readonly(base + 0x3_0000, 0x3_0000); // overlapping -> [0..0x6_0000)

    assert_eq!(writable_subranges(base as u64, 0x6_0000), Some(vec![]));

    // Carve out [0x2_0000..0x4_0000) as writable.
    title_memory_gpu_writable(base + 0x2_0000, 0x2_0000);
    assert_eq!(
        writable_subranges(base as u64, 0x6_0000),
        Some(vec![((base + 0x2_0000) as u64, (base + 0x4_0000) as u64)])
    );
    assert!(overlaps_gpu_readonly(base as u64, 0x1_0000));
    assert!(!overlaps_gpu_readonly((base + 0x2_0000) as u64, 0x2_0000));
    assert!(overlaps_gpu_readonly((base + 0x5_0000) as u64, 0x1_0000));

    // Clean up both halves.
    gpu_readonly_freed(base, 0x6_0000);
    assert!(!overlaps_gpu_readonly(base as u64, 0x6_0000));
}

/// A zero-length `MEM_RELEASE` at a reservation's base (`title_memory_freed(base, 0)`)
/// resolves the live allocation extent via `VirtualQuery` and clears GPU-read-only
/// sub-ranges inside the reservation (both interior sub-ranges and split tails),
/// without disturbing a separate reservation.
#[test]
fn zero_length_release_clears_readonly_range_inside_reservation() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    let total = 0x4_0000usize;
    // SAFETY: reserving and committing private test pages, freed before return.
    let base_ptr = unsafe { VirtualAlloc(std::ptr::null(), total, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!base_ptr.is_null());
    let base = base_ptr as usize;
    // Commit an interior region so the reservation spans multiple VAD sub-regions.
    let inner = base + 0x1_0000;
    let committed = unsafe { VirtualAlloc(inner as *const _, 0x1_0000, MEM_COMMIT, PAGE_READWRITE) };
    assert!(!committed.is_null());

    let other_ptr = unsafe { VirtualAlloc(std::ptr::null(), 0x2_0000, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!other_ptr.is_null());
    let other = other_ptr as usize;

    // Interior RO sub-range + split tail inside `base`, plus an unrelated reservation `other`.
    title_memory_gpu_readonly(inner, 0x3_0000);
    title_memory_gpu_writable(base + 0x2_0000, 0x1_0000); // leaves [inner..+64K) and [base+0x3_0000..+64K)
    title_memory_gpu_readonly(other, 0x1_0000);

    assert_eq!(writable_subranges(inner as u64, 0x1_0000), Some(vec![]));
    assert_eq!(writable_subranges((base + 0x3_0000) as u64, 0x1_0000), Some(vec![]));
    assert_eq!(writable_subranges(other as u64, 0x1_0000), Some(vec![]));

    // Release `base` with len == 0 (before VirtualFree, as `title_virtual_free` does).
    crate::watch::title_memory_freed(base, 0);
    // SAFETY: releasing our test reservation.
    assert_ne!(unsafe { VirtualFree(base_ptr, 0, MEM_RELEASE) }, 0);

    assert_eq!(
        writable_subranges(inner as u64, 0x1_0000),
        None,
        "interior RO range must be cleared on zero-length release"
    );
    assert_eq!(
        writable_subranges((base + 0x3_0000) as u64, 0x1_0000),
        None,
        "split RO tail inside reservation must be cleared on zero-length release"
    );
    assert_eq!(
        writable_subranges(other as u64, 0x1_0000),
        Some(vec![]),
        "unrelated reservation must remain tracked"
    );

    crate::watch::title_memory_freed(other, 0);
    // SAFETY: releasing our second test reservation.
    assert_ne!(unsafe { VirtualFree(other_ptr, 0, MEM_RELEASE) }, 0);
    assert_eq!(writable_subranges(other as u64, 0x1_0000), None);
}
