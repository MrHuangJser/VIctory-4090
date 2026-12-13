use super::{is_write_combined, title_memory_write_combined, wc_bar_allowed, write_combined_freed};

#[test]
fn bar_obeys_write_back_policy_unless_legacy_mode_is_selected() {
    let min = 1 << 20;
    assert!(!wc_bar_allowed(None, Some(min), min));
    assert!(!wc_bar_allowed(Some("0"), Some(min), min));
    assert!(!wc_bar_allowed(Some("1"), None, min));
    assert!(!wc_bar_allowed(Some("1"), Some(min), min - 1));
    assert!(wc_bar_allowed(Some("1"), Some(min), min));
    assert!(wc_bar_allowed(Some("1"), Some(0), 4));
    assert!(wc_bar_allowed(Some("2"), None, 4));
    assert!(wc_bar_allowed(Some("2"), Some(min), 4));
}

/// A copy counts as write-combined only inside one such region, and not
/// after the region is let go (part of it or the whole allocation).
#[test]
fn write_combined_regions() {
    // Addresses of their own: other tests share the registry.
    let base = 0x7f00_0000_0000usize;
    title_memory_write_combined(base, 0x100_0000);
    assert!(is_write_combined(base as u64, 0x1000));
    assert!(is_write_combined(base as u64 + 0xff_f000, 0x1000));
    assert!(
        !is_write_combined(base as u64 + 0xff_f000, 0x2000),
        "past its end"
    );
    assert!(
        !is_write_combined(base as u64 - 0x1000, 0x2000),
        "before its start"
    );
    write_combined_freed(base + 0x10_0000, 0x1000);
    assert!(
        !is_write_combined((base + 0x10_0000) as u64, 0x1000),
        "decommitted sub-range must no longer be write-combined"
    );
    assert!(
        !is_write_combined(base as u64, 0x20_0000),
        "range spanning decommitted hole must no longer be write-combined"
    );
    assert!(
        is_write_combined(base as u64, 0x1000),
        "remaining live prefix stays write-combined after hole split"
    );
    write_combined_freed(base, 0x100_0000);
    assert!(
        !is_write_combined(base as u64, 0x1000),
        "whole region released"
    );
    let other = base + 0x1000_0000;
    title_memory_write_combined(other, 0x10_0000);
    write_combined_freed(other, 0x10_0000);
    assert!(
        !is_write_combined(other as u64, 0x1000),
        "the allocation released"
    );
}

#[test]
fn a_reused_shadow_rechecks_write_combining_on_release_and_recommit() {
    let base = 0x7e00_3000_0000usize;
    let copy = super::Shadow::unbacked(base as u64, std::ptr::null_mut(), 65536, false);
    title_memory_write_combined(base, 65536);
    assert!(copy.write_combined());
    write_combined_freed(base, 65536);
    assert!(!copy.write_combined());
    title_memory_write_combined(base, 65536);
    assert!(copy.write_combined());
    write_combined_freed(base, 65536);
    assert!(!copy.write_combined());
}

#[test]
fn release_drops_write_combined_suballocations_even_when_the_base_is_cacheable() {
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, MEM_RELEASE, PAGE_NOACCESS, VirtualAlloc, VirtualFree};
    let _one = crate::watch::one_view_test();
    // SAFETY: private address range for the lifetime of this test.
    let ptr = unsafe { VirtualAlloc(std::ptr::null(), 4 << 16, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!ptr.is_null());
    let base = ptr as usize;
    let inner = base + (1 << 16);
    title_memory_write_combined(inner, 1 << 16);
    crate::watch::title_memory_freed(base, 0);
    let stale = is_write_combined(inner as u64, 1);
    write_combined_freed(inner, 1 << 16);
    // SAFETY: original base of our reservation, with zero length for release.
    assert_ne!(unsafe { VirtualFree(ptr, 0, MEM_RELEASE) }, 0);
    assert!(!stale);
}
