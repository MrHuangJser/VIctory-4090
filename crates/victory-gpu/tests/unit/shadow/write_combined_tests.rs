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
    write_combined_freed(other, 0);
    assert!(
        !is_write_combined(other as u64, 0x1000),
        "the allocation released"
    );
}
